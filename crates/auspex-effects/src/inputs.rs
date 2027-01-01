//! The fleet flake's `flake.lock`, read for the inputs view. No process is run (no nix, no git),
//! nothing is fetched and nothing is written.

use std::time::{Duration, Instant};

use auspex_domain::inputs::{Inputs, parse_lock};
use auspex_domain::text::sanitize_line;

use crate::cache::{LockError, lock_file};
use crate::nix::FlakeRef;
use crate::safe_fs::ReadError;
use crate::{CancellationToken, Cancelled};

/// The largest `flake.lock` this view parses, far above any real one. Smaller than the cache's,
/// which only hashes the bytes: parsed, 16 MiB can take over a gigabyte.
const MAX_BYTES: u64 = 1024 * 1024;

/// The direct inputs of `flake`, or a sentence saying why there are none to show.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired.
pub async fn read(
    flake: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Result<Inputs, String>, Cancelled> {
    let flake = flake.to_owned();
    let deadline = Instant::now() + timeout;
    let token = cancel.clone();
    let work = tokio::task::spawn_blocking(move || {
        read_now(&flake, &|| {
            token.is_cancelled() || Instant::now() >= deadline
        })
    });
    // A file system that hangs holds its thread, not the view.
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Cancelled),
        done = tokio::time::timeout(timeout, work) => Ok(match done {
            Ok(Ok(read)) => read,
            Ok(Err(e)) => Err(format!("reading flake.lock failed: {e}")),
            Err(_) => Err("reading flake.lock timed out".to_owned()),
        }),
    }
}

fn read_now(flake: &str, stop: &dyn Fn() -> bool) -> Result<Inputs, String> {
    // A reference may carry credentials, so no refusal repeats it.
    let reference = FlakeRef::new(flake)
        .map_err(|_| "the fleet's flake reference is not one auspex accepts".to_owned())?;
    let Some(dir) = reference.local_dir() else {
        return Err(no_directory(&reference).to_owned());
    };
    match lock_file(&dir, MAX_BYTES, stop) {
        Ok(Some((bytes, _))) => parse_lock(&bytes, stop),
        Ok(None) => Err("the fleet's flake has no flake.lock".to_owned()),
        Err(LockError::Dir(e)) => Err(format!(
            "cannot open the flake directory: {}",
            sanitize_line(&match e {
                ReadError::Missing => "it does not exist".to_owned(),
                ReadError::Io(e) => e.to_string(),
                ReadError::NotAFile(_) => "it is not a directory".to_owned(),
                e => format!("{e:?}"),
            })
        )),
        Err(LockError::File(e)) => Err(match e {
            ReadError::Missing => "the fleet's flake has no flake.lock".to_owned(),
            ReadError::NotAFile(what) => format!("flake.lock is {what}; refusing to read it"),
            ReadError::TooBig => "flake.lock is larger than 1 MiB, far above any real one: this \
                                  view does not read it"
                .to_owned(),
            ReadError::Stopped => "reading flake.lock timed out".to_owned(),
            ReadError::Io(e) => {
                format!(
                    "flake.lock cannot be read: {}",
                    sanitize_line(&e.to_string())
                )
            }
        }),
    }
}

/// Why `reference` has no directory to read.
fn no_directory(reference: &FlakeRef) -> &'static str {
    if reference.has_query() {
        "the fleet's flake reference has a query: which directory it means is not guessed"
    } else if reference.as_str().starts_with("git+file:") {
        // A `git+file:` directory inside a repository has one: here there is no repository.
        "the fleet's flake is a git+file reference, and no git repository is there"
    } else {
        "the fleet's flake is not a directory on this computer: nothing is fetched"
    }
}
