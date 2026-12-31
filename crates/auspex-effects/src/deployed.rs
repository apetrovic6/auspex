//! The flake as a machine runs it: the reference that names the deployed commit in the local
//! checkout, or why there is none. Shared by the option diff (AUS-22) and the inspector's `D`.
//!
//! `git rev-parse` with no way to a remote says whether the commit is there and whether the
//! checkout is shallow; nothing is fetched.
//!
//! A commit whose lock file does not have all its inputs is not compared: nix would take the
//! missing ones as they are today and show that as what was deployed. Nix says so itself when
//! told [`LOCKED_ONLY`] (and not `--no-write-lock-file`, with which it only warns). A `rev=`
//! reference is nothing it could write to.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use auspex_domain::behind::DeployedCommit;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::cache::{GitFailure, GitParams, git_offline};
use crate::nix::FlakeRef;

/// Makes nix fail where it would have to change the lock file.
pub const LOCKED_ONLY: &str = "--no-update-lock-file";

/// Why such a commit is not compared.
pub const UNLOCKED: &str = "the deployed commit does not lock all its inputs";

/// Whether nix failed because of [`LOCKED_ONLY`]: a line of its own words. (The cleaned message
/// is cut at the flake's name. Taken for it wrongly, a commit is only refused.)
#[must_use]
pub fn unlocked(stderr: &[u8]) -> bool {
    crate::text::lossy(stderr)
        .lines()
        .any(|l| l.contains("requires lock file changes") && l.contains(LOCKED_ONLY))
}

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
