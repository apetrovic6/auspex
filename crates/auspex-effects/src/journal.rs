//! A unit's journal, read over ssh: a failed unit's (`J`), or one machine's part of `:journal`.
//!
//! The same ssh as the deployed-closure query: the probe's argv and approval phase, so a warm
//! control master costs no new prompt, and the domain's script on stdin to `/bin/sh -s`. The
//! unit's name is in that script only as a validated, quoted [`UnitName`]; nothing of it
//! reaches argv.
//!
//! Read-only, and bounded in size (the newest [`STDOUT_CAP`] bytes) and time
//! ([`ProbeParams::deadline`]). A cancelled call has killed and reaped ssh's process group.

use std::ffi::OsString;

use auspex_domain::fleet::Target;
use auspex_domain::journal::{
    Journal, UnitName, journal_script, parse_journal, permission_refused,
};
use auspex_domain::journals::{self, Found, Since};
use auspex_domain::observe::ProbeOutcome;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::process::{End, Limits, OnExit, describe_status, run_tail, spawn_error};
use crate::ssh::{ProbeParams, SshStartError, connect, probe_argv};
use crate::text::{lossy, reason};

/// How much of stdout's end is kept: 256 KiB, over 1 KiB for each of the 200 lines.
pub const STDOUT_CAP: usize = 256 * 1024;

/// How much of stderr's tail is kept.
pub const STDERR_CAP: usize = 16 * 1024;

/// The journal, or one line saying why it could not be read.
pub type JournalAnswer = Result<Journal, String>;

/// The newest lines of `unit`'s journal on `target`. Serves the core's `Effect::Journal`.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired; ssh's process group has been killed and reaped.
pub async fn unit_journal(
    target: &Target,
    unit: &UnitName,
    params: &ProbeParams<'_>,
    cancel: &CancellationToken,
) -> Result<JournalAnswer, Cancelled> {
    Ok(
        match query(target, journal_script(unit), params, cancel).await? {
            Ran::Denied => Ok(Journal::Denied),
            Ran::Failed(why) => Err(why),
            Ran::Printed {
                stdout,
                stderr,
                head_cut,
            } => parse_journal(&stdout, &stderr, head_cut).map_err(|why| format!("{WHAT}: {why}")),
        },
    )
}

/// What one machine's journal has of `unit` in the last `since`, or one line saying why that
/// could not be read. Serves the core's `Effect::UnitJournal`.
///
/// The same ssh, script shape and rights as [`unit_journal`]. When the window holds nothing, a
/// second query asks for the newest entry of all: "nothing lately" and "no line of this unit"
/// are different answers. [`ProbeParams::deadline`] bounds the whole call, ssh's approval and
/// both queries, so that what the first one saw is still said when the second runs out.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired; ssh's process group has been killed and reaped.
pub async fn merged_journal(
    target: &Target,
    unit: &UnitName,
    since: Since,
    params: &ProbeParams<'_>,
    cancel: &CancellationToken,
) -> Result<Result<Found, String>, Cancelled> {
    let until = Instant::now() + params.deadline;
    let found = match window(target, unit, Some(since), params, until, cancel).await? {
        Ok(Some(found)) => return Ok(Ok(found)),
        Ok(None) => window(target, unit, None, params, until, cancel).await?,
        Err(why) => return Ok(Err(why)),
    };
    Ok(match found {
        Ok(Some(Found::Entries { .. })) => Ok(Found::Quiet),
        Ok(Some(found)) => Ok(found),
        Ok(None) => Ok(Found::Lacks),
        // What was seen: the window was empty, and whether there is anything older is unknown.
        Err(why) => Err(format!(
            "no lines in the window, and asking for any line at all failed: {why}"
        )),
    })
}

/// One query of [`merged_journal`], cut at `until`.
async fn window(
    target: &Target,
    unit: &UnitName,
    since: Option<Since>,
    params: &ProbeParams<'_>,
    until: Instant,
    cancel: &CancellationToken,
) -> Result<Result<Option<Found>, String>, Cancelled> {
    let token = cancel.child_token();
    let work = query(target, journals::script(unit, since), params, &token);
    tokio::pin!(work);
    let ran = tokio::select! {
        ran = &mut work => ran,
        () = tokio::time::sleep_until(until) => {
            token.cancel();
            match work.await {
                Err(Cancelled) if !cancel.is_cancelled() => Ok(Ran::Failed(format!(
                    "{WHAT} timed out after {:?}",
                    params.deadline
                ))),
                finished_anyway => finished_anyway,
            }
        }
    };
    Ok(match ran? {
        Ran::Denied => Ok(Some(Found::Denied)),
        Ran::Failed(why) => Err(why),
        Ran::Printed {
            stdout,
            stderr,
            head_cut,
        } => journals::parse(&stdout, &stderr, head_cut).map_err(|why| format!("{WHAT}: {why}")),
    })
}

const WHAT: &str = "journal query";

/// How one journal script ran.
enum Ran {
    /// It exited 0.
    Printed {
        stdout: String,
        stderr: String,
        head_cut: bool,
    },
    /// journalctl refused for lack of rights.
    Denied,
    /// Anything else, in one line.
    Failed(String),
}

async fn query(
    target: &Target,
    script: String,
    params: &ProbeParams<'_>,
    cancel: &CancellationToken,
) -> Result<Ran, Cancelled> {
    let failed = |why: String| Ok(Ran::Failed(format!("{WHAT}: {why}")));
    if let Some(outcome) = connect(target, params, cancel).await? {
        return failed(match outcome {
            ProbeOutcome::Unreachable { reason } | ProbeOutcome::Failed { reason } => reason,
            ProbeOutcome::Observed(_) => "connection check failed".to_owned(),
        });
    }
    let deadline = Instant::now() + params.deadline;
    let args = match probe_argv(target, params) {
        Ok(a) => a,
        Err(why) => return failed(why),
    };
    let cannot_run = |e: &std::io::Error| {
        Ok(Ran::Failed(spawn_error(
            "cannot read the journal",
            params.ssh_program,
            e,
        )))
    };
    let mut cmd = match params.ssh_command() {
        Ok(c) => c,
        Err(SshStartError::Refused(why)) => return failed(why),
        Err(SshStartError::CannotRun(e)) => return cannot_run(&e),
    };
    cmd.args(args.iter().map(OsString::from));
    // As for the probe: no prompt, anywhere.
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    let limits = Limits {
        stdout: STDOUT_CAP,
        stderr: STDERR_CAP,
        memory: None,
    };
    // `LeaveGroup`, as for the probe: see `ssh::probe`.
    let ran = match run_tail(
        cmd,
        Some(script.into_bytes()),
        OnExit::LeaveGroup,
        limits,
        deadline,
        cancel,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return cannot_run(&e),
    };
    let stderr = lossy(&ran.stderr);
    let with_stderr = |text: String| match reason(&stderr) {
        Some(r) => format!("{text}: {r}"),
        None => text,
    };
    Ok(match ran.end {
        End::Cancelled => return Err(Cancelled),
        End::TimedOut => Ran::Failed(with_stderr(format!(
            "{WHAT} timed out after {:?}",
            params.deadline
        ))),
        // `run_tail` keeps reading past its cap.
        End::Overflow => Ran::Failed(format!("{WHAT} printed too much")),
        End::Exited(status) if !status.success() => {
            // 255 is ssh's own failure, whatever its stderr says.
            if status.code() != Some(255) && permission_refused(&stderr) {
                Ran::Denied
            } else {
                Ran::Failed(with_stderr(format!(
                    "{WHAT} {}",
                    describe_status(Some(status))
                )))
            }
        }
        End::Exited(_) if !ran.stdout_eof => Ran::Failed(format!(
            "{WHAT} exited, but its output was not read to the end (something still held it open)"
        )),
        End::Exited(_) => Ran::Printed {
            stdout: lossy(&ran.stdout),
            stderr,
            head_cut: ran.stdout_truncated,
        },
    })
}
