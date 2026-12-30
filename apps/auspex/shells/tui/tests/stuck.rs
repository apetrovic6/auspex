//! A terminal nobody reads (AUS-55): auspex on a pty whose buffer is full and whose master is
//! not read, so that its next write blocks, as with Ctrl-S or a frozen multiplexer.
//!
//! Every wait here is [`common::PATIENT`]: none compares with the product's 2 s limit.
//!
//! The built binary for what the demo can show. An update needs a `clan`, and the binary only
//! runs the one the fleet's lock builds in the nix store, so for that the test runs itself on the
//! pty as auspex ([`auspex_as_a_child`]): the real loop over a scripted fleet, whose actions run a
//! fake `clan`. Nothing here runs the real `clan` or `nix`, or touches a real fleet.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use auspex_effects::deploylog::{Identity, OpenParams};
use auspex_effects::freeze::{FreezeStore, fleet_key};
use auspex_effects::{Termination, fleetlock};
use auspex_tui::backend::{Backend, Real};
use auspex_tui::cli::Mode;
use auspex_tui::demo::{self, Demo};
use auspex_tui::keymap::Keymap;
use auspex_tui::log::Log;
use auspex_tui::shell::Shell;
use auspex_tui::theme::Theme;
use auspex_tui::{app, tty};
use common::pty::{
    CURSOR_HIDE, CURSOR_SHOW, ENTER_ALT, LEAVE_ALT, PASTE_OFF, PASTE_ON, Pty, fill, screen, spawn,
    state,
};
use common::{Tools, auspex, cleanup, still_alive_after_wait, tempdir, tools, wait_for_pids};
use rustix::process::Signal;

const SIGNALS: [(Signal, i32); 4] = [
    (Signal::HUP, 1),
    (Signal::INT, 2),
    (Signal::QUIT, 3),
    (Signal::TERM, 15),
];

/// Longer than the product's limit, to show that nothing is given up while nothing ends auspex.
const PAUSE: Duration = Duration::from_secs(4);

/// Where the child finds its fleet, fake programs and state.
const CHILD: &str = "AUSPEX_STUCK_CHILD";

/// What the child does besides being auspex, once `go` exists.
const CHILD_DOES: &str = "AUSPEX_STUCK_CHILD_DOES";

/// Long enough for a frame to be due and blocked: one is drawn every 33 ms. A test that signals
/// too early still passes, on the ordinary way out.
const BLOCKED: Duration = Duration::from_millis(500);

fn demo_on_a_pty(t: &Tools, dir: &Path) -> Pty {
    let mut cmd = auspex(dir);
    cmd.arg("--demo").env("TERM", "xterm-256color");
    let pty = spawn(&cmd, t.get("setsid"));
    pty.wait_for_text("alfrost");
    pty
}

fn freeze_terminal(pty: &mut Pty) {
    pty.stop_reading();
    std::thread::sleep(BLOCKED);
    assert!(pty.running());
}

/// The screen without the NULs the terminal was filled with, which could split a sequence.
fn shown(raw: &[u8]) -> Vec<u8> {
    raw.iter().copied().filter(|b| *b != 0).collect()
}

fn assert_restored(pty: &Pty) {
    let raw = shown(&pty.raw());
    assert!(pty.cooked(), "the terminal is cooked");
    assert_eq!(
        state(&raw, ENTER_ALT, LEAVE_ALT),
        Some(false),
        "main screen"
    );
    assert_eq!(state(&raw, PASTE_ON, PASTE_OFF), Some(false), "paste off");
    assert_eq!(state(&raw, CURSOR_HIDE, CURSOR_SHOW), Some(false), "cursor");
}

#[test]
fn every_signal_ends_auspex_while_the_terminal_is_not_read() {
    let Some(t) = tools(&["setsid"]) else { return };
    for (signal, number) in SIGNALS {
        let dir = tempdir();
        let mut pty = demo_on_a_pty(&t, dir.path());
        freeze_terminal(&mut pty);
        pty.signal(signal);
        let status = pty.wait_exit();
        assert_eq!(status.code(), Some(128 + number), "{signal:?}: {status}");
        assert!(pty.cooked(), "{signal:?}: the modes need no reader");
    }
}

#[test]
fn a_terminal_read_again_within_the_limit_is_restored() {
    let Some(t) = tools(&["setsid"]) else { return };
    let dir = tempdir();
    let mut pty = demo_on_a_pty(&t, dir.path());
    freeze_terminal(&mut pty);
    pty.signal(Signal::TERM);
    pty.read_again();
    assert_eq!(pty.wait_exit().code(), Some(143));
    pty.wait_until("the restore", |raw| {
        state(&shown(raw), CURSOR_HIDE, CURSOR_SHOW) == Some(false)
    });
    assert_restored(&pty);
}

#[test]
fn a_terminal_read_again_after_a_pause_shows_everything() {
    let Some(t) = tools(&["setsid"]) else { return };
    let dir = tempdir();
    let mut pty = demo_on_a_pty(&t, dir.path());
    freeze_terminal(&mut pty);
    std::thread::sleep(PAUSE);
    // Read by a loop that gave up on the frame it was drawing; one that did not is still in it,
    // and takes the key afterwards.
    pty.send(b"?");
    std::thread::sleep(BLOCKED);
    assert!(pty.running());
    pty.read_again();
    pty.wait_until("the whole help", |raw| {
        let screen = screen(&shown(raw));
        screen.contains("half a page down") && screen.contains("search names")
    });
    pty.send(b"q");
    assert_eq!(pty.wait_exit().code(), Some(0));
    pty.wait_until("the restore", |raw| {
        state(&shown(raw), CURSOR_HIDE, CURSOR_SHOW) == Some(false)
    });
    assert_restored(&pty);
}

/// Whether `/proc/<pid>/wchan` says what a sleeping process of ours waits in, which the headless
/// tests need to know that auspex is waiting for the terminal. Skips, loudly, where it does not.
fn wchan_readable(t: &Tools) -> bool {
    let mut child = Command::new(t.get("sleep")).arg("600").spawn().unwrap();
    let wchan = format!("/proc/{}/wchan", child.id());
    let start = Instant::now();
    let mut seen = String::new();
    while start.elapsed() < Duration::from_secs(30) && !seen.contains("nanosleep") {
        seen = std::fs::read_to_string(&wchan).unwrap_or_default();
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    let readable = seen.contains("nanosleep");
    if !readable {
        assert!(
            !common::in_nix_build(),
            "/proc/<pid>/wchan is not readable inside the Nix build (read {seen:?})"
        );
        eprintln!("SKIPPED: /proc/<pid>/wchan is not readable here (read {seen:?})");
    }
    readable
}

/// Until one thread of `pty`'s process is waiting for room on the terminal: in `nanosleep` in ten
/// samples running, some 200 ms. auspex has other short sleeps (lock retries, polls of a child),
/// none that lasts so long in these runs. Any thread: a log line is written by the one that has it.
fn wait_until_blocked(pty: &mut Pty) {
    let start = Instant::now();
    let comm = format!("/proc/{}/comm", pty.pid);
    let tasks = format!("/proc/{}/task", pty.pid);
    let mut samples: HashMap<PathBuf, u32> = HashMap::new();
    while !samples.values().any(|&n| n >= 10) {
        assert!(
            start.elapsed() < common::PATIENT,
            "auspex never waited for the terminal: {}",
            common::pty::threads(pty.pid)
        );
        std::thread::sleep(Duration::from_millis(20));
        // A zombie keeps its name and would be sampled for good.
        assert!(
            pty.running(),
            "auspex exited before it waited for the terminal: {:?}",
            pty.wait_exit()
        );
        if !std::fs::read_to_string(&comm).is_ok_and(|c| c.starts_with("auspex")) {
            continue;
        }
        for thread in std::fs::read_dir(&tasks).into_iter().flatten().flatten() {
            let waits = std::fs::read_to_string(thread.path().join("wchan"))
                .is_ok_and(|w| w.contains("nanosleep"));
            let n = samples.entry(thread.path()).or_default();
            *n = if waits { *n + 1 } else { 0 };
        }
    }
}

#[test]
fn a_signal_ends_a_headless_run_whose_log_lines_cannot_be_written() {
    let Some(t) = tools(&["setsid", "sleep"]) else {
        return;
    };
    if !wchan_readable(&t) {
        return;
    }
    let dir = tempdir();
    let built = auspex(dir.path());
    // Held back until the terminal is full, so that the first log line finds it so.
    let mut cmd = Command::new(t.get("sh"));
    cmd.arg("-c")
        .arg(format!(
            "while [ ! -e '{go}' ]; do '{sleep}' 0.02; done; exec \"$0\" --demo --plain >/dev/null",
            go = dir.path().join("go").display(),
            sleep = t.get("sleep").display(),
        ))
        .arg(built.get_program());
    for (k, v) in built.get_envs() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let mut pty = spawn(&cmd, t.get("setsid"));
    pty.stop_reading();
    std::fs::write(dir.path().join("go"), "").unwrap();
    wait_until_blocked(&mut pty);
    pty.signal(Signal::TERM);
    assert_eq!(pty.wait_exit().code(), Some(143));
}

/// What was not read is thrown away once the terminal is given up on, so that the screen is left
/// as it was found by a terminal that is read later.
#[test]
fn a_terminal_read_after_auspex_has_gone_is_not_left_on_its_screen() {
    let Some(t) = tools(&["setsid"]) else { return };
    let dir = tempdir();
    let mut pty = demo_on_a_pty(&t, dir.path());
    freeze_terminal(&mut pty);
    pty.signal(Signal::TERM);
    assert_eq!(pty.wait_exit().code(), Some(143));
    pty.read_again();
    pty.wait_until("the restore", |raw| {
        let raw = shown(raw);
        state(&raw, ENTER_ALT, LEAVE_ALT) == Some(false)
            && state(&raw, CURSOR_HIDE, CURSOR_SHOW) == Some(false)
    });
    assert_restored(&pty);
}

/// The test binary as auspex on a pty, over the scripted fleet: [`auspex_as_a_child`].
fn child_on_a_pty(t: &Tools, dir: &Path, does: &str) -> Pty {
    std::fs::create_dir_all(dir.join("fleet")).unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "auspex_as_a_child", "--nocapture"])
        .env(CHILD, dir)
        .env(CHILD_DOES, does)
        .env("TERM", "xterm-256color");
    let pty = spawn(&cmd, t.get("setsid"));
    pty.wait_for_text("alfrost");
    pty
}

fn said(raw: &[u8], what: &str) -> bool {
    String::from_utf8_lossy(&shown(raw)).contains(what)
}

#[test]
fn a_panic_on_the_loop_thread_ends_auspex_while_the_terminal_is_not_read() {
    let Some(t) = tools(&["setsid"]) else { return };
    let dir = tempdir();
    let mut pty = child_on_a_pty(&t, dir.path(), "panic-on-the-loop");
    // Only paused: a loop blocked in a frame cannot panic. It fills the terminal itself.
    pty.pause_reading();
    std::fs::write(dir.path().join("go"), "").unwrap();
    assert_eq!(pty.wait_exit().code(), Some(101));
    assert!(pty.cooked());
    pty.read_again();
    pty.wait_until("the message and the restore", |raw| {
        said(raw, "boom on the loop thread")
            && state(&shown(raw), ENTER_ALT, LEAVE_ALT) == Some(false)
    });
}

#[test]
fn a_panic_in_a_task_ends_auspex_while_the_terminal_is_not_read() {
    let Some(t) = tools(&["setsid"]) else { return };
    let dir = tempdir();
    let mut pty = child_on_a_pty(&t, dir.path(), "panic-in-a-task");
    freeze_terminal(&mut pty);
    std::fs::write(dir.path().join("go"), "").unwrap();
    assert_eq!(pty.wait_exit().code(), Some(2));
    assert!(pty.cooked());
    pty.read_again();
    pty.wait_until("what ended the run", |raw| {
        said(raw, "a panic in a task ended the run: boom in a task")
    });
}

/// `q`, and the terminal freezes while auspex is on its way out: it is held there by the
/// uncordon of a node, so that the freeze comes before the restore and not by chance.
#[test]
fn a_terminal_that_freezes_after_q_does_not_hold_the_exit() {
    let Some(t) = tools(&["setsid", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    t.script(
        dir.path(),
        "kubectl",
        ": > '@dir@/holding'\nwhile [ ! -e '@dir@/release' ]; do @sleep@ 0.02; done\nexit 1",
    );
    let mut pty = child_on_a_pty(&t, dir.path(), "");
    pty.send(b"q");
    pty.wait_until("the uncordon", |_| dir.path().join("holding").exists());
    pty.stop_reading();
    std::fs::write(dir.path().join("release"), "").unwrap();
    assert_eq!(pty.wait_exit().code(), Some(0));
    assert!(pty.cooked());
    pty.read_again();
    pty.wait_until("the node named and the screen restored", |raw| {
        said(raw, "node luna is STILL CORDONED")
            && state(&shown(raw), ENTER_ALT, LEAVE_ALT) == Some(false)
    });
}

/// Headless writes its report to the terminal in one go.
#[test]
fn a_signal_ends_a_headless_run_whose_report_cannot_be_written() {
    let Some(t) = tools(&["setsid", "sleep"]) else {
        return;
    };
    if !wchan_readable(&t) {
        return;
    }
    let dir = tempdir();
    let built = auspex(dir.path());
    // stderr away: the log lines come first, and a run blocked on one of those has not got as
    // far as the report.
    let mut cmd = Command::new(t.get("sh"));
    cmd.args(["-c", "exec \"$0\" --demo --plain 2>/dev/null"])
        .arg(built.get_program());
    for (k, v) in built.get_envs() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let mut pty = spawn(&cmd, t.get("setsid"));
    pty.stop_reading();
    // Until the main thread is waiting for room to write the report, which is due only after
    // the demo's scan and its wait for the counts of files (some 30 s): a signal before that
    // ends the run on the ordinary way out.
    wait_until_blocked(&mut pty);
    std::thread::sleep(PAUSE);
    assert!(pty.running(), "it waits for the terminal");
    pty.signal(Signal::TERM);
    assert_eq!(pty.wait_exit().code(), Some(143));
}

/// The terminal cannot be taken (no controlling terminal) and stderr is one nobody reads: the
/// complaint about it must not hold the exit.
#[test]
fn a_start_that_fails_ends_auspex_while_stderr_is_not_read() {
    let Some(t) = tools(&["setsid", "sh", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let built = auspex(dir.path());
    // Held back until the terminal is full. The second `setsid` leaves the controlling terminal
    // behind, and waits, so that the status is auspex's.
    let mut cmd = Command::new(t.get("sh"));
    cmd.arg("-c")
        .arg(format!(
            "while [ ! -e '{go}' ]; do '{sleep}' 0.02; done; \
             exec '{setsid}' --wait \"$0\" --demo </dev/null >/dev/null",
            go = dir.path().join("go").display(),
            sleep = t.get("sleep").display(),
            setsid = t.get("setsid").display(),
        ))
        .arg(built.get_program());
    for (k, v) in built.get_envs() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let mut pty = spawn(&cmd, t.get("setsid"));
    pty.stop_reading();
    std::fs::write(dir.path().join("go"), "").unwrap();
    assert_eq!(pty.wait_exit().code(), Some(2));
}

/// A `clan` that starts a child of its own and waits, both pids recorded.
const SLOW_CLAN: &str =
    "@sleep@ 600 &\necho $! >> '@dir@/pids'\necho $$ >> '@dir@/pids'\necho 'deploying'\nwait";

/// auspex, when this binary is started on the pty by the test below; nothing otherwise.
#[test]
fn auspex_as_a_child() {
    let Some(dir) = std::env::var_os(CHILD).map(PathBuf::from) else {
        return;
    };
    // As `main` does.
    std::panic::set_hook(Box::new(auspex_tui::panics::print));
    let does = std::env::var(CHILD_DOES).unwrap_or_default();
    let fleet = dir.join("fleet");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let run = || {
        runtime.block_on(async {
            let mut term = Termination::new().unwrap();
            tty::watch_signals().unwrap();
            let real = Real::for_actions(dir.join("nix").into_os_string(), Some(dir.join("clan")));
            let shell = Shell::new(
                Backend::Demo(Demo {
                    real_actions: Some(Box::new(real)),
                    ..Demo::default()
                }),
                Log::memory(),
                Duration::from_secs(600),
            );
            shell.set_action_log(OpenParams::new(
                dir.join("state").join("log.sqlite"),
                Identity {
                    who: "tester".to_owned(),
                    host: "testhost".to_owned(),
                    auspex_version: "0.0.0-test".to_owned(),
                },
                fleet.clone(),
            ));
            let flake = fleet.to_str().unwrap().to_owned();
            shell.set_freeze_store(FreezeStore::new(
                dir.join("state").join("freezes.json"),
                fleet_key(&flake),
            ));
            // A node to give back on the way out, where there is a fake `kubectl` to do it.
            if dir.join("kubectl").exists() {
                shell.set_last_resort_bound(common::PATIENT);
                shell.cordons().register(
                    "luna",
                    dir.join("kubectl").into_os_string(),
                    dir.join("kubeconfig"),
                    None,
                );
            }
            let go = dir.join("go");
            if does == "panic-in-a-task" {
                let go = go.clone();
                tokio::spawn(async move {
                    while !go.exists() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    panic!("boom in a task");
                });
            }
            // On the loop's own thread: polled beside the loop, between two of its frames.
            let on_the_loop = async {
                while !(does == "panic-on-the-loop" && go.exists()) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                fill(Path::new("/dev/tty"));
                panic!("boom on the loop thread");
            };
            let config = app::for_mode(
                auspex_core::Config {
                    flake: flake.clone(),
                    ..demo::config()
                },
                Mode::Tui,
            );
            let keymap =
                Keymap::with_overrides(&std::collections::BTreeMap::default(), &mut Vec::new())
                    .unwrap();
            tokio::select! {
                code = app::tui(&shell, config, &keymap, &Theme::Ansi, &flake, &mut term) => code,
                () = on_the_loop => unreachable!("it panics"),
            }
        })
    };
    // Caught, and left without the harness's report: it would block on the full terminal.
    let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or(101);
    std::process::exit(i32::from(code));
}

fn state_dir(dir: &Path) -> PathBuf {
    dir.join("state")
}

#[test]
fn a_signal_during_an_update_stops_it_closes_the_row_and_frees_the_lock() {
    let Some(t) = tools(&["setsid", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let dir = dir.path();
    std::fs::create_dir_all(dir.join("fleet")).unwrap();
    t.script(dir, "clan", SLOW_CLAN);
    t.script(dir, "nix", "exit 99");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "auspex_as_a_child", "--nocapture"])
        .env(CHILD, dir)
        .env("TERM", "xterm-256color");
    let mut pty = spawn(&cmd, t.get("setsid"));
    pty.wait_for_text("alfrost");
    pty.send(b"A");
    pty.wait_for_text("act mode");
    // A question is answered only once it has been on screen for a moment.
    std::thread::sleep(BLOCKED);
    pty.send(b"y");
    pty.wait_for_text("ACT");
    pty.wait_for_text("0 pending");
    pty.send(b"u");
    pty.wait_for_text("update alfrost");
    pty.wait_for_text("y/N");
    // The option diff answers after the dialog is up and asks the question anew, which drops a
    // `y` typed for the old one (AUS-22).
    pty.wait_until("the option diff", |raw| {
        !common::pty::screen(raw).contains("checking the access options")
    });
    std::thread::sleep(BLOCKED);
    pty.send(b"y");
    let pids = wait_for_pids(&dir.join("pids"), 2);
    let fleet = dir.join("fleet");
    let key = fleet_key(fleet.to_str().unwrap());
    assert!(
        fleetlock::acquire(&state_dir(dir), &key, "test").is_err(),
        "the update holds the fleet's lock"
    );

    freeze_terminal(&mut pty);
    pty.signal(Signal::TERM);
    let status = pty.wait_exit();
    let left = still_alive_after_wait(&pids);
    cleanup(&pids);
    assert_eq!(status.code(), Some(143), "{status}");
    assert!(left.is_empty(), "orphans: {left:?}");
    fleetlock::acquire(&state_dir(dir), &key, "test").expect("the lock was given back");

    let rows = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(rows(&state_dir(dir).join("log.sqlite"), &fleet));
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].result,
        Some(auspex_effects::deploylog::ActionResult::Cancelled),
        "{rows:?}"
    );
    assert!(rows[0].ended_at.is_some());
}

async fn rows(db: &Path, fleet: &Path) -> Vec<auspex_effects::deploylog::Action> {
    let log = auspex_effects::deploylog::ActionLog::open(OpenParams::new(
        db.to_path_buf(),
        Identity {
            who: "reader".to_owned(),
            host: "testhost".to_owned(),
            auspex_version: "0.0.0-test".to_owned(),
        },
        fleet.to_path_buf(),
    ))
    .await
    .unwrap();
    let rows = log.recent("alfrost", 10).await.unwrap();
    log.close().await;
    rows
}
