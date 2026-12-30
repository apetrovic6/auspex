//! A machine's system generations over ssh, the local log as a timeline, and the closure size
//! of a system that is already in this store.
//!
//! The same ssh as the journal ([`crate::journal`]): the probe's argv and approval phase, the
//! domain's constant script on stdin, bounded in size and time, killed when cancelled.

use std::ffi::{OsStr, OsString};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use auspex_domain::fleet::Target;
use auspex_domain::history::{
    Ended, Entry, Generations, Kind, TIMELINE_ROWS, Timeline, generations_script, parse_generations,
};
use auspex_domain::observe::{ProbeOutcome, StorePath};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::closure::PendingParams;
use crate::deploylog::{Action, ActionKind, ActionLog, ActionResult};
use crate::process::{End, Limits, OnExit, describe_status, run_tail, spawn_error};
use crate::ssh::{ProbeParams, SshStartError, connect, probe_argv};
use crate::text::{lossy, reason};

/// How much of stdout is kept: far above 100 generations. A longer answer loses its start,
/// and with it the marker, so it is refused.
pub const STDOUT_CAP: usize = 256 * 1024;

/// How much of stderr's tail is kept.
pub const STDERR_CAP: usize = 16 * 1024;

/// The generations of `target`'s system profile, or one line saying why not.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired; ssh's process group has been killed and reaped.
pub async fn generations(
    target: &Target,
    params: &ProbeParams<'_>,
    cancel: &CancellationToken,
) -> Result<Result<Generations, String>, Cancelled> {
    const WHAT: &str = "generations query";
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
            "cannot read the generations",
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
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    let limits = Limits {
        stdout: STDOUT_CAP,
        stderr: STDERR_CAP,
        memory: None,
    };
    let ran = match run_tail(
        cmd,
        Some(generations_script().into_bytes()),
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
        End::Overflow => Err(format!("{WHAT} printed too much")),
        End::Exited(status) if !status.success() => Err(with_stderr(format!(
            "{WHAT} {}",
            describe_status(Some(status))
        ))),
        End::Exited(_) if !ran.stdout_eof => Err(format!(
            "{WHAT} exited, but its output was not read to the end (something still held it open)"
        )),
        End::Exited(_) if ran.stdout_truncated => Err(format!("{WHAT} printed too much")),
        End::Exited(_) => parse_generations(&lossy(&ran.stdout))
            .map(|mut read| {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
                read.compare_clock(now);
                read
            })
            .map_err(|why| format!("{WHAT}: {why}")),
    })
}

fn entry(a: Action) -> Entry {
    Entry {
        kind: match a.kind {
            ActionKind::Deploy => Kind::Deploy,
            ActionKind::Build => Kind::Build,
            ActionKind::Reboot => Kind::Reboot,
            ActionKind::Rollback => Kind::Rollback,
            ActionKind::Freeze => Kind::Freeze,
            ActionKind::Unfreeze => Kind::Unfreeze,
        },
        started: a.started_at.unix_millis() / 1000,
        finished: a.ended_at.map(|t| t.unix_millis() / 1000),
        result: a.result.map(|r| match r {
            ActionResult::Succeeded => Ended::Succeeded,
            ActionResult::Failed => Ended::Failed,
            ActionResult::Cancelled => Ended::Cancelled,
            ActionResult::TimedOut => Ended::TimedOut,
            ActionResult::Interrupted => Ended::Interrupted,
        }),
        // The file is editable by whoever owns it, and programs other than this write text.
        who: auspex_domain::text::sanitize_line(&a.who),
        host: auspex_domain::text::sanitize_line(&a.host),
        commit: a.fleet_commit,
        dirty: a.fleet_dirty,
        system: a.system_path.and_then(|p| StorePath::new(p).ok()),
        closure_bytes: a.closure_bytes,
    }
}

/// The newest rows of `machine` in `log`.
///
/// # Errors
///
/// One line: the log could not be read.
pub async fn timeline(log: &ActionLog, machine: &str) -> Result<Timeline, String> {
    let mut rows = log
        .recent(machine, TIMELINE_ROWS + 1)
        .await
        .map_err(|e| e.to_string())?;
    let older = rows.len() > TIMELINE_ROWS;
    rows.truncate(TIMELINE_ROWS);
    Ok(Timeline {
        entries: rows.into_iter().map(entry).collect(),
        older,
    })
}

/// The closure size of `path` if it is in the local store: one bounded `nix path-info`, no
/// cache, no evaluation, no download. Unknown is `None`.
pub async fn local_closure_bytes(
    nix: &OsStr,
    path: &StorePath,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Option<u64> {
    let params = PendingParams {
        nix,
        nix_store: nix,
        cache_url: None,
        timeout,
    };
    let sizes = crate::preflight::closure_size(path, &params, cancel)
        .await
        .ok()?
        .ok()?;
    sizes
        .iter()
        .try_fold(0_u64, |sum, (_, bytes)| sum.checked_add(*bytes))
}
