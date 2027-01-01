//! The fleet flake's `flake.lock`, read for the inputs view. No process is run (no nix, no git),
//! nothing is fetched and nothing is written.

use std::time::{Duration, Instant};

use auspex_domain::inputs::{Inputs, parse_lock};
use auspex_domain::text::sanitize_line;

use crate::cache::{LockError, lock_file};
use crate::nix::FlakeRef;
use crate::{CancellationToken, Cancelled};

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
        return Err(if reference.has_query() {
            "the fleet's flake reference has a query: which directory it means is not guessed"
                .to_owned()
        } else {
            "the fleet's flake is not a directory on this computer: nothing is fetched".to_owned()
        });
    };
    match lock_file(&dir, stop) {
        Ok(Some((bytes, _))) => parse_lock(&bytes),
        Ok(None) => Err("the fleet's flake has no flake.lock".to_owned()),
        Err(LockError::Dir(why)) => Err(format!(
            "cannot open the flake directory: {}",
            sanitize_line(&why)
        )),
        Err(LockError::File(why)) => Err(format!("flake.lock {}", sanitize_line(&why))),
        Err(LockError::Stopped) => Err("reading flake.lock timed out".to_owned()),
    }
}
