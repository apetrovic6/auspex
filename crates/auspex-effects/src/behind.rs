//! How many commits a deployed revision is behind `HEAD` of the fleet checkout.
//!
//! Four `git` commands (a fifth, to ask whether `HEAD` has a commit, only when one of them
//! could not answer) in the fleet directory, all read-only, all through [`crate::cache`]'s
//! hardened runner with no way to a remote, under one time budget: is the checkout shallow, is
//! the commit here, and how many commits are on each side of it. The only argument that is not a
//! constant is a [`DeployedCommit`]'s id, which is nothing but hex digits.
//!
//! `HEAD` is the local checkout's: nothing is fetched first.

use std::path::Path;

use auspex_domain::behind::{
    BehindAnswer, BehindUnknown, CommitsBehind, DeployedCommit, parse_left_right,
};
use auspex_domain::text::sanitize_line;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::cache::{GitFailure, GitParams, git_offline};
use crate::nix::FlakeRef;
use crate::preflight::within;

/// The most output of any of these commands kept: each prints one short line.
const CAP: usize = 4096;

/// What `rev-parse` is asked for to name the commit `HEAD` is at.
#[allow(clippy::literal_string_with_formatting_args)]
pub(crate) const HEAD_COMMIT: &str = "HEAD^{commit}";

/// The most of git's own words kept in a reason.
const WHY_CHARS: usize = 300;

/// Where `commit` stands against `HEAD` of the fleet checkout, in at most `params.timeout` in
/// all. A fleet that is not a local directory is an answer, not a failure.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired; the process group has been killed and reaped.
pub async fn commits_behind(
    params: &GitParams<'_>,
    flake: &FlakeRef,
    commit: &DeployedCommit,
    cancel: &CancellationToken,
) -> Result<BehindAnswer, Cancelled> {
    // Such a reference may name another directory (`?dir=`) or another commit than the
    // checkout's `HEAD` (`?ref=`), so nothing about the checkout answers for it.
    if flake.has_query() {
        return Ok(Err(BehindUnknown::Query));
    }
    let Some(dir) = flake.local_dir() else {
        return Ok(Err(BehindUnknown::NotARepository(
            "it is not a local directory".to_owned(),
        )));
    };
    let budget = params.timeout;
    let child = cancel.child_token();
    Ok(
        within(budget, &child, look(params, &dir, commit, &child), cancel)
            .await?
            .unwrap_or_else(|| {
                Err(BehindUnknown::Git(format!(
                    "counting commits timed out after {budget:?}"
                )))
            }),
    )
}

fn why(failure: GitFailure) -> String {
    sanitize_line(&failure.into_message())
        .chars()
        .take(WHY_CHARS)
        .collect()
}

/// `otherwise`, unless what is really wrong is that `HEAD` names no commit (a branch nothing
/// was committed to yet).
async fn or_no_head(
    params: &GitParams<'_>,
    dir: &Path,
    otherwise: BehindUnknown,
    cancel: &CancellationToken,
) -> Result<BehindUnknown, Cancelled> {
    let args = ["rev-parse", "--verify", "--quiet", HEAD_COMMIT];
    Ok(match git_offline(params, dir, &args, CAP, cancel).await? {
        Err(GitFailure::Exited { code: Some(1), .. }) => BehindUnknown::NoHead,
        _ => otherwise,
    })
}

async fn look(
    params: &GitParams<'_>,
    dir: &Path,
    commit: &DeployedCommit,
    cancel: &CancellationToken,
) -> Result<BehindAnswer, Cancelled> {
    // Asked first: in a shallow clone the commit may well be here and the count still be wrong.
    let args = ["rev-parse", "--is-shallow-repository"];
    match git_offline(params, dir, &args, CAP, cancel).await? {
        Ok(out) if out == b"false\n" => {}
        Ok(out) if out == b"true\n" => return Ok(Err(BehindUnknown::Shallow)),
        Ok(_) => {
            return Ok(Err(BehindUnknown::Git(
                "git rev-parse did not say whether the checkout is shallow".to_owned(),
            )));
        }
        // git died with its own `fatal`: no repository here (or one it will not touch, which it
        // says). Other statuses are not git's word: `prlimit` exits 127 when there is no git.
        Err(
            e @ GitFailure::Exited {
                code: Some(128), ..
            },
        ) => {
            return Ok(Err(BehindUnknown::NotARepository(why(e))));
        }
        Err(e) => return Ok(Err(BehindUnknown::Git(why(e)))),
    }

    // The id git resolves must be the one asked for: a 40-digit text is also an abbreviation
    // in a SHA-256 repository, and a 64-digit one can be a branch name in a SHA-1 one.
    let object = format!("{}^{{commit}}", commit.id());
    let args = ["rev-parse", "--verify", "--quiet", &object];
    match git_offline(params, dir, &args, CAP, cancel).await? {
        Ok(out) if out.strip_suffix(b"\n") == Some(commit.id().as_bytes()) => {}
        // `--quiet` makes "there is no such commit" a silent exit 1.
        Ok(_) | Err(GitFailure::Exited { code: Some(1), .. }) => {
            let why = BehindUnknown::NotInCheckout;
            return Ok(Err(or_no_head(params, dir, why, cancel).await?));
        }
        Err(e) => return Ok(Err(BehindUnknown::Git(why(e)))),
    }

    // Read once, and the count taken against that: whoever looks at these commits later is told
    // which they were.
    let args = ["rev-parse", "--verify", "--quiet", HEAD_COMMIT];
    let head = match git_offline(params, dir, &args, CAP, cancel).await? {
        Ok(out) => {
            let id = std::str::from_utf8(&out)
                .ok()
                .and_then(|s| s.strip_suffix('\n'));
            match id.and_then(DeployedCommit::parse) {
                Some(head) => head.id().to_owned(),
                None => {
                    return Ok(Err(BehindUnknown::Git(
                        "git rev-parse did not print the commit HEAD names".to_owned(),
                    )));
                }
            }
        }
        Err(GitFailure::Exited { code: Some(1), .. }) => return Ok(Err(BehindUnknown::NoHead)),
        Err(e) => return Ok(Err(BehindUnknown::Git(why(e)))),
    };

    let range = format!("{}...{head}", commit.id());
    let args = ["rev-list", "--count", "--left-right", &range, "--"];
    let out = match git_offline(params, dir, &args, CAP, cancel).await? {
        Ok(out) => out,
        Err(e) => return Ok(Err(BehindUnknown::Git(why(e)))),
    };
    Ok(match parse_left_right(&out) {
        Ok((not_in_head, behind)) => Ok(CommitsBehind {
            behind,
            not_in_head,
            dirty: commit.dirty(),
            head,
        }),
        Err(why) => Err(BehindUnknown::Git(why)),
    })
}
