//! Helpers the integration tests share: the demo driven to its end, a rendered frame as
//! text, snapshot files, fake programs, and running the built binary in an environment of
//! its own.
//!
//! Every run of the binary gets fresh `HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME` and
//! `XDG_RUNTIME_DIR`, so no test reads the real config, eval cache, state (freezes, action log)
//! or `~/.ssh`.
//! Fake programs are POSIX `sh` scripts with the absolute path of the `sh` on `PATH` as
//! their interpreter (copied from `crates/auspex-effects/tests/common`, as is `alive`). Tests
//! signal and kill only processes they spawned, by pid.

#![allow(dead_code, reason = "each test file uses a different subset")]

pub mod pty;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use auspex_core::{Event, ViewModel};
use auspex_effects::deploylog::{Identity, OpenParams};
use auspex_tui::backend::Backend;
use auspex_tui::demo::{self, Demo};
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::log::Log;
use auspex_tui::output::Output as ActionOutput;
use auspex_tui::shell::Shell;
use auspex_tui::theme::Theme;
use auspex_tui::ui::{self, Context, Ui};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

/// The demo, started. Call from a test with paused time.
pub fn started_demo() -> Arc<Shell> {
    started_demo_with(Demo::default())
}

/// [`started_demo`] with a script of its own.
pub fn started_demo_with(demo: Demo) -> Arc<Shell> {
    let shell = Shell::new(Backend::Demo(demo), Log::memory(), Duration::from_secs(120));
    shell.send(Event::Start(demo::config()));
    shell
}

/// The demo, run to its settled end. Call from a test with paused time.
pub async fn settled_demo() -> Arc<Shell> {
    settled_demo_with(Demo::default()).await
}

/// Waits until the scan has settled and the counts of files that follow it are in.
pub async fn quiet(shell: &Arc<Shell>) {
    loop {
        let refresh = shell.view().refresh;
        if refresh.settled && !refresh.files_pending {
            break;
        }
        shell.changed().await;
    }
}

/// [`settled_demo`] with a script of its own (what the checks before an update find, say).
pub async fn settled_demo_with(demo: Demo) -> Arc<Shell> {
    let shell = Shell::new(Backend::Demo(demo), Log::memory(), Duration::from_secs(120));
    shell.send(Event::Start(demo::config()));
    quiet(&shell).await;
    shell
}

/// [`settled_demo`] with `config` (the demo's, changed): freezes, say.
pub async fn settled_demo_config(config: auspex_core::Config) -> Arc<Shell> {
    let shell = Shell::new(
        Backend::Demo(Demo::default()),
        Log::memory(),
        Duration::from_secs(120),
    );
    shell.send(Event::Start(config));
    quiet(&shell).await;
    shell
}

/// Types `keys` (each char a key; `\n` is Enter, `\x1b` Esc) into `ui` against `shell`, with no
/// frame drawn between them: typeahead, all in one burst.
pub fn type_keys(shell: &Arc<Shell>, ui: &mut Ui, keymap: &Keymap, keys: &str) {
    for c in keys.chars() {
        let key = match c {
            '\n' => Key::plain(crossterm::event::KeyCode::Enter),
            '\t' => Key::plain(crossterm::event::KeyCode::Tab),
            '\x1b' => Key::plain(crossterm::event::KeyCode::Esc),
            c => Key::char(c),
        };
        press(shell, ui, keymap, key);
    }
}

thread_local! {
    static CLOCK: (Instant, std::cell::Cell<Duration>) = (Instant::now(), std::cell::Cell::new(Duration::ZERO));
}

/// How long a test waits for something that must happen, and the budget it gives a product bound
/// that is not what the test is about. Every shorter bound is a bet on when the scheduler runs a
/// process: an idle laptop wins it, and a CI box with the rest of a build beside it, or twelve
/// busy loops sharing the core at a better priority (AUS-45, AUS-47), does not, and the test then
/// fails with nothing wrong in the product. A wait that ends the moment its condition holds costs
/// nothing when the bound is long, so these are long: a condition that never comes fails after
/// this, which is five minutes, not never. (Five and not the two of `auspex-effects`: a test here
/// starts the whole shell with its fake `clan`, `kubectl` and `ssh`, and on a core shared with
/// twelve busy loops the wait for the first `kubectl uncordon` after a cancelled drain ran past two
/// minutes, AUS-47.)
pub const PATIENT: Duration = Duration::from_secs(300);

/// The test's own clock: it moves only when [`elapse`] says so, so "the question has been on
/// screen for 0.3 s" is not a race with the machine's load. One per test thread.
pub fn now() -> Instant {
    CLOCK.with(|(base, offset)| *base + offset.get())
}

/// Lets `d` pass on the test's clock.
pub fn elapse(d: Duration) {
    CLOCK.with(|(_, offset)| offset.set(offset.get() + d));
}

/// One key, as the real loop sends it: through `Ui::key`, which discards a key that answers a
/// question that has not been on screen, whole, for `QUESTION_DWELL` (on [`now`]'s clock).
pub fn press(shell: &Arc<Shell>, ui: &mut Ui, keymap: &Keymap, key: Key) {
    let view = shell.view();
    // Long after any refresh started: a test that needs "just started" builds its Screen.
    for e in ui.key(key, &view, Duration::from_secs(3600), keymap, now()) {
        shell.send(e);
    }
}

/// A paste, as the real loop sends it: through `Ui::paste`.
pub fn paste(shell: &Arc<Shell>, ui: &mut Ui, keymap: &Keymap, text: &str) {
    let view = shell.view();
    for e in ui.paste(text, &view, Duration::from_secs(3600), keymap, now()) {
        shell.send(e);
    }
}

/// One frame of `shell` is drawn (and so a question open at that moment has been shown).
pub fn frame(shell: &Arc<Shell>, ui: &mut Ui, keymap: &Keymap) {
    draw(
        &shell.view(),
        ui,
        keymap,
        &shell.log.lines(),
        shell.output(),
        120,
        40,
    );
}

/// As [`type_keys`], with a frame drawn after each key and a second let pass: an operator who
/// reads what is on the screen before pressing the next key, which is what a question asks of
/// them.
pub fn type_keys_seen(shell: &Arc<Shell>, ui: &mut Ui, keymap: &Keymap, keys: &str) {
    frame(shell, ui, keymap);
    for c in keys.chars() {
        type_keys(shell, ui, keymap, &c.to_string());
        frame(shell, ui, keymap);
        elapse(Duration::from_secs(1));
    }
}

/// One frame at `width` × `height`, as text: one line per row, trailing spaces trimmed.
pub fn render(
    view: &ViewModel,
    ui: &mut Ui,
    keymap: &Keymap,
    log: &[String],
    width: u16,
    height: u16,
) -> String {
    render_with(
        view,
        ui,
        keymap,
        log,
        &ActionOutput::default(),
        width,
        height,
    )
}

/// [`render`] with the streamed action output the Log tab draws.
pub fn render_with(
    view: &ViewModel,
    ui: &mut Ui,
    keymap: &Keymap,
    log: &[String],
    output: &ActionOutput,
    width: u16,
    height: u16,
) -> String {
    let buffer = draw(view, ui, keymap, log, output, width, height);
    let mut out = String::new();
    for y in 0..buffer.area.height {
        let mut line = String::new();
        for x in 0..buffer.area.width {
            line.push_str(buffer[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// One frame as ratatui's buffer, for tests that look at styles as well as symbols.
pub fn draw(
    view: &ViewModel,
    ui: &mut Ui,
    keymap: &Keymap,
    log: &[String],
    output: &ActionOutput,
    width: u16,
    height: u16,
) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    let ctx = Context {
        theme: &Theme::Ansi,
        keymap,
        flake: demo::FLAKE,
        log,
        output,
        now: now(),
    };
    terminal.draw(|f| ui::draw(f, view, ui, &ctx)).unwrap();
    terminal.backend().buffer().clone()
}

/// The crate's directory.
pub fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Compares `actual` with `tests/fixtures/<dir>/<name>`. With `AUSPEX_UPDATE_SNAPSHOTS=1` (and never
/// inside a Nix build) the file is written instead.
pub fn expect_file(dir: &str, name: &str, actual: &str) {
    // Under `tests/fixtures/`: the only part of `tests/` beside the sources that the
    // pipeline puts into the `ci-pure` sandbox (nix/pipeline/pipeline.nix, "Golden fixtures").
    let path = crate_dir().join("tests/fixtures").join(dir).join(name);
    if std::env::var_os("AUSPEX_UPDATE_SNAPSHOTS").is_some() && !in_nix_build() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; run with AUSPEX_UPDATE_SNAPSHOTS=1 to write it\nactual:\n{actual}",
            path.display()
        )
    });
    assert!(
        expected == actual,
        "{} differs; run with AUSPEX_UPDATE_SNAPSHOTS=1 to accept\n--- expected\n{expected}\n--- actual\n{actual}",
        path.display()
    );
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Inside a Nix build (`ci-pure`), where a skip would be a false green.
pub fn in_nix_build() -> bool {
    std::env::var_os("NIX_BUILD_TOP").is_some()
}

/// The busy-machine check, one file shared with `crates/auspex-effects`'s tests (see its
/// documentation for why it is a module by path and not a crate, and for the rule: a missed
/// bound is waved through on a busy machine locally, with a `SKIPPED` line, and never inside a
/// Nix build or on CI).
#[path = "../../../../../../crates/auspex-effects/tests/common/busy.rs"]
mod busy;

#[allow(unused_imports, reason = "each test file uses a different subset")]
pub use busy::{assert_within, too_slow_for_windows};

/// `sh` and the named tools, as absolute paths, or `None` after printing why the test is
/// skipped. Inside a Nix build a missing tool fails the test instead.
pub fn tools(names: &[&str]) -> Option<Tools> {
    let mut found = Vec::new();
    for n in std::iter::once(&"sh").chain(names) {
        if let Some(p) = find_on_path(n) {
            found.push(((*n).to_owned(), p));
        } else {
            assert!(
                !in_nix_build(),
                "{n} is not on PATH inside the Nix build; the test would be a false green"
            );
            eprintln!("SKIPPED: {n} is not on PATH");
            return None;
        }
    }
    Some(Tools(found))
}

pub struct Tools(Vec<(String, PathBuf)>);

impl Tools {
    pub fn get(&self, name: &str) -> &Path {
        &self.0.iter().find(|(n, _)| n == name).expect("asked for").1
    }

    /// Writes an executable script `name` in `dir` running `body` under `sh`. Every
    /// `@tool@` in the body is replaced by the tool's absolute path (and `@dir@` by `dir`).
    ///
    /// Written by a separate `sh` process: with tests on several threads, another thread's
    /// fork could otherwise inherit our write descriptor, and executing the script then fails
    /// with "Text file busy".
    pub fn script(&self, dir: &Path, name: &str, body: &str) -> PathBuf {
        let mut body = body.replace("@dir@", &dir.display().to_string());
        for (n, p) in &self.0 {
            body = body.replace(&format!("@{n}@"), &p.display().to_string());
        }
        let text = format!("#!{}\n{body}\n", self.get("sh").display());
        let src = dir.join(format!("{name}.src"));
        fs::write(&src, text).unwrap();
        let dst = dir.join(name);
        let status = Command::new(self.get("sh"))
            .arg("-c")
            .arg(
                r#"while IFS= read -r l || [ -n "$l" ]; do printf '%s\n' "$l"; done < "$1" > "$2""#,
            )
            .arg("sh")
            .arg(&src)
            .arg(&dst)
            .status()
            .unwrap();
        assert!(status.success());
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        dst
    }
}

/// A temporary directory with a short path (ssh's socket paths are short).
pub fn tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("ax")
        .tempdir_in(std::env::temp_dir())
        .unwrap()
}

/// The built binary, in a sandbox of its own under `home`: fresh home, config, cache and
/// runtime directories, and `CLAN_DIR` unset.
pub fn auspex(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_auspex-tui"));
    for d in ["home", "config", "cache", "run", "state"] {
        let p = home.join(d);
        fs::create_dir_all(&p).unwrap();
        if d == "run" {
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    cmd.env("HOME", home.join("home"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        // The state directory too: the freeze file and the action log live there, and the
        // developer's own environment may already point it at the real one.
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env_remove("CLAN_DIR")
        // No test may reach the real desktop: no bus, and no `notify-send` but a fake one.
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("AUSPEX_NOTIFY_SEND", home.join("no-notify-send"))
        .env_remove("AUSPEX_SSH")
        .env_remove("AUSPEX_NIX")
        .env_remove("AUSPEX_NIX_STORE")
        .env_remove("AUSPEX_NIX_EVAL_JOBS")
        .stdin(Stdio::null());
    cmd
}

/// Runs `cmd`, failing the test if it takes longer than `limit`.
pub fn run_within(cmd: &mut Command, limit: Duration) -> Output {
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = i32::try_from(child.id()).unwrap();
    // Read the pipes while waiting (a report is more than a pipe buffer holds).
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let Ok(out) = rx.recv_timeout(limit) else {
        cleanup(&[pid]);
        panic!("auspex took longer than {limit:?}");
    };
    out.unwrap()
}

/// Waits up to [`PATIENT`] for `path` to hold `lines` non-empty lines, and returns them as pids.
pub fn wait_for_pids(path: &Path, lines: usize) -> Vec<i32> {
    let start = Instant::now();
    loop {
        if let Ok(s) = fs::read_to_string(path) {
            let pids: Vec<i32> = s.lines().filter_map(|l| l.trim().parse().ok()).collect();
            if pids.len() >= lines {
                return pids;
            }
        }
        assert!(
            start.elapsed() < PATIENT,
            "{} never got {lines} pids",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether `pid` is alive (a zombie counts as gone).
pub fn alive(pid: i32) -> bool {
    let stat = format!("/proc/{pid}/stat");
    if Path::new("/proc/self/stat").exists() {
        return fs::read_to_string(stat).is_ok_and(|s| {
            s.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state != "Z" && state != "X")
        });
    }
    rustix::process::Pid::from_raw(pid)
        .is_some_and(|p| rustix::process::test_kill_process(p).is_ok())
}

/// Whether `pid` exists at all, zombies included: a child that has exited but was never
/// reaped still exists. What "the leader was reaped" is checked with: `alive` counts a zombie
/// as gone.
pub fn pid_exists(pid: i32) -> bool {
    if Path::new("/proc/self/stat").exists() {
        return Path::new(&format!("/proc/{pid}")).exists();
    }
    rustix::process::Pid::from_raw(pid)
        .is_some_and(|p| rustix::process::test_kill_process(p).is_ok())
}

/// Kills pids this test spawned that are still alive, so a failing assertion leaves
/// nothing behind.
pub fn cleanup(pids: &[i32]) {
    for &p in pids.iter().filter(|&&p| alive(p)) {
        if let Some(pid) = rustix::process::Pid::from_raw(p) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

/// Waits up to 3 s for every pid to be gone; returns the ones still alive. A process killed
/// with SIGKILL is gone within moments, but not at the instant its group leader is reaped.
pub fn still_alive_after_wait(pids: &[i32]) -> Vec<i32> {
    let start = Instant::now();
    loop {
        let left: Vec<i32> = pids.iter().copied().filter(|&p| alive(p)).collect();
        if left.is_empty() || start.elapsed() > Duration::from_secs(3) {
            return left;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether a dialog is still waiting: for the checks before an update, or in the update
/// question for the access comparison (a `y` then only asks again).
pub fn still_checking(view: &ViewModel) -> bool {
    view.confirm.as_ref().is_some_and(|c| {
        c.kind == auspex_core::ConfirmKind::Checking || c.access.iter().any(|l| l.checking)
    })
}

/// Waits (time is paused, so this is instant) until the checks before an update are over and
/// their dialog is open (or closed by a refusal's notice).
pub async fn until_checked(shell: &Arc<Shell>) {
    while still_checking(&shell.view()) {
        shell.changed().await;
    }
}

/// [`until_checked`], then one frame: the dialog the checks opened is a question of its own,
/// and a key counts for it only once a frame has drawn it.
pub async fn until_asked(shell: &Arc<Shell>, ui: &mut Ui, keymap: &Keymap) {
    until_checked(shell).await;
    frame(shell, ui, keymap);
    // ... and a question counts only once it has been on screen for the dwell.
    elapse(auspex_tui::ui::QUESTION_DWELL);
}

// ---------------------------------------------------------------------------------------
// An action log to slow down or break (AUS-34)
// ---------------------------------------------------------------------------------------

// Every test takes its log limits, its shell's log and its plain connections from here, so a new
// one gets the long limits by default (`tests/log_limits.rs` holds them to it).

/// The log at `db` with the product's limits, for a test that is about those limits.
pub fn product_log_params(db: impl Into<PathBuf>, fleet: impl Into<PathBuf>) -> OpenParams {
    let identity = Identity {
        who: "tester".to_owned(),
        host: "testhost".to_owned(),
        auspex_version: "0.0.0-test".to_owned(),
    };
    OpenParams::new(db.into(), identity, fleet.into())
}

/// The log at `db` for every other test: a stalled disk holds SQLite's lock past the product's
/// 2 s and 5 s, and the test fails with "database is locked" or a missing row (AUS-61). A lock
/// never let go still fails, after [`PATIENT`].
pub fn log_params(db: impl Into<PathBuf>, fleet: impl Into<PathBuf>) -> OpenParams {
    OpenParams {
        busy_timeout: PATIENT,
        call_timeout: PATIENT,
        ..product_log_params(db, fleet)
    }
}

/// Gives `shell` its log, and a quit that waits [`PATIENT`] for the rows where the product
/// waits 5 s and then leaves them unwritten.
pub fn use_log(shell: &Shell, params: OpenParams) {
    shell.set_log_grace(PATIENT);
    shell.set_action_log(params);
}

/// A plain connection to the log file, for a test to read, lock or break it. It waits
/// [`PATIENT`] for a lock, not rusqlite's own 5 s.
pub fn raw(db: &Path) -> rusqlite::Connection {
    let c = rusqlite::Connection::open(db).unwrap();
    c.busy_timeout(PATIENT).unwrap();
    c
}

/// A log file of the current version at `params.path`, made and closed, for a test to slow
/// down or break before the shell opens it.
pub async fn made_log(params: auspex_effects::deploylog::OpenParams) {
    auspex_effects::deploylog::ActionLog::open(params)
        .await
        .expect("the log opens")
        .close()
        .await;
}

/// How many rows the log file holds, read with a plain connection (in WAL, so while another
/// holds the write lock too).
pub fn stored(db: &Path) -> i64 {
    raw(db)
        .query_row("SELECT count(*) FROM actions", [], |r| r.get(0))
        .unwrap()
}

/// A write that blocks: another connection holds the log's write lock until `release` is sent
/// (or dropped). Returns once the lock is held.
pub fn hold_write_lock(db: &Path) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (held, is_held) = std::sync::mpsc::channel::<()>();
    let db = db.to_path_buf();
    let holder = std::thread::spawn(move || {
        let c = raw(&db);
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        held.send(()).unwrap();
        let _ = wait.recv();
        c.execute_batch("ROLLBACK").unwrap();
    });
    is_held.recv().unwrap();
    (release, holder)
}

/// Makes every `INSERT` (`on = "INSERT"`) or `UPDATE` of the log fail the way a full disk does:
/// a trigger that raises SQLite's own words for it. The log sees a failed statement, as it
/// would; the file stays usable for the test to read.
pub fn fill_the_disk(db: &Path, on: &str) {
    raw(db)
        .execute_batch(&format!(
            "CREATE TRIGGER disk_full BEFORE {on} ON actions \
             BEGIN SELECT RAISE(FAIL, 'database or disk is full'); END;"
        ))
        .unwrap();
}
