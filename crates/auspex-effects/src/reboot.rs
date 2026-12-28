//! Rebooting one machine over ssh, and waiting for it to come back.
//!
//! The reboot is asked for **once**: one ssh with [`REBOOT_SCRIPT`] on its stdin, and nothing here
//! runs it again, whatever happens. The machine's boot id, printed before the reboot is asked
//! for, is what tells the outcomes apart: without it nothing was asked, and with it ssh dying is
//! the expected result.
//!
//! The wait then asks for the boot id over a **new** connection each time
//! (`ControlPath=none`): the control master the reboot went through dies with the machine, and a
//! probe through it would hang or answer for a boot that is over. That master is told to exit
//! first, so the refresh that follows does not reuse it either.

use std::ffi::OsString;
use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use auspex_domain::fleet::{SshOperation, SshOptions, Target, ssh_args};
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::reboot::{BOOT_ID_SCRIPT, REBOOT_SCRIPT, parse_boot_id};
use tokio::io::AsyncWriteExt as _;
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
    /// The script was sent and no marker had come back: the machine may or may not have been
    /// asked.
    Unknown,
    /// The marker had come back: the reboot goes ahead, and only the waiting ended.
    Yes,
}

/// How a reboot ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebootEnd {
    /// The machine answered with a different boot id.
    Rebooted,
    /// Asked for, and no new boot id was seen in time.
    NotBack(String),
    /// Asked for, and the machine said no (sudo, an inhibitor).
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
    say("asking the machine to reboot");
    let sent = match send(target, params, cancel, say).await {
        Ok(sent) => sent,
        Err(why) => return RebootEnd::NotAsked(why),
    };
    let stderr = reason(&sent.stderr);
    let Some(boot) = sent.boot_id else {
        if sent.cancelled {
            return RebootEnd::Cancelled(Asked::Unknown);
        }
        let ended = sent.status.map_or_else(
            || format!("ssh timed out after {:?}", params.deadline),
            |status| format!("ssh {}", describe_status(Some(status))),
        );
        return RebootEnd::NotAsked(stderr.map_or_else(
            || format!("{ended} before the machine gave its boot id"),
            |r| format!("{ended}: {r}"),
        ));
    };
    if sent.cancelled {
        return RebootEnd::Cancelled(Asked::Yes);
    }
    // 255 is ssh's own failure and 128 and up a command killed by a signal, both what a machine
    // that is going down looks like. Anything else non-zero is `systemctl` or `sudo` saying no.
    if let Some(code) = sent.status.and_then(|s| s.code())
        && (1..128).contains(&code)
    {
        return RebootEnd::Refused {
            code,
            why: stderr.unwrap_or_else(|| "it gave no reason".to_owned()),
        };
    }
    close_master(target, params, cancel).await;
    say(&format!(
        "waiting up to {} s for it to come back, on a new ssh connection each try",
        wait.timeout.as_secs()
    ));
    await_new_boot(target, params, &boot, wait, cancel).await
}

/// What the one reboot ssh did.
struct Sent {
    /// The boot id, when the marker came back.
    boot_id: Option<String>,
    /// ssh's status; `None` when it was cancelled or cut off at the deadline.
    status: Option<ExitStatus>,
    cancelled: bool,
    stderr: String,
}

/// Runs [`REBOOT_SCRIPT`] once. Not [`run`]: the marker has to be seen as it arrives, so that the
/// log says the reboot was asked for, and what ssh had already received is read even when the run
/// is cancelled, so a cancel does not claim less than happened.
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
    let Some(mut out_pipe) = sp.child.stdout.take() else {
        return Err("ssh has no stdout".to_owned());
    };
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
    let mut boot_id: Option<String> = None;
    let note = |out: &Head, boot_id: &mut Option<String>| {
        if boot_id.is_none()
            && let Some(id) = parse_boot_id(&lossy(&out.buf))
        {
            *boot_id = Some(id.to_owned());
            say("the machine has been asked to reboot");
        }
    };
    let deadline = Instant::now() + params.deadline;
    let end = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break End::Cancelled,
            () = sleep_until(deadline) => break End::TimedOut,
            () = &mut writer, if !written => written = true,
            () = out.step(&mut out_pipe), if !out.done => note(&out, &mut boot_id),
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
            out.step(&mut out_pipe).await;
            note(&out, &mut boot_id);
        }
        while !err.done {
            err.step_opt(&mut err_pipe).await;
        }
    })
    .await;
    Ok(Sent {
        boot_id,
        status,
        cancelled: matches!(end, End::Cancelled),
        stderr: lossy(&err.buf),
    })
}

/// `ssh -O exit`: the master the reboot went through is of the boot that is ending. Its failure
/// changes nothing (there may be no master), and ssh's own keepalive ends it anyway.
async fn close_master(target: &Target, params: &ProbeParams<'_>, cancel: &CancellationToken) {
    let mut options = SshOptions::new(params.control_dir.as_str());
    options.connect_timeout = params.connect_timeout;
    options.control_persist = params.control_persist;
    options.operation = SshOperation::Check;
    let Ok(mut args) = ssh_args(target, &options) else {
        return;
    };
    for arg in &mut args {
        if arg == "check" {
            "exit".clone_into(arg);
        }
    }
    let Ok(mut cmd) = params.ssh_command() else {
        return;
    };
    cmd.args(args);
    let deadline = Instant::now() + Duration::from_secs(params.connect_timeout.seconds());
    let _ = run(cmd, None, OnExit::LeaveGroup, limits(), deadline, cancel).await;
}

const fn limits() -> Limits {
    Limits {
        stdout: STDOUT_CAP,
        stderr: STDERR_CAP,
        memory: None,
    }
}

/// Asks for the boot id every `wait.poll` until it differs from `old` or `wait.timeout` is over.
async fn await_new_boot(
    target: &Target,
    params: &ProbeParams<'_>,
    old: &str,
    wait: RebootWait,
    cancel: &CancellationToken,
) -> RebootEnd {
    let cancelled = RebootEnd::Cancelled(Asked::Yes);
    let deadline = Instant::now() + wait.timeout;
    let mut last = "no try was made".to_owned();
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return cancelled,
            () = sleep(wait.poll.min(deadline.saturating_duration_since(Instant::now()))) => {}
        }
        if Instant::now() >= deadline {
            return RebootEnd::NotBack(format!(
                "no new boot id within {} s; last try: {last}",
                wait.timeout.as_secs()
            ));
        }
        // A try may wait for the agent's approval, and is never longer than what is left.
        let until = deadline.min(Instant::now() + params.approval_deadline);
        match boot_id_now(target, params, until, cancel).await {
            Ok(Some(id)) if id != old => return RebootEnd::Rebooted,
            Ok(Some(_)) => "it answers, still on the old boot".clone_into(&mut last),
            Ok(None) => return cancelled,
            Err(why) => last = why,
        }
    }
}

/// The boot id over a connection of its own; `Ok(None)` when cancelled.
async fn boot_id_now(
    target: &Target,
    params: &ProbeParams<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Option<String>, String> {
    // First, because ssh keeps the first value it sees of an option.
    let mut args: Vec<String> = ["-o", "ControlPath=none", "-o", "ControlMaster=no"]
        .map(str::to_owned)
        .into();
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
            End::Exited(status) => format!("ssh {}", describe_status(Some(status))),
            _ => "ssh timed out".to_owned(),
        }),
    )
}
