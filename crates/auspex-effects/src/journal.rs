//! A failed unit's journal, read over ssh.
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
    const WHAT: &str = "journal query";
    let failed = |why: String| Ok(Err(format!("{WHAT}: {why}")));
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
        Ok(Err(spawn_error(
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
        Some(journal_script(unit).into_bytes()),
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
        End::TimedOut => Err(with_stderr(format!(
            "{WHAT} timed out after {:?}",
            params.deadline
        ))),
        // `run_tail` keeps reading past its cap.
        End::Overflow => Err(format!("{WHAT} printed too much")),
        End::Exited(status) if !status.success() => {
            // 255 is ssh's own failure, whatever its stderr says.
            if status.code() != Some(255) && permission_refused(&stderr) {
                Ok(Journal::Denied)
            } else {
                Err(with_stderr(format!(
                    "{WHAT} {}",
                    describe_status(Some(status))
                )))
            }
        }
        End::Exited(_) if !ran.stdout_eof => Err(format!(
            "{WHAT} exited, but its output was not read to the end (something still held it open)"
        )),
        End::Exited(_) => parse_journal(&lossy(&ran.stdout), &stderr, ran.stdout_truncated)
            .map_err(|why| format!("{WHAT}: {why}")),
    })
}
