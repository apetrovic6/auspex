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
//! What is not a terminal (a pipe, a file) is written as ever. **So is a terminal that cannot be
//! opened again** (no name to open and not the controlling terminal: another user's pty on
//! stdout, say): writes to it block, and a signal does not end auspex while nobody reads it.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use rustix::fs::OFlags;
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};

/// How long a terminal may take nothing, once auspex is ending, before it is given up on.
pub const GIVE_UP: Duration = Duration::from_secs(2);

/// The longest pause between two tries while the terminal takes nothing.
const PAUSE_MAX: Duration = Duration::from_millis(50);

/// What the writes need to know. A type, so that its rules are testable apart from the process's.
struct State {
    /// auspex is ending for a reason that is not a signal: `q`, a failure, a panic.
    ending: AtomicBool,
    /// ssh has the terminal, and Ctrl-C and Ctrl-\ with it.
    lent: AtomicBool,
    /// A terminal took nothing for the limit: nothing waits for it any more.
    gave_up: AtomicBool,
    /// `SIGTERM` or `SIGHUP` arrived.
    always: LazyLock<Arc<AtomicBool>>,
    /// `SIGINT` or `SIGQUIT` arrived: ssh's while it has the terminal.
    interrupts: LazyLock<Arc<AtomicBool>>,
}

impl State {
    const fn new() -> Self {
        Self {
            ending: AtomicBool::new(false),
            lent: AtomicBool::new(false),
            gave_up: AtomicBool::new(false),
            always: LazyLock::new(Arc::default),
            interrupts: LazyLock::new(Arc::default),
        }
    }

    fn end(&self) {
        self.ending.store(true, Ordering::SeqCst);
    }

    fn lend(&self) {
        self.lent.store(true, Ordering::SeqCst);
    }

    fn take_back(&self) {
        self.interrupts.store(false, Ordering::SeqCst);
        self.lent.store(false, Ordering::SeqCst);
    }

    fn gave_up(&self) -> bool {
        self.gave_up.load(Ordering::SeqCst)
    }

    fn ending(&self) -> bool {
        self.ending.load(Ordering::SeqCst)
            || self.always.load(Ordering::SeqCst)
            || (!self.lent.load(Ordering::SeqCst) && self.interrupts.load(Ordering::SeqCst))
    }
}

static STATE: State = State::new();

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
    for (signal, flag) in [
        (SIGTERM, &STATE.always),
        (SIGHUP, &STATE.always),
        (SIGINT, &STATE.interrupts),
        (SIGQUIT, &STATE.interrupts),
    ] {
        signal_hook::flag::register(signal, Arc::clone(flag))?;
    }
    Ok(())
}

/// auspex is ending: from here on no write waits for the terminal for more than [`GIVE_UP`].
pub fn end() {
    STATE.end();
}

/// The terminal is ssh's: its Ctrl-C and Ctrl-\ reach auspex too and end nothing.
pub fn lend() {
    STATE.lend();
}

/// The terminal is auspex's again, and what was typed at ssh is forgotten.
pub fn take_back() {
    STATE.take_back();
}

/// Whether a terminal was given up on, so that what was written to it may not have arrived.
#[must_use]
pub fn gave_up() -> bool {
    STATE.gave_up()
}

/// Our own non-blocking handle on the terminal `fd` is, if it is one.
fn open(fd: BorrowedFd<'_>) -> Option<File> {
    if !rustix::termios::isatty(fd) {
        return None;
    }
    // No handle rather than one that blocks and is taken for one that does not.
    let flags = i32::try_from((OFlags::NONBLOCK | OFlags::NOCTTY).bits()).ok()?;
    let open = |path: PathBuf| {
        OpenOptions::new()
            .write(true)
            .custom_flags(flags)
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
fn write_waiting(
    state: &State,
    limit: Duration,
    mut tty: &File,
    mut bytes: &[u8],
) -> io::Result<()> {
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
                if state.gave_up() {
                    break;
                }
                if state.ending() && stuck.get_or_insert_with(Instant::now).elapsed() >= limit {
                    state.gave_up.store(true, Ordering::SeqCst);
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

/// Our handle on stdout, where that is a terminal.
fn stdout_tty() -> Option<&'static File> {
    static TTY: OnceLock<Option<File>> = OnceLock::new();
    TTY.get_or_init(|| open(rustix::stdio::stdout())).as_ref()
}

/// Writes and flushes `bytes` to stdout.
///
/// # Errors
///
/// The write failed (a closed pipe, a terminal that is gone). Giving up on a terminal is not one.
pub fn write_stdout(bytes: &[u8]) -> io::Result<()> {
    // std's own buffer is not flushed before writing to our handle: that flush is a blocking write
    // with no limit. Nothing here writes to it (`tests/tty_only.rs`).
    let mut out = io::stdout().lock();
    stdout_tty().map_or_else(
        || out.write_all(bytes).and_then(|()| out.flush()),
        |tty| write_waiting(&STATE, GIVE_UP, tty, bytes),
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
            |tty| write_waiting(&STATE, GIVE_UP, tty, bytes),
        )
}

/// The last thing written to the screen of a terminal that was given up on.
///
/// The output nobody read is thrown away, which makes room, and the alternate screen is left, the
/// cursor shown, and paste and focus reporting switched off. Without it a terminal read again later
/// is left on the TUI's screen. **Nothing may draw after this.** Does nothing where nothing was
/// given up on.
pub fn restore_given_up() {
    if !gave_up() {
        return;
    }
    if let Some(tty) = stdout_tty() {
        // A background process is stopped by `tcflush` on its controlling terminal.
        if rustix::termios::tcgetpgrp(tty).is_ok_and(|g| g == rustix::process::getpgrp()) {
            let _ = rustix::termios::tcflush(tty, rustix::termios::QueueSelector::OFlush);
        }
    }
    let mut screen = Screen::default();
    let _ = crossterm::execute!(
        screen,
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableFocusChange,
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::cursor::Show
    );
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
    // On failure the caller only says so and exits: neither its words nor the restore may wait
    // long for a terminal nobody reads.
    crossterm::terminal::enable_raw_mode().inspect_err(|_| end())?;
    let mut screen = Screen::default();
    crossterm::execute!(screen, crossterm::terminal::EnterAlternateScreen)
        .and_then(|()| {
            ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(Screen::default()))
        })
        // Not with the shell left in raw mode.
        .inspect_err(|_| {
            end();
            restore();
            restore_given_up();
        })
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

    /// A pipe stands in for the terminal: it takes what it has room for, and then nothing.
    fn pipe() -> (io::PipeReader, File) {
        let (reader, writer) = io::pipe().unwrap();
        rustix::fs::fcntl_setfl(&writer, OFlags::NONBLOCK).unwrap();
        (reader, File::from(std::os::fd::OwnedFd::from(writer)))
    }

    #[test]
    fn ctrl_c_is_sshs_while_it_has_the_terminal_and_auspexs_again_after() {
        let state = State::new();
        state.lend();
        state.interrupts.store(true, Ordering::SeqCst);
        assert!(!state.ending(), "typed at ssh");
        state.take_back();
        assert!(!state.ending(), "and forgotten");
        state.interrupts.store(true, Ordering::SeqCst);
        assert!(state.ending(), "auspex's again");
        state.lend();
        state.always.store(true, Ordering::SeqCst);
        assert!(state.ending(), "SIGTERM counts with ssh there too");
    }

    /// Progress restarts the limit: some 1.4 s of writing against a limit of 1 s, with a reader
    /// that takes some every 100 ms, ten times more often than it has to.
    #[test]
    fn a_slow_reader_gets_everything_from_an_auspex_that_is_ending() {
        let (mut reader, writer) = pipe();
        let state = State::new();
        state.end();
        let sent = vec![b'x'; 18 * 16 * 1024];
        let total = sent.len();
        let read = std::thread::spawn(move || {
            let mut got = 0;
            let mut chunk = vec![0; 16 * 1024];
            loop {
                std::thread::sleep(Duration::from_millis(100));
                match io::Read::read(&mut reader, &mut chunk).unwrap() {
                    0 => return got,
                    n => got += n,
                }
            }
        });
        write_waiting(&state, Duration::from_secs(1), &writer, &sent).unwrap();
        drop(writer);
        assert_eq!(read.join().unwrap(), total);
        assert!(!state.gave_up());
    }

    /// One limit, not one per write: 200 writes that each waited again would take 100 s.
    #[test]
    fn a_terminal_given_up_on_is_not_waited_for_again() {
        let (_reader, writer) = pipe();
        let state = State::new();
        state.end();
        let start = Instant::now();
        for _ in 0..200 {
            write_waiting(&state, Duration::from_millis(500), &writer, &[0; 4096]).unwrap();
        }
        assert!(state.gave_up());
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{:?}",
            start.elapsed()
        );
    }
}
