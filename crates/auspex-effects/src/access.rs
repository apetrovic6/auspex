//! The two evaluations behind the option diff (AUS-22): the access options of a machine at the
//! deployed commit, and as the fleet is now.
//!
//! The deployed commit is read from the local repository: one `git rev-parse` with no way to a
//! remote says whether it is there, and `nix` is given `git+file:…?rev=` of the same
//! repository. Each side is one `nix eval --json` of [`auspex_domain::access::nix_apply`],
//! which selects fields by name; both run under one time budget.
//!
//! # No network
//!
//! `--offline` only turns substituters off: a flake input that is not in the store would still
//! be fetched. So `git` may use the `file` protocol alone and every download of `nix`'s own goes
//! to a proxy that is not there. `--max-jobs 0` and no builders keep the daemon from building,
//! and so from fetching, anything for an import-from-derivation.

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use auspex_domain::access::{AccessConfig, nix_apply, parse_config};
use auspex_domain::behind::DeployedCommit;
use auspex_domain::text::sanitize_line;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::cache::{GitFailure, GitParams, git_offline};
use crate::inspect::clean;
use crate::nix::{FlakeRef, STDERR_CAP};
use crate::preflight::tree_state;
use crate::process::{
    End, Limits, OnExit, address_space_limit, command, describe_status, run, spawn_error,
};
use crate::text::lossy;

/// The most one side may print.
pub const STDOUT_CAP: usize = 512 * 1024;

/// What the last look at the tree has at least, however much the evaluations used.
pub const LAST_LOOK: Duration = Duration::from_secs(5);

/// The most of a reason that is kept.
const WHY_CHARS: usize = 300;

/// Where no proxy listens (the discard port), for every download `nix` would make.
const DEAD_PROXY: &str = "http://127.0.0.1:1";

/// The deployed side, the pending one and the tree the pending one is: `HEAD`'s commit when the
/// tree was clean before and after both evaluations, else `None`. Or why they cannot be
/// compared.
///
/// When the look after them failed, the tree is the one seen before and the pending side says so
/// ([`AccessConfig::tree_unsure`]).
pub type AccessAnswer = Result<(AccessConfig, AccessConfig, Option<String>), String>;

/// What the comparison runs with.
#[derive(Debug, Clone)]
pub struct AccessParams<'a> {
    pub nix: &'a OsStr,
    pub git: &'a OsStr,
    /// One budget for the commit lookup and both evaluations.
    pub timeout: Duration,
    /// `eval.max_memory_mb`: each evaluation's address space, where it can be limited (Linux).
    pub max_memory_mib: u32,
}

fn clip(text: &str) -> String {
    let line = sanitize_line(text);
    let mut cut: String = line.chars().take(WHY_CHARS).collect();
    if cut.len() < line.len() {
        cut.pop();
        cut.push('…');
    }
    cut
}

/// What `nix` said went wrong: the message of its final error, with no value in it. The
/// inspector's cleaning ([`clean::error_text`]) does that; the lines it adds are source
/// positions, which the dialog has no room for. `died` is when nix ended before it answered.
fn reason(stderr: &[u8], died: bool) -> String {
    let text = clean::error_text(stderr, died);
    let first = text.lines().next().unwrap_or_default();
    first.strip_prefix("error: ").unwrap_or(first).to_owned()
}

/// Whether `nix` failed for wanting something from the network.
fn wanted_the_network(stderr: &str) -> bool {
    [
        "unable to download",
        "Failed to fetch git repository",
        "transport 'http' not allowed",
        "transport 'https' not allowed",
        "transport 'ssh' not allowed",
        "transport 'git' not allowed",
    ]
    .iter()
    .any(|m| stderr.contains(m))
}

/// The exact argv (after the program) of one side's evaluation.
#[must_use]
pub fn eval_argv(installable: &str) -> Vec<String> {
    vec![
        "eval".to_owned(),
        "--json".to_owned(),
        "--offline".to_owned(),
        // The dead proxy answers at once; do not try it again and again.
        "--download-attempts".to_owned(),
        "1".to_owned(),
        "--max-jobs".to_owned(),
        "0".to_owned(),
        "--builders".to_owned(),
        String::new(),
        "--no-write-lock-file".to_owned(),
        "--apply".to_owned(),
        nix_apply(),
        "--".to_owned(),
        installable.to_owned(),
    ]
}

/// What is left of the one budget.
fn left(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// The flake as it was at `commit`.
fn at_commit(flake: &FlakeRef, commit: &DeployedCommit) -> String {
    let reference = flake.shallow_safe();
    let joiner = if reference.contains('?') { '&' } else { '?' };
    format!("{reference}{joiner}rev={}", commit.id())
}

/// `HEAD`'s commit when no tracked file has changes: then the worktree, which the pending side
/// is evaluated from, is that commit. Judged by the same look as the update dialog's
/// ([`tree_state`]), so the two cannot disagree about what counts as a change.
/// The inner error is a look that failed, which says nothing about the tree.
async fn clean_head(
    git: &GitParams<'_>,
    dir: &Path,
    cancel: &CancellationToken,
) -> Result<Result<Option<String>, String>, Cancelled> {
    let tree = tree_state(git, dir, cancel).await?;
    Ok(tree.map(|t| t.head.filter(|_| t.changed_files == 0)))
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
    git.timeout = left(deadline);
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
    git.timeout = left(deadline);
    let before = clean_head(&git, &dir, cancel).await?.ok().flatten();
    let old = installable(&at_commit(flake, commit), machine);
    let new = installable(flake.as_str(), machine);
    let old = match side(params, "deployed", &old, deadline, cancel).await? {
        Ok(c) => c,
        Err(why) => return Ok(Err(why)),
    };
    let mut new = match side(params, "pending", &new, deadline, cancel).await? {
        Ok(c) => c,
        Err(why) => return Ok(Err(why)),
    };
    for (which, config) in [("deployed", &old), ("pending", &new)] {
        if let Some(why) = config.cannot() {
            return Ok(Err(format!("the {which} configuration: {why}")));
        }
    }
    // Both sides are read: a lockout found in them must not be lost to a late look.
    git.timeout = left(deadline).max(LAST_LOOK);
    let tree = if let Ok(after) = clean_head(&git, &dir, cancel).await? {
        before.filter(|b| after.as_ref() == Some(b))
    } else {
        new.tree_unsure = true;
        before
    };
    Ok(Ok((old, new, tree)))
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
    cmd.env("GIT_ALLOW_PROTOCOL", "file");
    for name in ["http_proxy", "https_proxy", "ftp_proxy", "all_proxy"] {
        cmd.env(name, DEAD_PROXY)
            .env(name.to_ascii_uppercase(), DEAD_PROXY);
    }
    cmd.env_remove("NO_PROXY").env_remove("no_proxy");
    let limits = Limits {
        stdout: STDOUT_CAP,
        stderr: STDERR_CAP,
        memory: address_space_limit(params.max_memory_mib),
    };
    let ran = match run(cmd, None, OnExit::KillGroup, limits, deadline, cancel).await {
        Ok(r) => r,
        Err(e) => return Ok(Err(clip(&spawn_error(&what, params.nix, &e)))),
    };
    let failed = |how: String| {
        let stderr = lossy(&ran.stderr);
        if wanted_the_network(&stderr) {
            return Err(format!(
                "an input of the {which} configuration is no longer in the store, \
                 and auspex does not fetch"
            ));
        }
        // Killed by a signal, a trace line may be where it stopped and not an error.
        let died = matches!(&ran.end, End::Exited(s) if s.code().is_none());
        let why = reason(&ran.stderr, died);
        Err(clip(&format!("{what} {how}: {why}")))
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
