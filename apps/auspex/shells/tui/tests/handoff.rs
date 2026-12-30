//! `s`: the terminal lent to ssh and taken back, with the built binary on a pty and a fake
//! `ssh`.
//!
//! Each test is one rule from the brief, and fails when the rule is broken (the report lists
//! how each was checked):
//!
//! - the argv ssh gets is the domain's interactive one, and ssh has a tty, the operator's
//!   environment (askpass included) and the terminal's own signals;
//! - the terminal is the operator's while ssh runs (cooked, main screen, cursor shown, paste
//!   off) and auspex's again after, whatever ssh did (exit 0, exit 7, killed);
//! - keys, Ctrl-C and Ctrl-Z go to ssh, never to auspex;
//! - `SIGTERM` and `SIGHUP` end ssh and then auspex, with the terminal left as the operator's;
//! - refusals: observe mode, a machine with no usable target, the demo.
//!
//! Real processes: the binary, `setsid` (a controlling terminal for it, see `common/pty.rs`),
//! `sh` and `sleep`. Nothing is ever ssh'd to, and no `nix`, `clan` or fleet is real. Skipped
//! with a message when `setsid` is not on `PATH`; inside the Nix build, where a skip would be a
//! false green, that is a failure (`tools`).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::pty::{
    CURSOR_HIDE, CURSOR_SHOW, ENTER_ALT, FOCUS_OFF, FOCUS_ON, LEAVE_ALT, PASTE_OFF, PASTE_ON, Pty,
    count, spawn, state,
};
use common::{Tools, alive, auspex, cleanup, tempdir, tools, wait_for_pids};
use rustix::process::Signal;

/// Sessions in a row that the SIGINT race test makes (the order the runtime takes the two is its own).
const ROUNDS: usize = 12;

/// How long auspex and ssh get to end after their terminal hangs up: far longer than the
/// product's grace for ssh, and far shorter than the fake login would last by itself.
const GONE_AFTER_HANGUP: Duration = Duration::from_secs(150);

const INVENTORY: &str = r#"{"terra":{"deploy":{"targetHost":"root@192.0.2.10"}},"luna":{"deploy":{"targetHost":"root@192.0.2.11"}}}"#;

fn store(name: &str) -> String {
    format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}")
}

fn eval_ok(t: &Tools, dir: &Path) -> PathBuf {
    let line = |m: &str| {
        format!(
            r#"{{"attr":"{m}","attrPath":["{m}"],"system":"{}-linux","drvPath":"{}.drv","outputs":{{"out":"{}"}}}}"#,
            std::env::consts::ARCH,
            store(&format!("nixos-system-{m}")),
            store(&format!("nixos-system-{m}"))
        )
    };
    t.script(
        dir,
        "nix-eval-jobs",
        &format!("printf '%s\\n' '{}' '{}'", line("terra"), line("luna")),
    )
}

/// An ssh that answers a probe (`BatchMode`, a script on stdin) as a healthy machine, and runs
/// `session` when it is not a probe: the operator's login. Every login records its argv, its
/// pid, and whether it has a tty and which askpass variables it was given.
///
/// A `session` says it is ready with `: >`, a builtin, and never with `touch`: a terminal signal
/// sent once the file exists reaches a `touch` that has not exited yet, Ctrl-Z stops it, and the
/// shell waits for it for ever with its trap pending (AUS-51, a 300 s hang in CI).
fn ssh(t: &Tools, dir: &Path, session: &str) -> PathBuf {
    t.script(
        dir,
        "ssh",
        &format!(
            r#"case "$*" in
  *BatchMode=yes*)
    cat > /dev/null
    printf 'auspex_probe=1\nprobe=nixos\ncurrent_system={}\nsystem_state=running\nfailed_units=[]\nauspex_end=1\n'
    exit 0;;
esac
for a; do printf '%s\n' "$a"; done > '@dir@/ssh.argv'
echo $$ > '@dir@/ssh.pid'
if [ -t 0 ] && [ -t 1 ] && [ -t 2 ]; then echo tty > '@dir@/ssh.tty'; else echo notty > '@dir@/ssh.tty'; fi
printf '%s|%s\n' "${{SSH_ASKPASS-unset}}" "${{SSH_ASKPASS_REQUIRE-unset}}" > '@dir@/ssh.env'
{session}"#,
            store("nixos-system-terra"),
        ),
    )
}

struct Run {
    dir: tempfile::TempDir,
    pty: Pty,
}

impl Run {
    /// The binary on a pty with `ssh_session` as what a login runs, and the TUI up, luna selected.
    fn start(extra_config: &str, inventory: &str, ssh_session: &str) -> Option<Self> {
        Self::start_as(extra_config, inventory, ssh_session, false)
    }

    /// As [`Run::start`], and with `job_control`, under a shell with job control (`set -m`) as
    /// an interactive shell would run it: auspex gets its own process group, and its parent is in
    /// the same session, so the group is not *orphaned*. That matters for exactly one signal:
    /// the kernel discards the stop of `SIGTSTP` for a process in an orphaned group, which is
    /// what every other test here has, so a test of Ctrl-Z without this could not fail.
    fn start_as(
        extra_config: &str,
        inventory: &str,
        ssh_session: &str,
        job_control: bool,
    ) -> Option<Self> {
        Self::start_in(tempdir(), extra_config, inventory, ssh_session, job_control)
    }

    /// As [`Run::start_as`], in `dir`, which the test may have put state in first (`auspex`'s
    /// `XDG_STATE_HOME` is `dir/state`).
    fn start_in(
        dir: tempfile::TempDir,
        extra_config: &str,
        inventory: &str,
        ssh_session: &str,
        job_control: bool,
    ) -> Option<Self> {
        let t = tools(&["setsid", "sleep", "stty"])?;
        let nix = t.script(dir.path(), "nix", &format!("printf '%s\\n' '{inventory}'"));
        let eval = eval_ok(&t, dir.path());
        let ssh = ssh(&t, dir.path(), ssh_session);
        let config = dir.path().join("auspex.toml");
        // The product's own deadlines (a 10 s probe, a 5 s ssh connect, a 120 s refresh) are right for
        // an operator, and a machine that does not run the fake `ssh` for ten seconds turns the row
        // "unreachable" and the test's `s` into a refusal, which no wait here can undo (AUS-47).
        // None of the tests here is about a deadline, so every one is long.
        let patient = "[timeouts]\nssh_connect = 60\nssh_approval = 600\nprobe = 600\neval = 600\nsettle = 900\ndiff = 600\n\n";
        std::fs::write(&config, format!("{patient}{extra_config}")).unwrap();
        let fleet = dir.path().join("fleet");
        std::fs::create_dir_all(&fleet).unwrap();
        let mut cmd = auspex(dir.path());
        cmd.arg("--config")
            .arg(&config)
            .arg("--flake")
            .arg(&fleet)
            .env("AUSPEX_NIX", &nix)
            .env("AUSPEX_NIX_EVAL_JOBS", &eval)
            .env("AUSPEX_SSH", &ssh)
            // The operator's own askpass: ssh must be given it, where a probe has it removed.
            .env("SSH_ASKPASS", "/operators/askpass")
            .env("TERM", "xterm-256color");
        if job_control {
            let mut wrapped = Command::new(t.get("sh"));
            wrapped
                .arg("-c")
                .arg("set -m\n\"$0\" \"$@\"")
                .arg(cmd.get_program())
                .args(cmd.get_args());
            for (k, v) in cmd.get_envs() {
                match v {
                    Some(v) => wrapped.env(k, v),
                    None => wrapped.env_remove(k),
                };
            }
            cmd = wrapped;
        }
        let pty = spawn(&cmd, t.get("setsid"));
        pty.wait_for_text("terra");
        pty.wait_for_text("luna");
        Some(Self { dir, pty })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.file(name)).unwrap_or_default()
    }

    /// Waits for the fake login to say it is running.
    fn wait_for_login(&self) {
        wait_for_pids(&self.file("ssh.pid"), 1);
        common::pty::Pty::wait_until(&self.pty, "ssh to write ssh.ready", |_| {
            self.file("ssh.ready").exists()
        });
    }

    /// `A` and `y`: act mode on, answered once the question has been on screen long enough to
    /// be answered (the dwell is 300 ms).
    fn act(&mut self) {
        self.pty.send(b"A");
        self.pty.wait_for_text("act mode");
        std::thread::sleep(Duration::from_millis(500));
        self.pty.send(b"y");
        self.pty.wait_for_text("ACT");
    }

    /// The terminal is the TUI's: raw, alternate screen, paste on, cursor hidden by a frame.
    fn assert_tui_has_the_terminal(&self, when: &str) {
        let raw = self.pty.raw();
        assert!(self.pty.raw_mode(), "{when}: the terminal is raw");
        assert_eq!(
            state(&raw, ENTER_ALT, LEAVE_ALT),
            Some(true),
            "{when}: alt screen"
        );
        assert_eq!(
            state(&raw, PASTE_ON, PASTE_OFF),
            Some(true),
            "{when}: paste on"
        );
        assert_eq!(
            state(&raw, FOCUS_ON, FOCUS_OFF),
            Some(true),
            "{when}: focus reporting on"
        );
        assert_eq!(
            state(&raw, CURSOR_HIDE, CURSOR_SHOW),
            Some(true),
            "{when}: cursor hidden"
        );
    }

    /// The terminal is the operator's: cooked, main screen, paste off, cursor shown.
    fn assert_operator_has_the_terminal(&self, when: &str) {
        let raw = self.pty.raw();
        assert!(self.pty.cooked(), "{when}: the terminal is cooked");
        assert_eq!(
            state(&raw, ENTER_ALT, LEAVE_ALT),
            Some(false),
            "{when}: main screen"
        );
        assert_eq!(
            state(&raw, PASTE_ON, PASTE_OFF),
            Some(false),
            "{when}: paste off"
        );
        assert_eq!(
            state(&raw, FOCUS_ON, FOCUS_OFF),
            Some(false),
            "{when}: focus reporting off"
        );
        assert_eq!(
            state(&raw, CURSOR_HIDE, CURSOR_SHOW),
            Some(false),
            "{when}: cursor shown"
        );
    }
}

/// A login that says it is ready, reads one line, records it and exits with `code`.
fn exits_with(code: i32) -> String {
    format!(
        ": > '@dir@/ssh.ready'\nread line\nprintf '%s\\n' \"$line\" > '@dir@/ssh.line'\nexit {code}"
    )
}

// ---------------------------------------------------------------------------------------
// What ssh is given
// ---------------------------------------------------------------------------------------

#[test]
fn ssh_gets_the_interactive_argv_a_tty_and_the_operators_environment() {
    let Some(mut run) = Run::start("", INVENTORY, &exits_with(0)) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    let control = run.file("run/auspex");
    assert_eq!(
        run.read("ssh.argv"),
        format!(
            "-o\nControlMaster=no\n-o\nControlPath={}/%C\n--\nroot@192.0.2.11\n",
            control.display()
        ),
        "the domain's interactive argv for luna: no -T, no BatchMode, the probes' socket"
    );
    assert_eq!(
        run.read("ssh.tty"),
        "tty\n",
        "stdin, stdout and stderr are the terminal"
    );
    assert_eq!(
        run.read("ssh.env"),
        "/operators/askpass|unset\n",
        "the operator's askpass, not removed and not forbidden"
    );
    run.pty.send(b"exit\n");
    run.pty.wait_for_text("ssh to luna exited (code 0)");
}

// ---------------------------------------------------------------------------------------
// The terminal, there and back
// ---------------------------------------------------------------------------------------

/// One login, ended as `ends`, and the terminal after it.
fn terminal_is_restored_after(session: &str, says: &str) {
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.assert_tui_has_the_terminal("before ssh");
    run.pty.send(b"s");
    run.wait_for_login();
    run.assert_operator_has_the_terminal("while ssh runs");
    let enters = count(&run.pty.raw(), ENTER_ALT);
    run.pty.send(b"go\n");
    run.pty.wait_for_text(says);
    run.pty.wait_until("the alternate screen again", |raw| {
        count(raw, ENTER_ALT) > enters
    });
    // The screen is cleared explicitly: not every terminal clears the alternate screen on entry,
    // and a diff against the new, empty buffers does not write blank cells over what was there.
    let raw = run.pty.raw();
    let from = common::pty::last(&raw, ENTER_ALT).expect("the alternate screen was entered");
    assert!(
        count(&raw[from..], b"\x1b[2J") > 0,
        "the screen is cleared when the TUI comes back"
    );
    run.assert_tui_has_the_terminal("after ssh");
    // And it still works: a key moves the selection, and q leaves, restoring the terminal.
    run.pty.send(b"q");
    assert_eq!(run.pty.wait_exit().code(), Some(0));
    run.assert_operator_has_the_terminal("after auspex quits");
}

#[test]
fn the_terminal_is_restored_after_a_normal_exit() {
    terminal_is_restored_after(&exits_with(0), "ssh to luna exited (code 0)");
}

#[test]
fn the_terminal_is_restored_after_a_non_zero_exit() {
    terminal_is_restored_after(&exits_with(7), "ssh to luna exited (code 7)");
}

#[test]
fn the_terminal_is_restored_after_ssh_is_killed() {
    terminal_is_restored_after(
        ": > '@dir@/ssh.ready'\nread line\nkill -9 $$",
        "ssh to luna exited (killed by signal 9)",
    );
}

// ---------------------------------------------------------------------------------------
// Keys and signals go to ssh
// ---------------------------------------------------------------------------------------

#[test]
fn keys_typed_during_ssh_reach_ssh_and_not_auspex() {
    let Some(mut run) = Run::start("", INVENTORY, &exits_with(0)) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    // `q` is auspex's quit key and `A` its act key: if auspex read these, it would be gone or
    // out of act mode. Typed as a line, because ssh is on a cooked terminal.
    run.pty.send(b"qAq\n");
    run.pty.wait_for_text("ssh to luna exited (code 0)");
    assert_eq!(run.read("ssh.line"), "qAq\n", "ssh read what was typed");
    assert!(
        run.pty.running(),
        "auspex was not quit by the q it was not meant to read"
    );
    assert!(
        run.pty.text().contains("ACT"),
        "and is still in act mode: it did not read the A"
    );
}

#[test]
fn ctrl_c_during_ssh_interrupts_ssh_and_not_auspex() {
    let session = "trap 'echo int > \"@dir@/ssh.int\"; exit 130' INT\n: > '@dir@/ssh.ready'\n@sleep@ 30 &\nwait $!";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    // The terminal turns the byte into SIGINT for its foreground group, ssh's and auspex's.
    run.pty.send(b"\x03");
    run.pty.wait_for_text("ssh to luna exited (code 130)");
    assert_eq!(run.read("ssh.int"), "int\n", "ssh got the SIGINT");
    assert!(
        run.pty.running(),
        "auspex did not quit on the SIGINT meant for ssh"
    );
    run.assert_tui_has_the_terminal("after the interrupted ssh");
}

#[test]
fn ctrl_z_during_ssh_reaches_ssh_and_does_not_stop_auspex() {
    // Under a shell with job control, where a SIGTSTP for auspex would stop it (see `start_as`).
    let session = "trap 'echo tstp > \"@dir@/ssh.tstp\"; exit 20' TSTP\n: > '@dir@/ssh.ready'\n@sleep@ 30 &\nwait $!";
    let Some(mut run) = Run::start_as("", INVENTORY, session, true) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    run.pty.send(b"\x1a");
    run.pty.wait_for_text("ssh to luna exited (code 20)");
    assert_eq!(run.read("ssh.tstp"), "tstp\n", "ssh got the SIGTSTP");
    assert!(run.pty.running(), "auspex was not stopped or ended by it");
    run.assert_tui_has_the_terminal("after ssh");
}

#[test]
fn a_stopped_ssh_is_continued_and_not_left_holding_the_terminal() {
    // ssh at a password prompt can stop itself on Ctrl-Z; auspex cannot bring it back, so it
    // continues it at once. Here ssh stops itself, and says so when it is running again.
    let session =
        ": > '@dir@/ssh.ready'\nkill -STOP $$\necho continued > '@dir@/ssh.continued'\nexit 5";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.pty.wait_for_text("ssh to luna exited (code 5)");
    assert_eq!(run.read("ssh.continued"), "continued\n");
    run.assert_tui_has_the_terminal("after the stop");
}

// ---------------------------------------------------------------------------------------
// auspex terminated while ssh runs
// ---------------------------------------------------------------------------------------

fn terminating_while_ssh_runs(signal: Signal, name: &str) {
    let session = "trap 'echo term > \"@dir@/ssh.term\"; exit 143' TERM\ntrap '' HUP\n: > '@dir@/ssh.ready'\n@sleep@ 30 &\nwait $!\nwait $!";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    let ssh_pid: i32 = run.read("ssh.pid").trim().parse().unwrap();
    let enters = count(&run.pty.raw(), ENTER_ALT);
    let leaves = count(&run.pty.raw(), LEAVE_ALT);
    run.pty.signal(signal);
    let status = run.pty.wait_exit();
    assert_eq!(
        status.code(),
        Some(128 + signal.as_raw()),
        "{name}: auspex exits with the signal's status"
    );
    assert!(!alive(ssh_pid), "{name}: ssh is gone");
    assert_eq!(
        run.read("ssh.term"),
        "term\n",
        "{name}: ssh was asked to end with SIGTERM"
    );
    // The terminal is the operator's, and auspex did not take it back for the exit.
    run.assert_operator_has_the_terminal(&format!("{name}: after auspex exits"));
    assert_eq!(
        count(&run.pty.raw(), ENTER_ALT),
        enters,
        "{name}: the alternate screen was not entered again on the way out"
    );
    assert_eq!(
        count(&run.pty.raw(), LEAVE_ALT),
        leaves,
        "{name}: the terminal was not 'restored' a second time on the way out"
    );
}

#[test]
fn sigterm_during_ssh_ends_ssh_restores_the_terminal_and_exits() {
    terminating_while_ssh_runs(Signal::TERM, "SIGTERM");
}

#[test]
fn sighup_during_ssh_ends_ssh_restores_the_terminal_and_exits() {
    terminating_while_ssh_runs(Signal::HUP, "SIGHUP");
}

#[test]
fn an_ssh_that_ignores_sigterm_is_killed() {
    let session = "trap '' TERM\n: > '@dir@/ssh.ready'\ni=0; while [ $i -lt 600 ]; do @sleep@ 1; i=$((i+1)); done";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    let ssh_pid: i32 = run.read("ssh.pid").trim().parse().unwrap();
    run.pty.signal(Signal::TERM);
    assert_eq!(run.pty.wait_exit().code(), Some(143));
    assert!(!alive(ssh_pid), "ssh did not outlive auspex");
}

// ---------------------------------------------------------------------------------------
// Refusals
// ---------------------------------------------------------------------------------------

#[test]
fn s_in_observe_mode_says_so_and_runs_nothing() {
    let Some(mut run) = Run::start("", INVENTORY, &exits_with(0)) else {
        return;
    };
    run.pty.send(b"s");
    run.pty.wait_for_text("act mode is off (A)");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!run.file("ssh.pid").exists(), "ssh was not started");
    run.assert_tui_has_the_terminal("after the refusal");
}

#[test]
fn s_for_a_machine_with_no_usable_target_says_so_and_runs_nothing() {
    // The inventory's target is not one auspex will give ssh.
    let inventory = r#"{"luna":{"deploy":{"targetHost":"-oProxyCommand=sh"}},"terra":{"deploy":{"targetHost":"root@192.0.2.10"}}}"#;
    let Some(mut run) = Run::start("", inventory, &exits_with(0)) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.pty.wait_for_text("luna has no usable ssh target");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!run.file("ssh.pid").exists(), "ssh was not started");
    run.assert_tui_has_the_terminal("after the refusal");
}

#[test]
fn the_demo_has_nothing_to_ssh_to_and_runs_nothing() {
    let Some(t) = tools(&["setsid"]) else { return };
    let dir = tempdir();
    // An `ssh` first on PATH: if the demo ran ssh by name, this is what it would find.
    let marker = dir.path().join("ssh.ran");
    t.script(
        dir.path(),
        "ssh",
        &format!(": > '{}'\nexit 0", marker.display()),
    );
    let mut cmd = auspex(dir.path());
    cmd.arg("--demo")
        .env("AUSPEX_SSH", dir.path().join("ssh"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                dir.path().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("TERM", "xterm-256color");
    let mut pty = spawn(&cmd, t.get("setsid"));
    pty.wait_for_text("luna");
    pty.send(b"A");
    pty.wait_for_text("act mode");
    std::thread::sleep(Duration::from_millis(500));
    pty.send(b"y");
    pty.wait_for_text("ACT");
    pty.send(b"s");
    pty.wait_for_text("did not start: this is the demo");
    assert!(!marker.exists(), "no ssh was run");
    assert!(pty.running());
    // The terminal never left the TUI.
    let raw = pty.raw();
    assert_eq!(state(&raw, ENTER_ALT, LEAVE_ALT), Some(true));
    assert!(pty.raw_mode());
}

// ---------------------------------------------------------------------------------------
// The action log at startup (AUS-34)
// ---------------------------------------------------------------------------------------

/// The binary, started over a state directory whose action log holds a row an earlier auspex
/// left open (its writer is gone: same host and pid namespace, a start time no process has),
/// closes it as interrupted without an action being taken. It lives here because this is the
/// one harness that runs the TUI itself, which is where the startup call is made.
#[test]
fn the_tui_closes_rows_an_earlier_auspex_left_open_at_startup() {
    use auspex_effects::deploylog::{ActionKind, ActionLog, Identity, NewAction, OpenParams};
    let dir = tempdir();
    let db = dir.path().join("state").join("auspex").join("log.sqlite");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let log = ActionLog::open(OpenParams::new(
            db.clone(),
            Identity::current("0.0.0-earlier"),
            dir.path().join("fleet"),
        ))
        .await
        .unwrap();
        log.start(NewAction {
            kind: ActionKind::Deploy,
            machine: "luna".to_owned(),
            fleet_commit: None,
            fleet_dirty: None,
        })
        .await
        .unwrap();
        log.close().await;
    });
    let row = |db: &Path| -> (Option<String>, Option<String>) {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row("SELECT result, detail FROM actions", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
    };
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE actions SET pid_start = 'gone/1'", [])
        .unwrap();
    assert_eq!(row(&db), (None, None));

    let Some(mut run) = Run::start_in(dir, "", INVENTORY, &exits_with(0), false) else {
        return;
    };
    Pty::wait_until(&run.pty, "the left row to be closed", |_| {
        row(&db).0.is_some()
    });
    assert_eq!(
        row(&db),
        (
            Some("interrupted".to_owned()),
            Some(auspex_effects::deploylog::INTERRUPTED_DETAIL.to_owned())
        )
    );
    run.pty.send(b"q");
    assert_eq!(run.pty.wait_exit().code(), Some(0));
}

// ---------------------------------------------------------------------------------------
// A test that dies
// ---------------------------------------------------------------------------------------

/// Set for the copy of this test binary that the test below kills: the directory it works in.
const DOOMED_IN: &str = "AUSPEX_TEST_DOOMED_IN";

/// The copy's part: a login that stays, `pids` written once it runs, and then nothing until it
/// is killed.
fn be_killed_during_a_login(parent: &Path) {
    // Ends by itself long after the test below has given up, so that it cannot end in time on
    // its own and pass.
    let session = "echo $PPID > '@dir@/ssh.parent'\n: > '@dir@/ssh.ready'\ni=0; while [ $i -lt 600 ]; do @sleep@ 1; i=$((i+1)); done";
    // Inside the parent's directory, which removes it: a killed process runs no destructor.
    let dir = tempfile::Builder::new()
        .prefix("ax")
        .tempdir_in(parent)
        .unwrap();
    let Some(mut run) = Run::start_in(dir, "", INVENTORY, session, false) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    let pids = format!("{}{}", run.read("ssh.parent"), run.read("ssh.pid"));
    std::fs::write(parent.join("pids.new"), pids).unwrap();
    std::fs::rename(parent.join("pids.new"), parent.join("pids")).unwrap();
    std::thread::sleep(common::PATIENT);
}

#[test]
fn a_killed_test_leaves_no_auspex_and_no_ssh_behind() {
    // `kill -9`, a `timeout` or nextest's own limit end a test with no destructor run, so what
    // ends auspex and ssh then is the hangup of the terminal, which needs the test to have held
    // the only master (see `common/pty.rs`).
    if let Some(parent) = std::env::var_os(DOOMED_IN) {
        be_killed_during_a_login(Path::new(&parent));
        return;
    }
    if tools(&["setsid", "sleep", "stty"]).is_none() {
        return;
    }
    let dir = tempdir();
    let mut doomed = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_killed_test_leaves_no_auspex_and_no_ssh_behind",
            "--nocapture",
        ])
        .env(DOOMED_IN, dir.path())
        .spawn()
        .unwrap();
    let pids = wait_for_pids(&dir.path().join("pids"), 2);
    assert!(
        pids.iter().all(|&p| alive(p)),
        "auspex and ssh run: {pids:?}"
    );
    doomed.kill().unwrap();
    doomed.wait().unwrap();
    let start = std::time::Instant::now();
    while pids.iter().any(|&p| alive(p)) && start.elapsed() < GONE_AFTER_HANGUP {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left: Vec<i32> = pids.iter().copied().filter(|&p| alive(p)).collect();
    cleanup(&pids);
    assert!(
        left.is_empty(),
        "left behind (auspex, ssh: {pids:?}): {left:?}"
    );
}

// ---------------------------------------------------------------------------------------
// A race that is real
// ---------------------------------------------------------------------------------------

#[test]
fn a_sigint_that_reaches_auspex_as_ssh_ends_does_not_quit_it() {
    // Ctrl-C reaches auspex and ssh together. When ssh is gone first, auspex's copy used to be
    // read by the loop afterwards and quit it (one `s` in twenty, under load). What the product
    // promises is about order and not about time: a SIGINT that is *already there* when auspex
    // finds ssh gone is ssh's, and is dropped. So that is what each round makes, and not a signal
    // sent "30 ms after ssh exits" by a child of ssh: under the AUS-45 load (twelve busy loops on
    // the core) that child ran seconds late, measured at 7.6 s with timestamps, which is a Ctrl-C
    // on the TUI long after ssh was over, and quitting on that is right (AUS-48). Here auspex is
    // stopped (`SIGSTOP`), ssh is let go and is a zombie that nobody has reaped, the SIGINT is
    // queued, and auspex is continued: it wakes to an ssh that has ended and a SIGINT that has
    // arrived, in whichever order its runtime takes them, however busy the machine. Which of the
    // two it handles first is the runtime's to say, and both must end with auspex running.
    let session = "code=$(( $(cat '@dir@/rounds' 2>/dev/null || echo 0) + 1 ))\necho $$ > \"@dir@/ssh.pid-$code\"\n: > \"@dir@/ssh.ready-$code\"\nread line\nexit $code";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    let auspex = run.pty.pid;
    for round in 1..=ROUNDS {
        std::fs::write(run.file("rounds"), (round - 1).to_string()).unwrap();
        run.pty.send(b"s");
        let ready = run.file(&format!("ssh.ready-{round}"));
        common::pty::Pty::wait_until(&run.pty, "ssh to be running", |_| ready.exists());
        let ssh: i32 = run
            .read(&format!("ssh.pid-{round}"))
            .trim()
            .parse()
            .unwrap();
        run.pty.signal(Signal::STOP);
        common::pty::Pty::wait_until(&run.pty, "auspex to be stopped", |_| {
            common::pty::stopped(auspex)
        });
        // ssh reads its line and exits; nobody reaps it, so it stays where the waiter will find it.
        run.pty.send(b"go\n");
        common::pty::Pty::wait_until(&run.pty, "ssh to have exited", |_| common::pty::zombie(ssh));
        run.pty.signal(Signal::INT);
        run.pty.signal(Signal::CONT);
        let notice = format!("ssh to luna exited (code {round})");
        common::pty::Pty::wait_until(&run.pty, &format!("{notice:?}, or auspex to quit"), |raw| {
            common::pty::screen(raw).contains(&notice) || common::pty::zombie(auspex)
        });
        assert!(
            run.pty.running(),
            "round {round}: auspex quit on the SIGINT:\n{}",
            run.pty.text()
        );
        // Let a late signal be read, and then the next `s` is a fresh session.
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            run.pty.running(),
            "round {round}: auspex quit on the SIGINT, late"
        );
        run.assert_tui_has_the_terminal(&format!("after round {round}"));
    }
    // A quit by SIGINT that the checks above were too early to see ends the process with 130.
    run.pty.send(b"q");
    assert_eq!(
        run.pty.wait_exit().code(),
        Some(0),
        "auspex quit on a SIGINT in one of the rounds"
    );
}

/// The fake login of the test below: it exits with the attempt's number and leaves behind a
/// child that sends auspex a `SIGINT` the pause in `pause` after auspex has **reaped** it.
///
/// `kill -0` on ssh's pid succeeds while ssh is a zombie (a `SIGINT` sent then is already there
/// when auspex looks, which is the other test's order) and fails once it is reaped, on Linux and
/// macOS alike. A reused pid would only make the signal late.
///
/// The look is a busy loop, so it has an end of its own: five million looks, far more than a
/// reap takes, after which a test that failed with ssh never reaped is not left with a child
/// spinning for ever.
///
/// The child ignores `SIGHUP`: a late signal quits auspex, the session leader, and the hangup
/// would kill the child before it had written what the test waits for.
///
/// Before each look it rewrites one of two files, in turn, so the one named in `seen-N` is older
/// than the reap; `sent-N` is written after the signal. The time between them is an upper bound
/// on how long after the reap the signal went out.
const INTERRUPTS_AUSPEX_ONCE_REAPED: &str = r#"code=$(cat '@dir@/attempt')
pause=$(cat '@dir@/pause')
parent=$PPID
echo > "@dir@/alive0-$code"
(
  trap '' HUP
  seen=0 next=1 looks=0
  while echo > "@dir@/alive$next-$code"; kill -0 $$ 2>/dev/null; do
    seen=$next next=$((3 - next)) looks=$((looks + 1))
    [ $looks -lt 5000000 ] || exit
  done
  @sleep@ $pause
  kill -INT $parent
  echo > "@dir@/sent-$code"
  echo $seen > "@dir@/seen-$code"
) &
exit $code"#;

/// The pauses between the reap and the signal, taken in turn while attempts are in time. After a
/// late one the next is the last, the shortest: a busy machine cannot keep the longer ones inside
/// [`IN_TIME`]. So on a machine that keeps up, signals up to about 50 ms after the reap are
/// checked; on a busy one perhaps only about 10 ms. None is zero, because a signal sent at once
/// beats auspex's drain even with no settle.
const AFTER_REAP: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(30),
    Duration::from_millis(10),
];

/// The latest after the reap that a signal may have gone out for its attempt to count: under
/// `SIGNAL_SETTLE` (100 ms) by more than the coarseness of file times.
const IN_TIME: Duration = Duration::from_millis(80);

/// How long after the reap, at most, the signal of `attempt` was sent.
fn lateness(run: &Run, attempt: u32) -> Duration {
    let seen = run.file(&format!("seen-{attempt}"));
    common::pty::Pty::wait_until(&run.pty, "the attempt's SIGINT to be sent", |_| {
        std::fs::read_to_string(&seen).is_ok_and(|s| s.ends_with('\n'))
    });
    let written = |name: String| {
        std::fs::metadata(run.file(&name))
            .and_then(|m| m.modified())
            .unwrap()
    };
    let alive = run.read(&format!("seen-{attempt}"));
    written(format!("sent-{attempt}"))
        .duration_since(written(format!("alive{}-{attempt}", alive.trim())))
        // A clock that stepped back says nothing: count it as late.
        .unwrap_or(Duration::MAX)
}

/// Waits until `notice` is on the screen or auspex is gone.
fn wait_for_notice_or_exit(run: &mut Run, notice: &str) {
    let start = std::time::Instant::now();
    while !run.pty.text().contains(notice) && run.pty.running() {
        assert!(
            start.elapsed() < common::pty::WAIT,
            "no {notice:?}:\n{}",
            run.pty.text()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_sigint_just_after_auspex_has_seen_ssh_end_is_forgotten_within_the_settle() {
    // The other order, which the test above cannot make: ssh is gone and auspex has seen it go
    // before its copy of the SIGINT has been delivered, so the signal is not yet there to be
    // drained. That is what `SIGNAL_SETTLE` is for (the product waits that long after ssh ends,
    // and then forgets the SIGINTs it has); without it the signal reaches the loop and quits
    // auspex. So ssh's background child sends auspex the SIGINT once ssh has been reaped (see
    // `INTERRUPTS_AUSPEX_ONCE_REAPED`).
    //
    // No sender can promise to run within the settle on a busy machine (AUS-48: 7.6 s late, a
    // Ctrl-C long after ssh was over, on which quitting is right). So each attempt is judged by
    // the sender's own file times: a late one proves nothing, whether auspex quit or not, and
    // is made again. The test passes only after `CHECKED` attempts that were in time, and fails
    // if the machine cannot give it that many (AUS-51).
    const CHECKED: u32 = 8;
    const ATTEMPTS: u32 = 100;
    let start = || {
        let mut run = Run::start("", INVENTORY, INTERRUPTS_AUSPEX_ONCE_REAPED)?;
        run.act();
        Some(run)
    };
    let Some(mut run) = start() else {
        return;
    };
    let mut checked = 0;
    let mut pauses_checked = [false; AFTER_REAP.len()];
    let mut previous_late = false;
    // As `previous_late`, but not cleared by a restart: it chooses the next pause.
    let mut fall_back = false;
    for attempt in 1..=ATTEMPTS {
        let pause = if fall_back {
            AFTER_REAP.len() - 1
        } else {
            checked as usize % AFTER_REAP.len()
        };
        std::fs::write(run.file("attempt"), attempt.to_string()).unwrap();
        let seconds = AFTER_REAP[pause].as_secs_f64().to_string();
        std::fs::write(run.file("pause"), seconds).unwrap();
        run.pty.send(b"s");
        wait_for_notice_or_exit(&mut run, &format!("ssh to luna exited (code {attempt})"));
        // The last attempt's late signal can quit auspex only now, before this `s` is read.
        if previous_late && !run.pty.running() && !run.file(&format!("alive0-{attempt}")).exists() {
            assert_eq!(run.pty.wait_exit().code(), Some(130), "attempt {attempt}");
            let Some(again) = start() else { return };
            run = again;
            previous_late = false;
            continue;
        }
        let late = lateness(&run, attempt);
        // Let a signal that the settle missed be read, and then the next `s` is a fresh session.
        std::thread::sleep(Duration::from_millis(250));
        let running = run.pty.running();
        previous_late = late > IN_TIME;
        fall_back = previous_late;
        if previous_late {
            eprintln!("attempt {attempt}: the SIGINT may have been {late:?} late, not counted");
            if !running {
                // Quit by the signal, and by nothing else.
                assert_eq!(run.pty.wait_exit().code(), Some(130), "attempt {attempt}");
                let Some(again) = start() else { return };
                run = again;
                previous_late = false;
            }
            continue;
        }
        assert!(
            running,
            "attempt {attempt}: auspex quit on a SIGINT sent within {late:?} of the reap:\n{}",
            run.pty.text()
        );
        run.assert_tui_has_the_terminal(&format!("after attempt {attempt}"));
        checked += 1;
        pauses_checked[pause] = true;
        if checked == CHECKED {
            break;
        }
    }
    assert_eq!(
        checked, CHECKED,
        "not checked: too few of {ATTEMPTS} attempts got the SIGINT out within {IN_TIME:?} of the reap"
    );
    for (pause, _) in AFTER_REAP.iter().zip(pauses_checked).filter(|(_, c)| !c) {
        eprintln!("not covered: no attempt in time with the {pause:?} pause");
    }
    // A quit by SIGINT that the checks above were too early to see ends the process with 130.
    run.pty.send(b"q");
    assert_eq!(
        run.pty.wait_exit().code(),
        Some(0),
        "auspex quit on a SIGINT in one of the attempts"
    );
}

// ---------------------------------------------------------------------------------------
// What ssh leaves behind
// ---------------------------------------------------------------------------------------

/// After `q` the operator's shell has the terminal as it had it before auspex, whatever ssh did
/// to it on the way.
fn assert_terminal_is_the_operators_after_quit(run: &mut Run, when: &str) {
    run.pty.send(b"q");
    assert_eq!(run.pty.wait_exit().code(), Some(0), "{when}");
    run.assert_operator_has_the_terminal(when);
}

#[test]
fn a_killed_ssh_that_left_the_terminal_raw_does_not_leave_it_raw_after_auspex() {
    // A real ssh puts the tty in raw mode and restores it only on a clean exit. Killed, it
    // cannot; auspex must put back what was there before ssh, or crossterm takes ssh's raw mode
    // for the original and the operator's shell gets it back (no echo, no Ctrl-C) when auspex quits.
    let session = "stty raw -echo\n: > '@dir@/ssh.ready'\nread line\nkill -9 $$";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    run.pty.send(b"go\n");
    run.pty
        .wait_for_text("ssh to luna exited (killed by signal 9)");
    run.assert_tui_has_the_terminal("after the killed ssh");
    assert_terminal_is_the_operators_after_quit(&mut run, "after quit");
}

#[test]
fn an_ssh_that_exits_nonzero_without_restoring_the_terminal_does_not_leave_it_raw() {
    let session = "stty raw -echo\n: > '@dir@/ssh.ready'\nread line\nexit 7";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    run.pty.send(b"go\n");
    run.pty.wait_for_text("ssh to luna exited (code 7)");
    assert_terminal_is_the_operators_after_quit(&mut run, "after quit");
}

#[test]
fn sigterm_with_an_ssh_that_must_be_killed_and_left_the_terminal_raw_leaves_it_cooked() {
    // The path where auspex exits without taking the terminal back (`stopped_by`), with an ssh
    // that ignores SIGTERM, is killed after `KILL_AFTER`, and was in raw mode.
    let session = "trap '' TERM\nstty raw -echo\n: > '@dir@/ssh.ready'\ni=0; while [ $i -lt 600 ]; do @sleep@ 1; i=$((i+1)); done";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    let ssh_pid: i32 = run.read("ssh.pid").trim().parse().unwrap();
    run.pty.signal(Signal::TERM);
    assert_eq!(run.pty.wait_exit().code(), Some(143));
    assert!(!alive(ssh_pid));
    run.assert_operator_has_the_terminal("after auspex exits");
}

// ---------------------------------------------------------------------------------------
// Keys and signals, the ones not covered above
// ---------------------------------------------------------------------------------------

#[test]
fn ctrl_backslash_during_ssh_reaches_ssh_and_does_not_quit_auspex() {
    // SIGQUIT is taken by auspex's `Termination` like SIGINT, and is dropped while ssh runs.
    let session = "trap 'echo quit > \"@dir@/ssh.quit\"; exit 131' QUIT\n: > '@dir@/ssh.ready'\n@sleep@ 30 &\nwait $!";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    run.pty.send(b"\x1c");
    run.pty.wait_for_text("ssh to luna exited (code 131)");
    assert_eq!(run.read("ssh.quit"), "quit\n", "ssh got the SIGQUIT");
    assert!(
        run.pty.running(),
        "auspex did not quit on the SIGQUIT meant for ssh"
    );
    run.assert_tui_has_the_terminal("after ssh");
}

#[test]
fn keys_typed_to_an_ssh_that_never_read_them_are_not_read_by_auspex_afterwards() {
    // ssh ignores its input and exits; what was typed meanwhile is for a dead ssh. Read by
    // auspex it would be a command, and the key here is `q`, which has an effect nothing can
    // overwrite: it quits auspex. (This test used to type `b`, whose only effect was to clear the
    // status note, and the note is replaced by "ssh to luna exited" a moment later whether or not
    // `b` was read, so it passed with the `tcflush` in `enter_terminal` removed: review of PR
    // #30, R1. The long-burst test below caught that mutation alone.) The line is typed whole,
    // so it is waiting in the terminal's input queue and becomes readable when auspex puts the
    // terminal in raw mode again, which is what `tcflush` is for.
    // ssh exits only when told, once the line is known to be in the queue: after a fixed time
    // instead, a busy machine typed it to auspex, which was back and rightly quit (AUS-51).
    let session = ": > '@dir@/ssh.ready'\ni=0; while [ ! -e '@dir@/ssh.go' ] && [ $i -lt 12000 ]; do @sleep@ 0.05; i=$((i+1)); done\nexit 4";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    let from = run.pty.raw().len();
    run.pty.send(b"q\n");
    // The line discipline's echo: it has the line.
    run.pty.wait_until("the q to be echoed", |raw| {
        count(&raw[from..], b"q\r\n") > 0
    });
    std::fs::write(run.file("ssh.go"), "").unwrap();
    // Not `wait_for_text`: an auspex that read the `q` shows no notice, and is to fail at once.
    wait_for_notice_or_exit(&mut run, "ssh to luna exited (code 4)");
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        run.pty.running(),
        "a q typed to the dead ssh was read by auspex, which quit:\n{}",
        run.pty.text()
    );
    assert!(
        run.pty.text().contains("ssh to luna exited (code 4)"),
        "the screen after ssh:\n{}",
        run.pty.text()
    );
    run.assert_tui_has_the_terminal("after ssh");
}

#[test]
fn keys_typed_in_the_same_burst_as_s_are_not_replayed_when_auspex_is_back() {
    // `s` and what follows arrive together. Either the keys are handled before ssh starts or
    // they are dropped; none may be replayed after it, where the status note would be cleared.
    // Eight sessions, because which of the two happens is a race.
    let session = "@sleep@ 0.3\nexit $(( $(cat '@dir@/rounds' 2>/dev/null || echo 0) + 1 ))";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    for round in 1..=8 {
        std::fs::write(run.file("rounds"), (round - 1).to_string()).unwrap();
        run.pty.send(b"sbbbb");
        run.pty
            .wait_for_text(&format!("ssh to luna exited (code {round})"));
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            run.pty
                .text()
                .contains(&format!("ssh to luna exited (code {round})")),
            "round {round}: a key from the burst was replayed after ssh:\n{}",
            run.pty.text()
        );
    }
}

#[test]
fn a_long_burst_of_typeahead_behind_s_is_not_replayed_when_auspex_is_back() {
    // Two thousand `b` behind the `s`, in one write (under the pty's input limit, so all of it
    // arrives before ssh starts). crossterm reads a kilobyte at a time and parses every event in
    // it at once, so when auspex stops reading there are still hundreds parsed and not yet
    // returned; if they stayed they would be read by the next reader, and the first one clears the
    // status bar's note.
    let session = "@sleep@ 0.5\nexit 4";
    let Some(mut run) = Run::start("", INVENTORY, session) else {
        return;
    };
    run.act();
    let mut burst = b"s".to_vec();
    burst.extend(std::iter::repeat_n(b'b', 2000));
    run.pty.send(&burst);
    run.pty.wait_for_text("ssh to luna exited (code 4)");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        run.pty.text().contains("ssh to luna exited (code 4)"),
        "keys from the burst were replayed after ssh:\n{}",
        run.pty.text()
    );
}

// ---------------------------------------------------------------------------------------
// Focus (AUS-14): what the terminal says decides what reaches the desktop
// ---------------------------------------------------------------------------------------

const FOCUSED: &[u8] = b"\x1b[I";
const UNFOCUSED: &[u8] = b"\x1b[O";

/// Waits for `file` to have `n` lines.
fn lines(run: &Run, file: &str, n: usize) {
    run.pty.wait_until(&format!("{n} lines in {file}"), |_| {
        run.read(file).lines().count() >= n
    });
}

/// A `notify-send` (where `common::auspex` points the program) that records the text of each
/// notification, and, for a real run, a `nix` that records each build.
fn record(run: &Run, inventory: Option<&str>) -> Option<()> {
    let t = tools(&["sleep"])?;
    t.script(
        run.dir.path(),
        "no-notify-send",
        "for last; do :; done\nprintf '%s\\n' \"$last\" >> '@dir@/told'",
    );
    if let Some(inventory) = inventory {
        t.script(
            run.dir.path(),
            "nix",
            &format!(
                "case \" $* \" in *' build '*) echo built >> '@dir@/built'; \
                 while [ ! -e '@dir@/go' ]; do @sleep@ 0.02; done;; \
                 *) printf '%s\\n' '{inventory}';; esac"
            ),
        );
    }
    Some(())
}

/// `b`, and its end on the screen. The build is held until the screen says it runs, so that the
/// end seen is this one's and not the one before. Whatever is to be told has been asked for by
/// then, and is delivered before auspex leaves.
fn build(run: &mut Run, nth: usize) {
    let go = run.file("go");
    let _ = std::fs::remove_file(&go);
    run.pty.send(b"b");
    lines(run, "built", nth);
    run.pty.wait_for_text("build luna: running");
    std::fs::write(&go, "").unwrap();
    run.pty.wait_for_text("build luna: succeeded");
}

#[test]
fn the_terminals_focus_events_decide_and_the_handoff_forgets_them() {
    let Some(mut run) = Run::start("", INVENTORY, &exits_with(0)) else {
        return;
    };
    if record(&run, Some(INVENTORY)).is_none() {
        return;
    }
    run.act();
    run.pty.send(FOCUSED);
    build(&mut run, 1);
    assert_eq!(run.read("told"), "", "focused: nothing");
    run.pty.send(UNFOCUSED);
    build(&mut run, 2);
    lines(&run, "told", 1);
    run.pty.send(FOCUSED);
    run.pty.send(b"s");
    run.wait_for_login();
    run.pty.send(b"exit\n");
    run.pty.wait_for_text("ssh to luna exited (code 0)");
    // What was true before ssh had the terminal is not known to be true now.
    build(&mut run, 3);
    lines(&run, "told", 2);
    run.pty.send(b"q");
    assert_eq!(run.pty.wait_exit().code(), Some(0));
    // Leaving waited for every send: the focused build never made one.
    assert_eq!(run.read("told").lines().count(), 2, "{}", run.read("told"));
}

#[test]
fn the_demo_never_runs_notify_send() {
    let Some(t) = tools(&["setsid"]) else {
        return;
    };
    let dir = tempdir();
    let mut cmd = auspex(dir.path());
    cmd.arg("--demo").env("TERM", "xterm-256color");
    let mut run = Run {
        pty: spawn(&cmd, t.get("setsid")),
        dir,
    };
    if record(&run, None).is_none() {
        return;
    }
    run.pty.wait_for_text("│ settled │");
    // Unfocused, so a real sender would certainly be called.
    run.pty.send(UNFOCUSED);
    run.pty.send(b"b");
    run.pty.send(b"L");
    // The build is over, and the Log tab says what the demo did not send. (The main view's last
    // line says it too: the tab's own footer is what tells the two apart.)
    run.pty.wait_for_text("q/esc close");
    run.pty.wait_for_text("demo, not sent");
    // The first `q` closes the Log tab, the second quits.
    run.pty.send(b"q");
    run.pty.wait_until("the Log tab to close", |raw| {
        !common::pty::screen(raw).contains("q/esc close")
    });
    run.pty.send(b"q");
    assert_eq!(run.pty.wait_exit().code(), Some(0));
    // Leaving waited for every send.
    assert_eq!(run.read("told"), "");
}

// ---------------------------------------------------------------------------------------
// A terminal nobody reads (AUS-55; `tests/stuck.rs` for the rest)
// ---------------------------------------------------------------------------------------

/// The Ctrl-C that was ssh's reaches auspex too, and must not count as auspex ending: it would
/// give up on a frozen terminal afterwards, and leave a wrong screen.
#[test]
fn a_ctrl_c_typed_at_ssh_does_not_make_auspex_give_up_on_a_frozen_terminal() {
    // Ready by the shell's own redirection: a shell that is still waiting for a `touch` ignores
    // the Ctrl-C, and the login never ends.
    let Some(mut run) = Run::start("", INVENTORY, ": > '@dir@/ssh.ready'\nread line") else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    run.pty.send(b"\x03");
    run.pty.wait_until("the TUI again", |raw| {
        state(raw, ENTER_ALT, LEAVE_ALT) == Some(true) && count(raw, ENTER_ALT) == 2
    });
    run.pty.wait_for_text("terra");
    run.pty.stop_reading();
    std::thread::sleep(Duration::from_secs(4));
    run.pty.send(b"?");
    std::thread::sleep(Duration::from_millis(500));
    run.pty.read_again();
    run.pty.wait_until("the whole help", |raw| {
        let raw: Vec<u8> = raw.iter().copied().filter(|b| *b != 0).collect();
        let screen = common::pty::screen(&raw);
        screen.contains("half a page down") && screen.contains("search names")
    });
    // And it is auspex's again: it ends a run whose terminal takes nothing.
    run.pty.stop_reading();
    run.pty.signal(Signal::INT);
    assert_eq!(run.pty.wait_exit().code(), Some(130));
}

#[test]
fn sigterm_while_ssh_has_a_frozen_terminal_still_ends_both() {
    let Some(mut run) = Run::start("", INVENTORY, "touch '@dir@/ssh.ready'\nexec @sleep@ 600")
    else {
        return;
    };
    run.act();
    run.pty.send(b"s");
    run.wait_for_login();
    let ssh = wait_for_pids(&run.file("ssh.pid"), 1)[0];
    run.pty.stop_reading();
    run.pty.signal(Signal::TERM);
    assert_eq!(run.pty.wait_exit().code(), Some(143));
    assert!(!alive(ssh), "ssh is gone");
    assert!(run.pty.cooked());
}
