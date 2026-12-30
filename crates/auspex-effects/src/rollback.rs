//! Making an older generation current over ssh, and finding out what the machine runs after.
//!
//! The script ([`auspex_domain::rollback`]) is sent **once** and nothing here sends it again.
//! What it says is read as it arrives, so the Log tab follows the switch. However it ends, unless
//! it said it changed nothing, the machine is asked what it runs: success is said only when that
//! is the chosen path. After a connection lost during the switch (the network may restart) the
//! control master is closed and each try is a new connection, until the time is over. The
//! switch's status did not arrive then, so the machine's `current-system` is not enough: success
//! is said only when no switch runs and the unit left that it ended with status 0.
//!
//! **Cancelling stops auspex's part only**: it kills the ssh and ends the wait. A switch that
//! `systemd-run` started goes on.

use std::ffi::OsString;
use std::io;
use std::time::Duration;

use auspex_domain::fleet::Target;
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::rollback::{
    Chosen, Layout, MachineState, Mark, Refusal, parse_mark, parse_state, rollback_script,
    state_script,
};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;

use crate::clan::{ClanLine, ClanRun, RunEnd, RunParams, Stream, stream};
use crate::process::{End, Limits, OnExit, run, spawn, spawn_error};
use crate::reboot::{RebootWait, close_master};
use crate::ssh::{ProbeParams, SshStartError, connect, probe_argv};
use crate::text::{lossy, reason};

/// How long the whole switch may take before its ssh is given up on.
const SWITCH_LIMIT: Duration = Duration::from_secs(60 * 60);

/// How a rollback ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackEnd {
    /// The machine runs the chosen path. `lost`: the connection broke during the switch, so the
    /// switch's own status is not known.
    Done {
        /// The connection was lost.
        lost: bool,
    },
    /// The script changed nothing.
    Refused(Refusal),
    /// `nix-env` could not move the profile.
    ProfileFailed(String),
    /// `switch-to-configuration` failed; nothing was undone.
    SwitchFailed {
        /// Its status.
        status: i32,
        /// What the machine is in now, when it said.
        state: Option<MachineState>,
    },
    /// The profile is moved, and the switch unit was not started or left no status.
    SwitchNotStarted {
        /// What `systemd-run` said.
        why: String,
        /// What the machine is in now, when it said.
        state: Option<MachineState>,
    },
    /// The switch said it worked and the machine runs something else.
    NotRunning(Option<MachineState>),
    /// The connection was lost or the script never answered, and in the time given the machine
    /// was not seen running the chosen path.
    Unknown {
        /// What was last seen.
        why: String,
        /// The machine's state, if it answered.
        state: Option<MachineState>,
    },
    /// Nothing was sent.
    NotStarted(String),
    /// The operator stopped it. `sent`: the script had begun, so a switch may go on.
    Cancelled {
        /// The script had begun.
        sent: bool,
    },
}

/// Where the script's lines go.
pub type Say<'a> = dyn Fn(Stream, &str) + Sync + 'a;

/// Rolls the machine at `target` to `chosen`.
pub async fn rollback(
    target: &Target,
    params: &ProbeParams<'_>,
    layout: &Layout,
    chosen: &Chosen,
    wait: RebootWait,
    cancel: &CancellationToken,
    say: &Say<'_>,
) -> RollbackEnd {
    match connect(target, params, cancel).await {
        Err(_) => return RollbackEnd::Cancelled { sent: false },
        Ok(Some(ProbeOutcome::Unreachable { reason } | ProbeOutcome::Failed { reason })) => {
            return RollbackEnd::NotStarted(reason);
        }
        Ok(Some(ProbeOutcome::Observed(_))) => {
            return RollbackEnd::NotStarted("connection check failed".to_owned());
        }
        Ok(None) => {}
    }
    if cancel.is_cancelled() {
        return RollbackEnd::Cancelled { sent: false };
    }
    let sent = match switch(target, params, layout, chosen, cancel, say).await {
        Ok(sent) => sent,
        Err(end) => return end,
    };
    match sent.last {
        Some(Mark::Refused(why)) => return RollbackEnd::Refused(why),
        Some(Mark::ProfileFailed) => {
            return RollbackEnd::ProfileFailed(
                sent.stderr
                    .unwrap_or_else(|| "it gave no reason".to_owned()),
            );
        }
        _ => {}
    }
    if cancel.is_cancelled() {
        return RollbackEnd::Cancelled { sent: true };
    }
    let at = At {
        target,
        params,
        layout,
        chosen,
        wait,
        cancel,
    };
    match sent.last {
        Some(Mark::NotRun(status)) => {
            let why = sent
                .stderr
                .unwrap_or_else(|| format!("systemd-run exited with status {status}"));
            at.not_started(why).await
        }
        Some(Mark::Switched(status)) => {
            say(Stream::Stdout, "asking the machine what it runs now");
            at.told(status).await
        }
        // No last word: the connection, or ssh, ended first.
        last => {
            let why = sent.stderr.unwrap_or(sent.ended);
            say(
                Stream::Stderr,
                &format!("the connection ended before the switch said how it went: {why}"),
            );
            close_master(target, params, &CancellationToken::new()).await;
            at.lost(last, why).await
        }
    }
}

/// The rollback whose end is being found out.
struct At<'a> {
    target: &'a Target,
    params: &'a ProbeParams<'a>,
    layout: &'a Layout,
    chosen: &'a Chosen,
    wait: RebootWait,
    cancel: &'a CancellationToken,
}

impl At<'_> {
    async fn seen(&self, wait: RebootWait, look: Look) -> Seen {
        let Self {
            target,
            params,
            layout,
            chosen,
            cancel,
            ..
        } = self;
        seen(target, params, layout, chosen, wait, look, cancel).await
    }

    /// A wait of nothing: one look.
    const fn once(&self) -> RebootWait {
        RebootWait {
            timeout: Duration::ZERO,
            ..self.wait
        }
    }

    /// The profile is moved and the unit left no result.
    async fn not_started(&self, why: String) -> RollbackEnd {
        match self.seen(self.once(), Look::Told).await {
            Seen::Cancelled => RollbackEnd::Cancelled { sent: true },
            Seen::Chosen(state) | Seen::Other(state) | Seen::Failed(_, state) => {
                RollbackEnd::SwitchNotStarted {
                    why,
                    state: Some(state),
                }
            }
            Seen::Silent(_) => RollbackEnd::SwitchNotStarted { why, state: None },
        }
    }

    /// The script said the switch ended with `status`.
    async fn told(&self, status: i32) -> RollbackEnd {
        let state = match self.seen(self.wait, Look::Told).await {
            Seen::Cancelled => return RollbackEnd::Cancelled { sent: true },
            Seen::Chosen(_) if status == 0 => return RollbackEnd::Done { lost: false },
            Seen::Chosen(state) | Seen::Other(state) | Seen::Failed(_, state) => Some(state),
            Seen::Silent(why) if status == 0 => {
                return RollbackEnd::Unknown { why, state: None };
            }
            Seen::Silent(_) => None,
        };
        if status == 0 {
            RollbackEnd::NotRunning(state)
        } else {
            RollbackEnd::SwitchFailed { status, state }
        }
    }

    /// The connection ended with `last` the last marker that arrived.
    async fn lost(&self, last: Option<Mark>, why: String) -> RollbackEnd {
        // A script that never began has nothing to be waited for: one look.
        let wait = if last.is_some() {
            self.wait
        } else {
            self.once()
        };
        // Only a switch this run is known to have begun: an older one's status is not it.
        let began = last == Some(Mark::Switching);
        match self.seen(wait, Look::Lost).await {
            Seen::Cancelled => RollbackEnd::Cancelled { sent: true },
            Seen::Chosen(_) => RollbackEnd::Done { lost: true },
            Seen::Failed(status, state) if began => RollbackEnd::SwitchFailed {
                status,
                state: Some(state),
            },
            Seen::Failed(_, state) | Seen::Other(state) => RollbackEnd::Unknown {
                why,
                state: Some(state),
            },
            Seen::Silent(last) => RollbackEnd::Unknown {
                why: format!("{why}; {last}"),
                state: None,
            },
        }
    }
}

/// What the one ssh that ran the script did.
struct Sent {
    /// The last marker it printed.
    last: Option<Mark>,
    /// The last line of its stderr.
    stderr: Option<String>,
    /// How ssh ended, in words.
    ended: String,
}

async fn switch(
    target: &Target,
    params: &ProbeParams<'_>,
    layout: &Layout,
    chosen: &Chosen,
    cancel: &CancellationToken,
    say: &Say<'_>,
) -> Result<Sent, RollbackEnd> {
    let args = probe_argv(target, params).map_err(RollbackEnd::NotStarted)?;
    let cannot = |e: &io::Error| {
        RollbackEnd::NotStarted(spawn_error("cannot roll back", params.ssh_program, e))
    };
    let mut cmd = match params.ssh_command() {
        Ok(c) => c,
        Err(SshStartError::Refused(why)) => return Err(RollbackEnd::NotStarted(why)),
        Err(SshStartError::CannotRun(e)) => return Err(cannot(&e)),
    };
    cmd.args(args.iter().map(OsString::from));
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    let mut sp = spawn(cmd, true, OnExit::LeaveGroup, None).map_err(|e| cannot(&e))?;
    let script = rollback_script(layout, chosen);
    if let Some(mut stdin) = sp.child.stdin.take() {
        // Far below a pipe's buffer. A failed write means ssh is gone, which its end says.
        let _ = stdin.write_all(script.as_bytes()).await;
    }
    let (tx, mut rx) = unbounded_channel::<ClanLine>();
    let run_params = RunParams {
        timeout: SWITCH_LIMIT,
        ..RunParams::new()
    };
    let mut last = None;
    let mut stderr = None;
    let read = async {
        while let Some(line) = rx.recv().await {
            match (line.stream, parse_mark(&line.text)) {
                (Stream::Stdout, Some(mark)) => {
                    last = Some(mark);
                    if let Some(words) = mark_words(mark, chosen) {
                        say(Stream::Stdout, &words);
                    }
                }
                _ if line.text.is_empty() => {}
                (stream, _) => {
                    if stream == Stream::Stderr {
                        stderr = Some(line.text.clone());
                    }
                    say(stream, &line.text);
                }
            }
        }
    };
    let (ran, ()) = tokio::join!(stream(sp, &run_params, cancel, tx), read);
    let ended = match ran {
        Err(_) => {
            return Err(RollbackEnd::Cancelled { sent: true });
        }
        Ok(Err(e)) => e.to_string(),
        Ok(Ok(ClanRun { end, .. })) => match end {
            RunEnd::Exited {
                code: Some(code), ..
            } => format!("ssh exited with status {code}"),
            RunEnd::Exited { .. } => "ssh was killed".to_owned(),
            RunEnd::TimedOut => "ssh timed out".to_owned(),
        },
    };
    Ok(Sent {
        last,
        stderr: stderr.as_deref().and_then(reason),
        ended,
    })
}

fn mark_words(mark: Mark, chosen: &Chosen) -> Option<String> {
    match mark {
        Mark::NotRun(status) => Some(format!(
            "the switch unit left no result (systemd-run exited with status {status})"
        )),
        Mark::Switching => Some(format!(
            "the system profile is at generation {}; switching to it",
            chosen.number
        )),
        Mark::Switched(status) => Some(format!(
            "switch-to-configuration ended with status {status}"
        )),
        Mark::Start | Mark::Refused(_) | Mark::ProfileFailed => None,
    }
}

/// What is known of the switch when the machine is asked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    /// The script told how it ended. Asked over the control master it went through; an answer
    /// with no switch running is final.
    Told,
    /// The connection was lost. Each try is a new connection, and the unit's own record of its
    /// end is what counts.
    Lost,
}

/// What the machine was seen doing.
enum Seen {
    /// It runs the chosen path and no switch is running (and, after a lost connection, the unit
    /// ended with success).
    Chosen(MachineState),
    /// It answers, and does not (yet).
    Other(MachineState),
    /// After a lost connection: the unit ended with this status.
    Failed(i32, MachineState),
    /// It never answered.
    Silent(String),
    Cancelled,
}

/// The status the unit of this rollback left, when the profile is where it put it.
fn ended_with(state: &MachineState, chosen: &Chosen) -> Option<i32> {
    state
        .result
        .as_ref()
        .filter(|(store, _)| *store == chosen.store && state.profile == Some(chosen.number))
        .map(|(_, status)| *status)
}

/// Asks what the machine runs until the switch is over and, after a lost connection, has said how
/// it ended, or the time is over; at least once.
async fn seen(
    target: &Target,
    params: &ProbeParams<'_>,
    layout: &Layout,
    chosen: &Chosen,
    wait: RebootWait,
    look: Look,
    cancel: &CancellationToken,
) -> Seen {
    let deadline = Instant::now() + wait.timeout;
    let mut via = match look {
        Look::Told => Via::Master,
        Look::Lost => Via::Own,
    };
    let mut last: Option<MachineState> = None;
    let mut why = "no try was made".to_owned();
    loop {
        let now = Instant::now();
        let until = if now >= deadline {
            now + params.deadline
        } else {
            deadline.min(now + params.approval_deadline)
        };
        match state(target, params, layout, via, until, cancel).await {
            Ok(None) => return Seen::Cancelled,
            Ok(Some(state)) => {
                let ran = state.current.as_ref() == Some(&chosen.store);
                if !state.switching {
                    match (look, ended_with(&state, chosen)) {
                        (Look::Told, _) | (Look::Lost, Some(0)) if ran => {
                            return Seen::Chosen(state);
                        }
                        (Look::Told, _) => return Seen::Other(state),
                        (Look::Lost, Some(status)) if status != 0 => {
                            return Seen::Failed(status, state);
                        }
                        (Look::Lost, _) => {}
                    }
                }
                last = Some(state);
            }
            Err(e) => {
                why = e;
                if via == Via::Master {
                    close_master(target, params, &CancellationToken::new()).await;
                    via = Via::Own;
                }
            }
        }
        if Instant::now() >= deadline {
            return last.map_or(Seen::Silent(why), Seen::Other);
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Seen::Cancelled,
            () = sleep(wait.poll.min(deadline.saturating_duration_since(Instant::now()))) => {}
        }
    }
}

/// Which connection the state is asked over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Via {
    /// The control master the switch went through.
    Master,
    /// One of its own, each try.
    Own,
}

/// One look; `Ok(None)` when cancelled.
async fn state(
    target: &Target,
    params: &ProbeParams<'_>,
    layout: &Layout,
    via: Via,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Option<MachineState>, String> {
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
    let limits = Limits {
        stdout: 64 * 1024,
        stderr: 16 * 1024,
        memory: None,
    };
    let script = Some(state_script(layout).into_bytes());
    let ran = run(cmd, script, OnExit::LeaveGroup, limits, deadline, cancel)
        .await
        .map_err(|e| cannot(&e))?;
    if matches!(ran.end, End::Cancelled) {
        return Ok(None);
    }
    parse_state(&lossy(&ran.stdout)).map(Some).ok_or_else(|| {
        reason(&lossy(&ran.stderr)).unwrap_or_else(|| "it did not answer".to_owned())
    })
}
