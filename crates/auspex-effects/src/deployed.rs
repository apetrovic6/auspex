//! The flake as a machine runs it: the reference that names the deployed commit in the local
//! checkout, or why there is none. Shared by the option diff (AUS-22) and the inspector's `D`.
//!
//! `git rev-parse` with no way to a remote says whether the commit is there and whether the
//! checkout is shallow; nothing is fetched.
//!
//! A commit whose lock file does not have all its inputs is not compared: nix would take the
//! missing ones as they are today and show that as what was deployed. [`locks_all`] asks
//! `nix flake metadata`, which evaluates no configuration, with [`LOCKED_ONLY`] (and not
//! `--no-write-lock-file`, with which nix only warns). Nix then fails, or, where an input cannot
//! be locked at all, only warns and succeeds. A `rev=` reference is nothing it could write to.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use auspex_domain::behind::DeployedCommit;
use tokio_util::sync::CancellationToken;

use crate::cache::{GitFailure, GitParams, git_offline};
use crate::nix::{FlakeRef, STDERR_CAP};
use crate::process::{End, Limits, OnExit, command, run};
use crate::{Cancelled, offline};

/// Makes nix fail where it would have to change the lock file.
pub const LOCKED_ONLY: &str = "--no-update-lock-file";

/// An input has no lock, and nix could not have given it one.
pub const UNLOCKED: &str = "the deployed commit does not lock all its inputs";

/// Nix would have changed the lock file: it misses an input, has one too many, or is written
/// as another nix writes it.
pub const STALE: &str = "the deployed commit's lock file is not up to date with its flake.nix";

/// Whether nix warned that it cannot lock an input: its own line about the lock file, which it
/// prints also when it then succeeds.
fn warned(stderr: &str) -> bool {
    stderr.lines().any(|l| {
        l.starts_with("warning: not writing lock file of flake '")
            && l.contains("because it has an unlocked input")
    })
}

/// Whether nix failed because of [`LOCKED_ONLY`]: a line of its own words. (The cleaned message
/// is cut at the flake's name. Taken for it wrongly, a commit is only refused.)
fn stale(stderr: &str) -> bool {
    stderr
        .lines()
        .any(|l| l.contains("requires lock file changes") && l.contains(LOCKED_ONLY))
}

/// Why the deployed commit is not known to lock its inputs.
pub enum NotLocked {
    /// Nix was not run.
    Spawn(std::io::Error),
    /// In words for the operator.
    Refused(&'static str),
    /// Nix failed for another reason.
    Failed(ExitStatus, Vec<u8>),
}

/// Whether the lock file of `reference`, a deployed commit, has all its inputs. `memory` is the
/// address space nix may have.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired. The inner error is why it is not compared.
pub async fn locks_all(
    program: &OsStr,
    reference: &str,
    max_memory_mib: u32,
    memory: Option<u64>,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<Result<(), NotLocked>, Cancelled> {
    let mut cmd = match command(program) {
        Ok(cmd) => cmd,
        Err(e) => return Ok(Err(NotLocked::Spawn(e))),
    };
    // A warning is all that tells of an input that cannot be locked: a `nix.conf` or a flake
    // must not turn it off (`warn-dirty` does).
    cmd.args([
        "--extra-experimental-features",
        "nix-command flakes",
        "--option",
        "accept-flake-config",
        "false",
        "--option",
        "warn-dirty",
        "true",
        "flake",
        "metadata",
    ])
    .args(offline::ARGS)
    .args([LOCKED_ONLY, "--", reference])
    .current_dir("/")
    .env(
        "GC_MAXIMUM_HEAP_SIZE",
        (u64::from(max_memory_mib.max(1)) << 20).to_string(),
    );
    let _no_hg = match offline::env(&mut cmd) {
        Ok(guard) => guard,
        Err(e) => return Ok(Err(NotLocked::Spawn(e))),
    };
    let limits = Limits {
        stdout: METADATA_CAP,
        stderr: STDERR_CAP,
        memory,
    };
    let ran = match run(cmd, None, OnExit::KillGroup, limits, deadline, cancel).await {
        Ok(ran) => ran,
        Err(e) => return Ok(Err(NotLocked::Spawn(e))),
    };
    let refused = |why| Ok(Err(NotLocked::Refused(why)));
    let status = match ran.end {
        End::Cancelled => return Err(Cancelled),
        End::TimedOut => return refused("asking what the deployed commit locks timed out"),
        End::Overflow => return refused(TOO_MUCH),
        End::Exited(status) => status,
    };
    let said = crate::text::lossy(&ran.stderr);
    if warned(&said) {
        refused(UNLOCKED)
    } else if !status.success() {
        if stale(&said) {
            refused(STALE)
        } else {
            Ok(Err(NotLocked::Failed(status, ran.stderr)))
        }
    } else if ran.stderr.len() >= STDERR_CAP {
        // Only the end of stderr is kept: the warning may have been before it.
        refused(TOO_MUCH)
    } else {
        Ok(Ok(()))
    }
}

/// What `nix flake metadata` prints is not read.
const METADATA_CAP: usize = 1024 * 1024;

const TOO_MUCH: &str = "nix printed too much to tell what the deployed commit locks";

/// The commit in the local checkout.
pub struct Deployed {
    /// The flake as it was at the commit.
    pub reference: String,
    pub dir: PathBuf,
}

/// The flake as it was at `commit`. Only a shallow checkout is read as one (`shallow=1`):
/// with that nix gives no `revCount`, which the checkout's side would have.
fn at_commit(flake: &FlakeRef, commit: &DeployedCommit, shallow: bool) -> String {
    let reference = if shallow {
        flake.shallow_safe()
    } else {
        flake.as_str().to_owned()
    };
    let joiner = if reference.contains('?') { '&' } else { '?' };
    format!("{reference}{joiner}rev={}", commit.id())
}

/// # Errors
///
/// [`Cancelled`] when `cancel` fired. The inner error is why the deployed source cannot be
/// read, in words for the operator; it is not yet cut to a line's length.
pub async fn find(
    git: &OsStr,
    timeout: Duration,
    flake: &FlakeRef,
    commit: &DeployedCommit,
    cancel: &CancellationToken,
) -> Result<Result<Deployed, String>, Cancelled> {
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
    let started = Instant::now();
    let mut params = GitParams::new();
    params.program = git;
    params.timeout = timeout;
    let object = format!("{}^{{commit}}", commit.id());
    let args = ["rev-parse", "--verify", "--quiet", &object];
    match git_offline(&params, &dir, &args, 4096, cancel).await? {
        Ok(out) if out.strip_suffix(b"\n") == Some(commit.id().as_bytes()) => {}
        Ok(_) | Err(GitFailure::Exited { code: Some(1), .. }) => {
            return Ok(Err(format!(
                "the deployed commit {} is not in the local fleet checkout",
                commit.id().get(..8).unwrap_or_default()
            )));
        }
        Err(e) => return Ok(Err(e.into_message())),
    }
    params.timeout = timeout.saturating_sub(started.elapsed());
    let args = ["rev-parse", "--is-shallow-repository"];
    let shallow = match git_offline(&params, &dir, &args, 64, cancel).await? {
        Ok(out) if out == b"true\n" => true,
        Ok(out) if out == b"false\n" => false,
        Ok(_) => {
            return Ok(Err(
                "git does not say whether the checkout is shallow".to_owned()
            ));
        }
        Err(e) => {
            return Ok(Err(format!(
                "git cannot say whether the checkout is shallow: {}",
                e.into_message()
            )));
        }
    };
    Ok(Ok(Deployed {
        reference: at_commit(flake, commit, shallow),
        dir,
    }))
}
