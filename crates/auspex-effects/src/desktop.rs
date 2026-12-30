//! A desktop notification: `notify-send` with an argument vector, never through a shell.

use std::ffi::OsStr;
use std::io;
use std::time::Duration;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::process::{self, End, Limits, OnExit};
use crate::text::{capped, last_line, lossy};

/// The program, found on `PATH`.
pub const DEFAULT_NOTIFY_SEND: &str = "notify-send";

/// How long one call may take.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// Why no notification was shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// There is no such program.
    Missing,
    /// It ran, or tried to, and did not work.
    Failed(String),
}

/// The body is Pango markup to most notification daemons, and `notify-send` undoes backslash
/// escapes in it first (`g_strcompress`), which would turn `\074` back into `<`. The title it
/// takes as it is.
fn escaped(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The last line the program wrote to stderr, without the title and the body should it quote
/// them: the line goes to the log.
fn said(stderr: &[u8], title: &str, body: &str) -> Option<String> {
    let mut line = last_line(&lossy(stderr))?;
    for text in [escaped(body).as_str(), body, title] {
        if !text.is_empty() {
            line = line.replace(text, "…");
        }
    }
    Some(line)
}

/// Shows `body` under `title`. `--` ends the options, so neither can be read as one.
///
/// # Errors
///
/// `Err(Cancelled)` through `cancel`, the process group killed and reaped.
pub async fn notify(
    program: &OsStr,
    title: &str,
    body: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Result<(), Failure>, Cancelled> {
    // What failures call it: what was configured, which need not be `notify-send`.
    let name = program.to_string_lossy();
    let failure = |why: String| Failure::Failed(capped(&format!("{name}: {why}")));
    let failed = |e: &io::Error| {
        Ok(Err(if e.kind() == io::ErrorKind::NotFound {
            Failure::Missing
        } else {
            failure(e.to_string())
        }))
    };
    let mut cmd = match process::command(program) {
        Ok(c) => c,
        Err(e) => return failed(&e),
    };
    cmd.arg("--app-name=auspex")
        .arg("--")
        .arg(title)
        .arg(escaped(body));
    let limits = Limits {
        stdout: 4096,
        stderr: 4096,
        memory: None,
    };
    let ran = process::run(
        cmd,
        None,
        OnExit::KillGroup,
        limits,
        Instant::now() + timeout,
        cancel,
    )
    .await;
    Ok(match ran {
        Err(e) => return failed(&e),
        Ok(ran) => match ran.end {
            End::Exited(status) if status.success() => Ok(()),
            End::Cancelled => return Err(Cancelled),
            End::TimedOut => Err(failure("did not finish".to_owned())),
            End::Overflow => Err(failure("printed too much".to_owned())),
            End::Exited(status) => Err(failure(
                said(&ran.stderr, title, body)
                    .map_or_else(|| status.to_string(), |line| format!("{status}: {line}")),
            )),
        },
    })
}
