//! The flake as a machine runs it: the reference that names the deployed commit in the local
//! checkout, or why there is none. Shared by the option diff (AUS-22) and the inspector's `D`.
//!
//! One `git rev-parse` with no way to a remote says whether the commit is there; nothing is
//! fetched.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::Duration;

use auspex_domain::behind::DeployedCommit;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::cache::{GitFailure, GitParams, git_offline};
use crate::nix::FlakeRef;

/// The commit in the local checkout.
pub struct Deployed {
    /// The flake as it was at the commit.
    pub reference: String,
    pub dir: PathBuf,
}

/// The flake as it was at `commit`.
fn at_commit(flake: &FlakeRef, commit: &DeployedCommit) -> String {
    let reference = flake.shallow_safe();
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
    let mut params = GitParams::new();
    params.program = git;
    params.timeout = timeout;
    let object = format!("{}^{{commit}}", commit.id());
    let args = ["rev-parse", "--verify", "--quiet", &object];
    Ok(
        match git_offline(&params, &dir, &args, 4096, cancel).await? {
            Ok(out) if out.strip_suffix(b"\n") == Some(commit.id().as_bytes()) => Ok(Deployed {
                reference: at_commit(flake, commit),
                dir,
            }),
            Ok(_) | Err(GitFailure::Exited { code: Some(1), .. }) => Err(format!(
                "the deployed commit {} is not in the local fleet checkout",
                commit.id().get(..8).unwrap_or_default()
            )),
            Err(e) => Err(e.into_message()),
        },
    )
}
