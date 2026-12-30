//! Rebooting one machine over ssh, and waiting for it to come back.
//!
//! First the machine's boot id is read, on its own. Then the reboot is asked for **once**: one
//! ssh with [`REBOOT_SCRIPT`] on its stdin, and nothing here runs it again, whatever happens. From
//! the moment that ssh is spawned, "not asked" is said only when the script's own exit status says
//! so. Unless `sudo` or `systemctl` reported an error, or could not be run, the end is waited out:
//! a different boot id is a reboot, whatever was or was not heard before.
//!
//! The wait asks for the boot id over a **new** connection each time (`ControlPath=none`): the
//! control master the reboot went through dies with the machine, and a probe through it would hang
//! or answer for a boot that is over. That master is told to exit before the wait, and again on
//! every end after which the machine may have gone down, so nothing that follows reuses a master
//! of the old boot.

use std::ffi::OsString;
use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use auspex_domain::fleet::{SshOperation, SshOptions, Target, ssh_args};
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::reboot::{
    BOOT_ID_SCRIPT, NO_BOOT_ID, NO_MARKER_SENT, REBOOT_SCRIPT, parse_boot_id,
};
use tokio::io::AsyncWriteExt as _;
use tokio::process::ChildStdout;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use crate::process::{
    End, Head, Limits, OnExit, PIPE_GRACE, Tail, describe_status, run, spawn, spawn_error,
};
use crate::ssh::{ProbeParams, SshStartError, connect, probe_argv};
use crate::text::{lossy, reason};

/// How much of stdout is kept: the marker and whatever a login banner puts before it.
const STDOUT_CAP: usize = 64 * 1024;

/// How much of stderr's tail is kept.
const STDERR_CAP: usize = 16 * 1024;

/// How long `ssh -O exit` may take. It only talks to the local control socket.
const CLOSE_LIMIT: Duration = Duration::from_secs(2);

/// How long the machine is waited for, and how often it is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebootWait {
    /// From the reboot being asked for to giving up.
    pub timeout: Duration,
    /// Between one try and the next.
    pub poll: Duration,
}

/// How a cancelled reboot stood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// The script was never sent: nothing was asked.
    No,
    /// The script was sent: the machine may or may not reboot.
    Unknown,
    /// ssh ended with success after the marker: the reboot goes ahead, and only the waiting
    /// ended.
    Yes,
}

/// How a reboot ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebootEnd {
    /// The machine answered with a different boot id.
    Rebooted,
    /// ssh ended with success after the marker, and no new boot id was seen in time.
    NotBack(String),
    /// The script was sent, it is not known whether it asked, and no new boot id was seen in
    /// time.
    MayHaveBeenAsked(String),
    /// `sudo` or `systemctl` reported an error. They use one status for nearly everything, a
    /// second request while a shutdown is already under way included, so the machine may still
    /// reboot.
    Errored {
        /// The remote status.
        code: i32,
        /// Why, as the machine said it.
        why: String,
    },
    /// `sudo` or `systemctl` could not be run (126, 127): nothing was asked.
    Refused {
        /// The remote status.
        code: i32,
        /// Why, as the machine said it.
        why: String,
    },
    /// Nothing was asked.
    NotAsked(String),
    /// The operator stopped it.
    Cancelled(Asked),
}

/// Reboots the machine at `target` and waits for it. `say` gets one line at each step.
///
/// Cancelling stops auspex's part: it kills the ssh that is running and ends the wait. It cannot
/// take back a reboot that was asked for; [`RebootEnd::Cancelled`] says which it was.
pub async fn reboot(
    target: &Target,
    params: &ProbeParams<'_>,
    wait: RebootWait,
    cancel: &CancellationToken,
    say: &(dyn Fn(&str) + Sync),
) -> RebootEnd {
    match connect(target, params, cancel).await {
        Err(_) => return RebootEnd::Cancelled(Asked::No),
        Ok(Some(ProbeOutcome::Unreachable { reason } | ProbeOutcome::Failed { reason })) => {
            return RebootEnd::NotAsked(reason);
        }
        Ok(Some(ProbeOutcome::Observed(_))) => {
            return RebootEnd::NotAsked("connection check failed".to_owned());
        }
        Ok(None) => {}
    }
    if cancel.is_cancelled() {
        return RebootEnd::Cancelled(Asked::No);
    }
    let until = Instant::now() + params.deadline;
    let old = match boot_id(target, params, Via::Master, until, cancel).await {
        Ok(Some(id)) => id,
        Ok(None) => return RebootEnd::Cancelled(Asked::No),
        Err(why) => return RebootEnd::NotAsked(why),
    };
    if cancel.is_cancelled() {
        return RebootEnd::Cancelled(Asked::No);
    }
    say("asking the machine to reboot");
    let sent = match send(target, params, cancel, say).await {
        Ok(sent) => sent,
        Err(why) => return RebootEnd::NotAsked(why),
    };
    let end = follow(target, params, sent, &old, wait, cancel, say).await;
    // Only these two say nothing was asked. Anything else may leave a machine going down. A token
    // of its own: a cancel must still close it, and `CLOSE_LIMIT` bounds what that costs a quit.
    if !matches!(end, RebootEnd::NotAsked(_) | RebootEnd::Refused { .. }) {
        close_master(target, params, &CancellationToken::new()).await;
    }
    end
}

/// What follows the one reboot ssh: what it said, and then the wait.
async fn follow(
    target: &Target,
    params: &ProbeParams<'_>,
    sent: Sent,
    old: &str,
    wait: RebootWait,
    cancel: &CancellationToken,
    say: &(dyn Fn(&str) + Sync),
) -> RebootEnd {
    let code = sent.status.and_then(|s| s.code());
    let stderr = reason(&sent.stderr);
    match code {
        Some(NO_BOOT_ID) => {
            return RebootEnd::NotAsked(
                stderr.unwrap_or_else(|| "the machine could not read its boot id".to_owned()),
            );
        }
        Some(NO_MARKER_SENT) => {
            return RebootEnd::NotAsked(
                stderr.unwrap_or_else(|| "the machine could not answer".to_owned()),
            );
        }
        // 255 is ssh's own failure and 128 and up a command killed by a signal, both what a
        // machine that is going down looks like. 126 and 127 are the shell's for a program it
        // could not run. Anything else non-zero, after the marker, is `systemctl` or `sudo`
        // reporting an error.
        Some(code @ 126..=127) if sent.marker => {
            return RebootEnd::Refused {
                code,
                why: stderr.unwrap_or_else(|| "it gave no reason".to_owned()),
            };
        }
        Some(code @ 1..=125) if sent.marker => {
            return RebootEnd::Errored {
                code,
                why: stderr.unwrap_or_else(|| "it gave no reason".to_owned()),
            };
        }
        _ => {}
    }
    let accepted = sent.marker && code == Some(0);
    let stopped = RebootEnd::Cancelled(if accepted { Asked::Yes } else { Asked::Unknown });
    if cancel.is_cancelled() {
        return stopped;
    }
    if accepted {
        say("the reboot was asked for");
    }
    close_master(target, params, cancel).await;
    say(&format!(
        "waiting up to {} s for it to come back, on a new ssh connection each try",
        wait.timeout.as_secs()
    ));
    match await_new_boot(target, params, old, wait, cancel).await {
        Waited::Back => RebootEnd::Rebooted,
        Waited::Cancelled => stopped,
        // Only success says `systemctl` took it: a network gone before it ran looks the same as
        // one gone with the machine.
        Waited::TimedOut(why) if accepted => RebootEnd::NotBack(why),
        Waited::TimedOut(why) => {
            let ended = sent.status.map_or_else(
                || "ssh was cut off".to_owned(),
                |status| format!("ssh {}", describe_status(Some(status))),
            );
            let said = stderr.map_or_else(String::new, |r| format!(" ({r})"));
            RebootEnd::MayHaveBeenAsked(format!("{ended}{said}; {why}"))
        }
    }
}

/// What the one reboot ssh did.
struct Sent {
    /// The marker came back.
    marker: bool,
    /// ssh's status; `None` when it was cancelled or cut off at the deadline.
    status: Option<ExitStatus>,
    stderr: String,
}

/// Runs [`REBOOT_SCRIPT`] once. Not [`run`]: the marker has to be seen as it arrives, so that the
/// log says at once that the reboot may go ahead, and what ssh had already received is read even
/// when the run is cancelled, so a cancel does not claim less than happened.
///
/// # Errors
///
/// Why ssh could not be started: nothing was sent.
async fn send(
    target: &Target,
    params: &ProbeParams<'_>,
    cancel: &CancellationToken,
    say: &(dyn Fn(&str) + Sync),
) -> Result<Sent, String> {
    let args = probe_argv(target, params)?;
    let cannot = |e: &io::Error| spawn_error("cannot ask for the reboot", params.ssh_program, e);
    let mut cmd = match params.ssh_command() {
        Ok(c) => c,
        Err(SshStartError::Refused(why)) => return Err(why),
        Err(SshStartError::CannotRun(e)) => return Err(cannot(&e)),
    };
    cmd.args(args.iter().map(OsString::from));
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    // `LeaveGroup`, as for the probe: see `ssh::probe`.
    let mut sp = spawn(cmd, true, OnExit::LeaveGroup, None).map_err(|e| cannot(&e))?;
    let stdin = sp.child.stdin.take();
    // Spawned: from here on nothing may be answered as "not asked".
    let mut out_pipe = sp.child.stdout.take();
    let mut err_pipe = sp.child.stderr.take();
    let mut out = Head::new(STDOUT_CAP);
    let mut err = Tail::new(STDERR_CAP);
    let writer = async move {
        if let Some(mut stdin) = stdin {
            // A failed write means ssh is gone, which its status and the missing marker say.
            let _ = stdin.write_all(REBOOT_SCRIPT.as_bytes()).await;
        }
    };
    tokio::pin!(writer);
    let mut written = false;
    let mut marker = false;
    let note = |out: &Head, marker: &mut bool| {
        if !*marker && parse_boot_id(&lossy(&out.buf)).is_some() {
            *marker = true;
            say("the machine is asking for the reboot: it may go ahead");
        }
    };
    let deadline = Instant::now() + params.deadline;
    let end = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break End::Cancelled,
            () = sleep_until(deadline) => break End::TimedOut,
            () = &mut writer, if !written => written = true,
            () = step_out(&mut out, &mut out_pipe), if !out.done => note(&out, &mut marker),
            () = err.step_opt(&mut err_pipe), if !err.done => {}
            status = sp.exited() => match status {
                Ok(status) => break End::Exited(status),
                Err(_) => break End::TimedOut,
            },
        }
    };
    let status = if let End::Exited(status) = end {
        Some(status)
    } else {
        sp.kill_and_reap().await;
        None
    };
    // What ssh wrote before it ended. Bounded: a control master can hold the pipes open.
    let _ = timeout(PIPE_GRACE, async {
        while !out.done {
            step_out(&mut out, &mut out_pipe).await;
            note(&out, &mut marker);
        }
        while !err.done {
            err.step_opt(&mut err_pipe).await;
        }
    })
    .await;
    Ok(Sent {
        marker,
        status,
        stderr: lossy(err.bytes()),
    })
}

/// One read of a pipe; a missing one is already at its end.
async fn step_out(out: &mut Head, pipe: &mut Option<ChildStdout>) {
    match pipe {
        Some(pipe) => out.step(pipe).await,
        None => out.done = true,
    }
}

/// `ssh -O exit`, for at most [`CLOSE_LIMIT`]: the master is of a boot that is ending or over. Its failure changes nothing
/// (there may be no master), and ssh's own keepalive ends it anyway.
pub(crate) async fn close_master(
    target: &Target,
    params: &ProbeParams<'_>,
    cancel: &CancellationToken,
) {
    let mut options = SshOptions::new(params.control_dir.as_str());
    options.connect_timeout = params.connect_timeout;
    options.control_persist = params.control_persist;
    options.operation = SshOperation::Exit;
    let Ok(args) = ssh_args(target, &options) else {
        return;
    };
    let Ok(mut cmd) = params.ssh_command() else {
        return;
    };
    cmd.args(args);
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    let deadline = Instant::now() + CLOSE_LIMIT;
    let _ = run(cmd, None, OnExit::LeaveGroup, limits(), deadline, cancel).await;
}

const fn limits() -> Limits {
    Limits {
        stdout: STDOUT_CAP,
        stderr: STDERR_CAP,
        memory: None,
    }
}

/// How the wait ended.
enum Waited {
    /// A different boot id.
    Back,
    /// The time ran out; what the last try saw.
    TimedOut(String),
    Cancelled,
}

/// Asks for the boot id every `wait.poll` until it differs from `old` or `wait.timeout` is over.
///
/// At least once: a wait no longer than the pause still gets one try, with a probe's time for it.
async fn await_new_boot(
    target: &Target,
    params: &ProbeParams<'_>,
    old: &str,
    wait: RebootWait,
    cancel: &CancellationToken,
) -> Waited {
    let deadline = Instant::now() + wait.timeout;
    let mut last = "no try was made".to_owned();
    let mut heard = false;
    let mut tried = false;
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Waited::Cancelled,
            () = sleep(wait.poll.min(deadline.saturating_duration_since(Instant::now()))) => {}
        }
        let now = Instant::now();
        if tried && now >= deadline {
            return Waited::TimedOut(format!(
                "no new boot id within {} s; last try: {last}",
                wait.timeout.as_secs()
            ));
        }
        tried = true;
        // A try may wait for the agent's approval, and is never longer than what is left.
        let until = if now >= deadline {
            now + params.deadline
        } else {
            deadline.min(now + params.approval_deadline)
        };
        match boot_id(target, params, Via::Own, until, cancel).await {
            Ok(Some(id)) if id != old => return Waited::Back,
            Ok(Some(_)) => {
                "it answers, still on the old boot".clone_into(&mut last);
                heard = true;
            }
            Ok(None) => return Waited::Cancelled,
            // A try cut off by the end of the wait says less than the one before it.
            Err(_) if heard && Instant::now() >= deadline => {}
            Err(why) => {
                last = why;
                heard = true;
            }
        }
    }
}

/// Which connection a boot id is asked over.
#[derive(Clone, Copy)]
enum Via {
    /// The control master, as a probe.
    Master,
    /// One of its own.
    Own,
}

/// The machine's boot id; `Ok(None)` when cancelled.
async fn boot_id(
    target: &Target,
    params: &ProbeParams<'_>,
    via: Via,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Option<String>, String> {
    // First, because ssh keeps the first value it sees of an option.
    let mut args: Vec<String> = match via {
        Via::Master => Vec::new(),
        Via::Own => ["-o", "ControlPath=none", "-o", "ControlMaster=no"]
            .map(str::to_owned)
            .into(),
    };
    args.extend(probe_argv(target, params)?);
    let cannot = |e: &io::Error| spawn_error("cannot connect", params.ssh_program, e);
    let mut cmd = match params.ssh_command() {
        Ok(c) => c,
        Err(SshStartError::Refused(why)) => return Err(why),
        Err(SshStartError::CannotRun(e)) => return Err(cannot(&e)),
    };
    cmd.args(args);
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    let script = Some(BOOT_ID_SCRIPT.as_bytes().to_vec());
    let ran = run(cmd, script, OnExit::LeaveGroup, limits(), deadline, cancel)
        .await
        .map_err(|e| cannot(&e))?;
    if matches!(ran.end, End::Cancelled) {
        return Ok(None);
    }
    if let Some(id) = parse_boot_id(&lossy(&ran.stdout)) {
        return Ok(Some(id.to_owned()));
    }
    Err(
        reason(&lossy(&ran.stderr)).unwrap_or_else(|| match ran.end {
            End::Exited(status) => format!(
                "ssh {} without giving the boot id",
                describe_status(Some(status))
            ),
            _ => "ssh timed out".to_owned(),
        }),
    )
}
