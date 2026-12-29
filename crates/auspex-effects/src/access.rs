//! The two evaluations behind the option diff (AUS-22): the access options of a machine at the
//! deployed commit, and as the fleet is now.
//!
//! The deployed commit is read from the local repository: one `git rev-parse` with no way to a
//! remote says whether it is there, and `nix` is given `git+file:…?rev=` of the same
//! repository. Nothing is fetched, and `nix` runs with `--offline`, so it substitutes nothing
//! either. Each side is one `nix eval --json` of [`auspex_domain::access::nix_apply`], which
//! selects fields by name; both run under one time budget.

use std::ffi::OsStr;
use std::time::Duration;

use auspex_domain::access::{AccessConfig, nix_apply, parse_config};
use auspex_domain::behind::DeployedCommit;
use auspex_domain::text::sanitize_line;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::cache::{GitFailure, GitParams, git_offline};
use crate::nix::{FlakeRef, STDERR_CAP};
use crate::process::{End, Limits, OnExit, command, describe_status, run, spawn_error};
use crate::text::{lossy, reason};

/// The most one side may print.
pub const STDOUT_CAP: usize = 512 * 1024;

/// The most of a reason that is kept.
const WHY_CHARS: usize = 300;

/// The deployed side and the pending one, or why they cannot be compared.
pub type AccessAnswer = Result<(AccessConfig, AccessConfig), String>;

/// What the comparison runs with.
#[derive(Debug, Clone)]
pub struct AccessParams<'a> {
    pub nix: &'a OsStr,
    pub git: &'a OsStr,
    /// One budget for the commit lookup and both evaluations.
    pub timeout: Duration,
}

fn clip(text: &str) -> String {
    sanitize_line(text).chars().take(WHY_CHARS).collect()
}

/// The exact argv (after the program) of one side's evaluation.
#[must_use]
pub fn eval_argv(installable: &str) -> Vec<String> {
    vec![
        "eval".to_owned(),
        "--json".to_owned(),
        "--offline".to_owned(),
        "--no-write-lock-file".to_owned(),
        "--apply".to_owned(),
        nix_apply(),
        "--".to_owned(),
        installable.to_owned(),
    ]
}

/// The flake as it was at `commit`.
fn at_commit(flake: &FlakeRef, commit: &DeployedCommit) -> String {
    let reference = flake.shallow_safe();
    let joiner = if reference.contains('?') { '&' } else { '?' };
    format!("{reference}{joiner}rev={}", commit.id())
}

fn installable(reference: &str, machine: &str) -> String {
    format!("{reference}#nixosConfigurations.\"{machine}\"")
}

/// Evaluates both sides for `machine`.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired; whatever ran has been killed and reaped.
pub async fn access(
    params: &AccessParams<'_>,
    flake: &FlakeRef,
    machine: &str,
    commit: &DeployedCommit,
    cancel: &CancellationToken,
) -> Result<AccessAnswer, Cancelled> {
    let deadline = Instant::now() + params.timeout;
    if machine.contains(['"', '\\', '$']) || machine.chars().any(char::is_control) {
        return Ok(Err("the machine's name cannot be named to nix".to_owned()));
    }
    if commit.dirty() {
        return Ok(Err(
            "it was deployed from a tree with uncommitted changes".to_owned()
        ));
    }
    let (true, Some(dir)) = (flake.is_git(), flake.local_dir()) else {
        return Ok(Err(
            "the fleet is not a local git repository, so the deployed commit cannot be read"
                .to_owned(),
        ));
    };
    let mut git = GitParams::new();
    git.program = params.git;
    git.timeout = params.timeout;
    let object = format!("{}^{{commit}}", commit.id());
    let args = ["rev-parse", "--verify", "--quiet", &object];
    match git_offline(&git, &dir, &args, 4096, cancel).await? {
        Ok(out) if out.strip_suffix(b"\n") == Some(commit.id().as_bytes()) => {}
        Ok(_) | Err(GitFailure::Exited { code: Some(1), .. }) => {
            return Ok(Err(format!(
                "the deployed commit {} is not in the local fleet checkout",
                commit.id().get(..8).unwrap_or_default()
            )));
        }
        Err(e) => return Ok(Err(clip(&e.into_message()))),
    }
    let old = installable(&at_commit(flake, commit), machine);
    let new = installable(flake.as_str(), machine);
    let old = match side(params, "deployed", &old, deadline, cancel).await? {
        Ok(c) => c,
        Err(why) => return Ok(Err(why)),
    };
    Ok(side(params, "pending", &new, deadline, cancel)
        .await?
        .map(|new| (old, new)))
}

async fn side(
    params: &AccessParams<'_>,
    which: &str,
    installable: &str,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Result<AccessConfig, String>, Cancelled> {
    let what = format!("evaluating the {which} configuration");
    let mut cmd = match command(params.nix) {
        Ok(c) => c,
        Err(e) => return Ok(Err(clip(&spawn_error(&what, params.nix, &e)))),
    };
    cmd.args(eval_argv(installable));
    let limits = Limits {
        stdout: STDOUT_CAP,
        stderr: STDERR_CAP,
        memory: None,
    };
    let ran = match run(cmd, None, OnExit::KillGroup, limits, deadline, cancel).await {
        Ok(r) => r,
        Err(e) => return Ok(Err(clip(&spawn_error(&what, params.nix, &e)))),
    };
    let failed = |how: String| {
        let stderr = lossy(&ran.stderr);
        Err(clip(&reason(&stderr).map_or_else(
            || format!("{what} {how}"),
            |r| format!("{what} {how}: {r}"),
        )))
    };
    Ok(match ran.end {
        End::Cancelled => return Err(Cancelled),
        End::TimedOut => failed(format!("timed out after {:?}", params.timeout)),
        End::Overflow => failed(format!("printed more than {STDOUT_CAP} bytes")),
        End::Exited(s) if !s.success() => failed(describe_status(Some(s))),
        End::Exited(_) => ran.whole_stdout().map_or_else(
            |_| failed("did not print its whole answer".to_owned()),
            |out| parse_config(&lossy(out)),
        ),
    })
}
