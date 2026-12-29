//! Every write to the terminal, so that none of them can keep auspex from ending.
//!
//! A terminal nobody reads (Ctrl-S, a frozen terminal or multiplexer) takes no more bytes once
//! its buffer is full, and a plain `write` then blocks for good. The thread that draws is the one
//! that handles signals, so a `SIGTERM` did nothing and only `SIGKILL` ended auspex (AUS-55).
//!
//! So auspex writes through a handle of its own on the terminal, opened non-blocking, and waits
//! for room itself. While nothing asks auspex to end it waits for as long as it takes, and the
//! screen is correct when the terminal is read again. Once something does (a signal, `q`, a
//! panic) a terminal that takes nothing for [`GIVE_UP`] is given up on: from then on what does not
//! fit at once is dropped, the restoring of the screen included, and the way out goes on. The
//! terminal's modes are not writes and are restored either way.
//!
//! **A handle of our own**, not `O_NONBLOCK` on stdout: that flag belongs to the open file
//! description, which the parent shell and ssh (`s`) share.
//!
//! **Not a watchdog**: nothing wakes a `write` already blocked on a pty from outside. Flushing
//! the output queue (`tcflush`) and putting `/dev/null` over the descriptor were both tried on a
//! real pty and left it blocked.
//!
//! What is not a terminal (a pipe, a file) is written as ever.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustix::fs::OFlags;
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};

/// How long a terminal may take nothing, once auspex is ending, before it is given up on.
pub const GIVE_UP: Duration = Duration::from_secs(2);

/// The longest pause between two tries while the terminal takes nothing.
const PAUSE_MAX: Duration = Duration::from_millis(50);

/// auspex is ending for a reason that is not a signal: `q`, a failure, a panic.
static ENDING: AtomicBool = AtomicBool::new(false);
/// ssh has the terminal, and Ctrl-C and Ctrl-\ with it.
static LENT: AtomicBool = AtomicBool::new(false);
/// A terminal took nothing for [`GIVE_UP`]: nothing waits for it any more.
static GAVE_UP: AtomicBool = AtomicBool::new(false);
static SIGNALS: OnceLock<Signals> = OnceLock::new();

/// Which of the termination signals have arrived.
struct Signals {
    /// `SIGTERM` and `SIGHUP`.
    always: Arc<AtomicBool>,
    /// `SIGINT` and `SIGQUIT`: ssh's while it has the terminal.
    interrupts: Arc<AtomicBool>,
}

/// Notes the termination signals, for the writes to see.
///
/// Flags set by the signal handler itself rather than a task on the runtime, which may have no
/// thread free to run it while a write is waiting. Beside [`auspex_effects::Termination`], which
/// still is what acts on them, and called after it: the default action (dying) is its to replace.
///
/// # Errors
///
/// When a handler cannot be registered with the operating system.
pub fn watch_signals() -> io::Result<()> {
    let signals = Signals {
        always: Arc::default(),
        interrupts: Arc::default(),
    };
    for (signal, flag) in [
        (SIGTERM, &signals.always),
        (SIGHUP, &signals.always),
        (SIGINT, &signals.interrupts),
        (SIGQUIT, &signals.interrupts),
    ] {
        signal_hook::flag::register(signal, Arc::clone(flag))?;
    }
    let _ = SIGNALS.set(signals);
    Ok(())
}

/// auspex is ending: from here on no write waits for the terminal for more than [`GIVE_UP`].
pub fn end() {
    ENDING.store(true, Ordering::SeqCst);
}

/// The terminal is ssh's: its Ctrl-C and Ctrl-\ reach auspex too and end nothing.
pub fn lend() {
    LENT.store(true, Ordering::SeqCst);
}

/// The terminal is auspex's again, and what was typed at ssh is forgotten.
pub fn take_back() {
    if let Some(signals) = SIGNALS.get() {
        signals.interrupts.store(false, Ordering::SeqCst);
    }
    LENT.store(false, Ordering::SeqCst);
}

/// Whether a terminal was given up on, so that what was written to it may not have arrived.
#[must_use]
pub fn gave_up() -> bool {
    GAVE_UP.load(Ordering::SeqCst)
}

fn ending() -> bool {
    ENDING.load(Ordering::SeqCst)
        || SIGNALS.get().is_some_and(|s| {
            s.always.load(Ordering::SeqCst)
                || (!LENT.load(Ordering::SeqCst) && s.interrupts.load(Ordering::SeqCst))
        })
}

/// Our own non-blocking handle on the terminal `fd` is, if it is one.
fn open(fd: BorrowedFd<'_>) -> Option<File> {
    if !rustix::termios::isatty(fd) {
        return None;
    }
    let flags = (OFlags::NONBLOCK | OFlags::NOCTTY).bits();
    let open = |path: PathBuf| {
        OpenOptions::new()
            .write(true)
            .custom_flags(i32::try_from(flags).unwrap_or_default())
            .open(path)
            .ok()
    };
    let named = rustix::termios::ttyname(fd, Vec::new())
        .ok()
        .and_then(|name| name.into_string().ok())
        .and_then(|name| open(PathBuf::from(name)));
    // A terminal of another user's (after `su`) cannot be opened by name. `/dev/tty` is the
    // controlling terminal, so only where `fd` is that one.
    named.or_else(|| {
        rustix::termios::tcgetpgrp(fd)
            .is_ok()
            .then(|| open(PathBuf::from("/dev/tty")))
            .flatten()
    })
}

/// Writes all of `bytes` to `tty`, waiting for room as the module says. A terminal given up on is
/// not an error: the run ends as it would have, with the same exit code.
fn write_waiting(mut tty: &File, mut bytes: &[u8]) -> io::Result<()> {
    let mut pause = Duration::from_millis(1);
    // Since when nothing was taken *while auspex was ending*: the limit starts at whichever of
    // the two came later.
    let mut stuck: Option<Instant> = None;
    while !bytes.is_empty() {
        match tty.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                bytes = &bytes[written..];
                pause = Duration::from_millis(1);
                stuck = None;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if gave_up() {
                    break;
                }
                if ending() && stuck.get_or_insert_with(Instant::now).elapsed() >= GIVE_UP {
                    GAVE_UP.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(PAUSE_MAX);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes and flushes `bytes` to stdout.
///
/// # Errors
///
/// The write failed (a closed pipe, a terminal that is gone). Giving up on a terminal is not one.
pub fn write_stdout(bytes: &[u8]) -> io::Result<()> {
    static TTY: OnceLock<Option<File>> = OnceLock::new();
    let mut out = io::stdout().lock();
    out.flush()?;
    TTY.get_or_init(|| open(rustix::stdio::stdout()))
        .as_ref()
        .map_or_else(
            || out.write_all(bytes).and_then(|()| out.flush()),
            |tty| write_waiting(tty, bytes),
        )
}

/// Writes and flushes `bytes` to stderr.
///
/// # Errors
///
/// As [`write_stdout`].
pub fn write_stderr(bytes: &[u8]) -> io::Result<()> {
    static TTY: OnceLock<Option<File>> = OnceLock::new();
    // Held for the whole write, so two threads' lines do not mix.
    let mut err = io::stderr().lock();
    TTY.get_or_init(|| open(rustix::stdio::stderr()))
        .as_ref()
        .map_or_else(
            || err.write_all(bytes).and_then(|()| err.flush()),
            |tty| write_waiting(tty, bytes),
        )
}

/// stdout for the TUI: what is written is kept until the flush, which [`write_stdout`] does.
///
/// Give `crossterm::execute!` a variable, not a call of [`Screen::default`]: the macro evaluates
/// its writer twice, and would flush another one than it queued into.
#[derive(Debug, Default)]
pub struct Screen(Vec<u8>);

impl Write for Screen {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let written = write_stdout(&self.0);
        self.0.clear();
        written
    }
}

/// The terminal the TUI draws on.
pub type Tui = ratatui::Terminal<ratatui::backend::CrosstermBackend<Screen>>;

/// What `ratatui::try_init` does, on [`Screen`] and without its panic hook.
///
/// # Errors
///
/// The terminal cannot be taken.
pub fn init() -> io::Result<Tui> {
    crossterm::terminal::enable_raw_mode()?;
    let mut screen = Screen::default();
    crossterm::execute!(screen, crossterm::terminal::EnterAlternateScreen)?;
    ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(Screen::default()))
}

/// What `ratatui::restore` does, on [`Screen`]: raw mode off, the alternate screen left.
pub fn restore() {
    // The modes first: they are not writes, and matter most.
    let mut screen = Screen::default();
    if let Err(e) = crossterm::terminal::disable_raw_mode()
        .and_then(|()| crossterm::execute!(screen, crossterm::terminal::LeaveAlternateScreen))
    {
        crate::log::to_stderr(&format!("Failed to restore terminal: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_keeps_what_is_written_until_the_flush() {
        let mut screen = Screen::default();
        screen.write_all(b"one ").unwrap();
        screen.write_all(b"two").unwrap();
        assert_eq!(screen.0, b"one two");
    }
}
