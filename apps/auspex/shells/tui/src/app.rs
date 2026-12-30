//! Putting it together: arguments, config, the runtime, termination signals, and the two
//! ways of running (headless and the TUI).
//!
//! # Signals
//!
//! Children run in sessions of their own, so the terminal's signals never reach them, and if
//! auspex died from a signal no destructor would run to kill them. So an
//! [`auspex_effects::Termination`] is created once, inside the runtime and before anything
//! can spawn a child, and kept until exit. From then on SIGINT, SIGTERM, SIGHUP and SIGQUIT
//! no longer kill auspex: each mode's loop selects on it, and when it fires the shell
//! cancels every token, waits for the adapters to kill and reap their process groups,
//! restores the terminal and exits with 128 + the signal's number.
//!
//! # The terminal
//!
//! Every write to it goes through [`crate::tty`], so that a terminal nobody reads cannot keep
//! auspex from ending. Every exit path calls [`crate::tty::restore`] itself. The panic hook is ours ([`crate::panics`]),
//! not the one `ratatui::try_init` installs: that one restores the terminal on whatever thread
//! panicked, and a panic in a task does not end the loop that is drawing on it. A panic on the loop
//! thread restores the terminal and uncordons; a panic in a task ends the run in order, through
//! the same path as a signal.

use std::future::Future;
use std::io::IsTerminal as _;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{
    AlertmanagerConfig, Config, DiffConfig, Event, FilesConfig, ForgeConfig, FreezeConfig,
    PrometheusConfig, RunnerForge, RunnersSetup, SavedFreezes, ShellEnd, SourceStatus,
};
use auspex_domain::runners::RunnersConfig;
use auspex_effects::Termination;
use auspex_effects::deploylog::{self, Identity, OpenParams};
use auspex_effects::desktop::DEFAULT_NOTIFY_SEND;
use auspex_effects::freeze::{self, FreezeStore};
use clap::Parser as _;

use crate::backend::{Backend, Real, program};
use crate::cli::{Args, Mode};
use crate::config::{self, FlakeSource, Settings};
use crate::demo::{self, Demo};
use crate::handoff::{self, TerminalEvents};
use crate::keymap::{Key, Keymap};
use crate::log::{Log, say};
use crate::notify::Sink;
use crate::panics::{self, Hooks};
use crate::shell::Shell;
use crate::theme::{self, Theme};
use crate::ui::{Context, Ui};
use crate::{headless, tty};

/// The TUI's frame rate. The frame timer repaints whether or not anything changed, so
/// answers arriving on other tasks never touch the terminal themselves.
const FRAME: Duration = Duration::from_millis(33);

/// Anything that is not the fleet's problem: a usage or config error, or auspex itself
/// unable to do its job (no usable terminal, the report could not be written, no runtime).
/// 1 means only "the fleet has a problem" (review C4); signals are 128 + n.
const USAGE: u8 = 2;

/// The core's configuration from the settings and the resolved flake.
#[must_use]
pub fn core_config(settings: &Settings, flake: String) -> Config {
    Config {
        flake,
        target_overrides: settings
            .machines
            .iter()
            .filter_map(|(name, m)| m.target.clone().map(|t| (name.clone(), t)))
            .collect(),
        prometheus: settings.prometheus.as_ref().map(|p| PrometheusConfig {
            // Only the labels the config names: for every other machine the core asks under
            // the machine's name, which the adapter turns into the default `<name>:9100`.
            instances: settings
                .machines
                .iter()
                .filter_map(|(name, m)| m.prometheus_instance.clone().map(|i| (name.clone(), i)))
                .collect(),
            max_age_seconds: p.stale_after,
        }),
        alertmanager: settings
            .alertmanager_url
            .as_ref()
            .map(|_| AlertmanagerConfig {
                instances: settings
                    .machines
                    .iter()
                    .filter_map(|(name, m)| {
                        m.prometheus_instance.clone().map(|i| (name.clone(), i))
                    })
                    .collect(),
            }),
        forge: settings.forge.as_ref().map(|f| ForgeConfig {
            host: f.host.clone(),
            repo: f.repo.clone(),
        }),
        runners: settings.runners.as_ref().map(|r| {
            Box::new(RunnersSetup {
                forges: r
                    .forges
                    .iter()
                    .map(|f| RunnerForge {
                        forge: f.name.clone(),
                        scope: f.scope.to_string(),
                        site: f.site.clone(),
                    })
                    .collect(),
                join: RunnersConfig {
                    unit_glob: r.unit_glob.clone(),
                    memory_warn_percent: r.memory_warn_percent,
                    hosts: r.hosts.clone(),
                    machines: r.machines.clone(),
                },
            })
        }),
        binary_cache: settings.cache_url.is_some(),
        // What `f` saved is read where the run is built (it is I/O): see `load_freezes`.
        freeze: FreezeConfig {
            declared: settings
                .machines
                .iter()
                .filter(|(_, m)| m.frozen)
                .map(|(name, _)| name.clone())
                .collect(),
            saved: SavedFreezes::default(),
        },
        files: settings
            .behind
            .files
            .then_some(FilesConfig { evaluate: true }),
        diff: settings.diff.enabled.then_some(DiffConfig {
            timeout_seconds: settings.timeouts.diff,
        }),
        // Clamped to the TUI where the run is built: a headless run never acts.
        allow_act: true,
        local_system: auspex_effects::clan::current_system(),
        access_check: true,
        public_machines: settings
            .machines
            .iter()
            .filter(|(_, m)| m.public)
            .map(|(name, _)| name.clone())
            .collect(),
        preflight_timeout_seconds: settings.timeouts.diff,
        watch_seconds: settings.timeouts.settle,
        rolling: auspex_core::RollingConfig {
            rules: settings.rolling.clone(),
            parallel: usize::try_from(settings.update.parallel).unwrap_or(usize::MAX),
            ready_timeout_seconds: settings.update.ready_timeout,
            poll_interval_seconds: settings.update.poll_interval,
            // Only a Kubernetes group needs it, and the group is the one refused: the others
            // are rolled whatever the kubeconfig says.
            kubernetes_unavailable: config::resolve_kubeconfig(settings.kubeconfig.as_deref())
                .err(),
        },
    }
}

/// The core's configuration for how this run is shown.
///
/// Act mode is for the terminal UI, where an operator can answer a confirmation. A headless
/// run (`--plain`, `--json`) cannot be put in it: the core is told so here, once, and refuses
/// to enter it whatever events it is sent.
#[must_use]
pub fn for_mode(mut config: Config, mode: Mode) -> Config {
    config.allow_act &= mode == Mode::Tui;
    // A headless run evaluates nothing for the files a machine imports.
    if mode != Mode::Tui
        && let Some(files) = &mut config.files
    {
        files.evaluate = false;
    }
    config
}

/// Reads what `f` saved into `config`, and tells `shell` where to keep the next freeze.
///
/// `store` is `None` when there is no usable state directory: the freezes are then unknown (see
/// [`load_freezes`]), which the log says once, since the status bar will say what it costs.
/// `main` calls this for every real run, and the tests call it too, so the wiring is the one that
/// ships.
pub async fn setup_freezes(shell: &Shell, config: &mut Config, store: Option<FreezeStore>) {
    config.freeze.saved = load_freezes(store.as_ref()).await;
    if let SavedFreezes::Unknown(why) = &config.freeze.saved {
        shell.log.line(&format!(
            "freezes made with f are unknown, so no machine can be updated until this is fixed: {why}"
        ));
    }
    if let Some(store) = store {
        shell.set_freeze_store(store);
    }
}

/// The freezes `f` saved, or why they are unknown.
///
/// `None` is no usable state directory (neither `XDG_STATE_HOME` nor `HOME` is absolute). Either
/// way it is **unknown, not empty**: an empty set would let `u` through on a machine the operator
/// froze, so the core refuses to update anything until the file can be read.
pub async fn load_freezes(store: Option<&FreezeStore>) -> SavedFreezes {
    let Some(store) = store else {
        return SavedFreezes::Unknown(
            "no usable state directory (XDG_STATE_HOME or HOME), so freezes cannot be read or kept"
                .to_owned(),
        );
    };
    match store.load().await {
        Ok(set) => SavedFreezes::Known(set),
        Err(e) => SavedFreezes::Unknown(e.to_string()),
    }
}

const fn signal_exit(name: &str) -> u8 {
    let number = match name.as_bytes() {
        b"SIGHUP" => 1,
        b"SIGINT" => 2,
        b"SIGQUIT" => 3,
        _ => 15,
    };
    128 + number
}

/// `main`.
pub fn main() -> ExitCode {
    std::panic::set_hook(Box::new(panics::print));
    let args = match Args::try_parse() {
        Ok(a) => a,
        Err(e) => {
            if e.use_stderr() {
                // clap quotes the offending argument; plain text, sanitised (finding 4).
                crate::log::to_stderr(&crate::log::clean(&e.render().to_string()));
            } else {
                let _ = e.print(); // --help, --version: our own text
            }
            return if e.use_stderr() {
                ExitCode::from(USAGE)
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    let loaded = match config::load(args.config.as_deref()) {
        Ok(l) => l,
        Err(e) => {
            say(&e.to_string());
            return ExitCode::from(USAGE);
        }
    };
    let mut warnings = loaded.warnings;
    let keymap = match Keymap::with_overrides(&loaded.settings.keymap, &mut warnings) {
        Ok(k) => k,
        Err(e) => {
            let file = loaded
                .path
                .as_ref()
                .map_or_else(String::new, |p| format!("config file {}: ", p.display()));
            say(&format!("{file}{e}"));
            return ExitCode::from(USAGE);
        }
    };
    let clan_dir = std::env::var("CLAN_DIR").ok();
    let (flake, source) = match config::resolve_flake(
        args.flake.as_deref(),
        clan_dir.as_deref(),
        loaded.settings.flake.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            say(&e);
            return ExitCode::from(USAGE);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            say(&format!("cannot start the async runtime: {e}"));
            return ExitCode::from(USAGE);
        }
    };
    // Synchronously, before `Termination` takes the signals over (the runtime is built
    // already, but nothing runs on it yet): the read is bounded now (review finding 3), and even so nothing slow may sit
    // between taking SIGINT and the first place that listens for it.
    let (theme, theme_note) = if args.mode() == Mode::Tui {
        theme::load(loaded.settings.theme_file.as_deref())
    } else {
        (Theme::Ansi, None)
    };
    warnings.extend(theme_note);
    let run = Run {
        args,
        settings: loaded.settings,
        warnings,
        keymap,
        flake,
        source,
        theme,
    };
    let code = runtime.block_on(run.run());
    // A DNS lookup cannot be interrupted, only abandoned: do not wait for its thread.
    runtime.shutdown_timeout(Duration::from_millis(500));
    // A task that panicked after the loop had read the record (while the runtime was going down):
    // printed by the hook, and never a success.
    if panics::late_task_panic() && code == ExitCode::SUCCESS {
        return ExitCode::from(USAGE);
    }
    code
}

struct Run {
    args: Args,
    settings: Settings,
    warnings: Vec<String>,
    keymap: Keymap,
    flake: String,
    source: FlakeSource,
    theme: Theme,
}

impl Run {
    async fn run(self) -> ExitCode {
        // Before anything can spawn a child: from here on the four termination signals are
        // ours to act on, and none is lost between two polls.
        let mut term = match Termination::new().and_then(|t| tty::watch_signals().map(|()| t)) {
            Ok(t) => t,
            Err(e) => {
                say(&format!("cannot handle termination signals: {e}"));
                return ExitCode::from(USAGE);
            }
        };
        let mode = self.args.mode();
        let log = if mode == Mode::Tui {
            Log::memory()
        } else {
            Log::Stderr
        };
        for w in &self.warnings {
            log.line(w);
        }
        let (backend, config, shown) = if self.args.demo {
            (
                Backend::Demo(Demo::default()),
                demo::config(),
                demo::FLAKE.to_owned(),
            )
        } else {
            let real = Real::new(&self.settings, self.source);
            for n in real.notes() {
                log.line(&n);
            }
            (
                Backend::Real(Box::new(real)),
                core_config(&self.settings, self.flake.clone()),
                format!("{} (from {})", self.flake, self.source.describe()),
            )
        };
        let mut config = for_mode(config, mode);
        let settle = self.settings.timeouts.settle;
        let shell = Shell::new(backend, log, Duration::from_secs(settle));
        if !self.args.demo {
            shell.expect_machines(self.settings.machines.keys().cloned().collect());
        }
        // Headless runs tell nobody; the demo only says what it would have told.
        if mode == Mode::Tui {
            shell.set_notifier(if self.args.demo {
                Sink::Demo
            } else {
                let program = program("AUSPEX_NOTIFY_SEND", DEFAULT_NOTIFY_SEND.into());
                Sink::real(&self.settings, program)
            });
        }
        if !self.args.demo && mode == Mode::Tui {
            if let Some(path) = deploylog::default_path() {
                shell.set_action_log(OpenParams::new(
                    path,
                    Identity::current(env!("CARGO_PKG_VERSION")),
                    std::path::PathBuf::from(&self.flake),
                ));
                shell.close_interrupted_rows();
            } else {
                shell.log.line(
                    "no usable state directory (XDG_STATE_HOME or HOME), so actions are not logged",
                );
            }
        }
        // What `f` froze in earlier runs. Read for headless runs too: `--json` reports `frozen`.
        // The demo has no state file (it is not a fleet), so a freeze there lasts for the run.
        if !self.args.demo {
            let store = freeze::default_path()
                .map(|path| FreezeStore::new(path, freeze::fleet_key(&self.flake)));
            setup_freezes(&shell, &mut config, store).await;
        }
        if let Some(diff) = config.diff {
            shell.set_preview_grace(Duration::from_secs(diff.timeout_seconds));
        }
        match mode {
            Mode::Plain | Mode::Json => headless(&shell, config, mode, &mut term, settle).await,
            Mode::Tui => ExitCode::from(
                tui(&shell, config, &self.keymap, &self.theme, &shown, &mut term).await,
            ),
        }
    }
}

/// How long `--plain` and `--json` wait, after the scan has settled, for the cached counts of
/// commits touching machines' files.
pub const HEADLESS_FILES_WAIT: Duration = Duration::from_secs(30);

/// Waits for the counts of files, at most `limit` in all: past it the core is told, and what is
/// still to be listed is "not computed", whether or not the adapter ever answers.
pub async fn wait_for_files(shell: &Arc<Shell>, limit: Duration) {
    let answered = async {
        while shell.view().refresh.files_pending {
            shell.changed().await;
        }
    };
    if tokio::time::timeout(limit, answered).await.is_err() {
        let generation = shell.view().refresh.generation;
        shell.send(Event::FilesDeadlinePassed { generation });
    }
}

async fn headless(
    shell: &Arc<Shell>,
    config: Config,
    mode: Mode,
    term: &mut Termination,
    settle: u64,
) -> ExitCode {
    shell.send(Event::Start(config));
    // `refresh.settled` always becomes true: the deadline marks whatever is still pending,
    // and the previews, which it leaves running, have the core's backstop `timeouts.diff` later
    // (so the worst case is `settle + diff`). The counts of commits touching files are not
    // part of `settled`: they get [`HEADLESS_FILES_WAIT`] more, in all.
    let done = async {
        while !shell.view().refresh.settled {
            shell.changed().await;
        }
        wait_for_files(shell, HEADLESS_FILES_WAIT).await;
    };
    tokio::select! {
        () = done => {}
        signal = term.recv() => {
            shell.log.line(&format!("{signal}: stopping"));
            shell.shutdown().await;
            return ExitCode::from(signal_exit(signal));
        }
    }
    let view = shell.view();
    shell.shutdown().await;
    // Likewise the CI badge's reason: `--json` has it in `fleet_ci.reason`, `--plain` has no line
    // for it, and neither has a status bar.
    shell.note_ci(&view);
    shell.note_runners(&view);
    // The TUI shows "prom: down"; headless output would otherwise not say it at all (C3).
    if let SourceStatus::Unavailable { reason } = &view.prometheus {
        shell.log.line(&format!(
            "prometheus unavailable, so health comes from ssh: {reason}"
        ));
    }
    if let SourceStatus::Unavailable { reason } = &view.alertmanager {
        shell.log.line(&format!(
            "alertmanager unavailable, so alerts are unknown: {reason}"
        ));
    }
    let text = match mode {
        Mode::Json => headless::json(&view.report),
        _ => headless::plain(&view, std::io::stdout().is_terminal(), settle),
    };
    let written = tty::write_stdout(text.as_bytes());
    // Given up on a terminal that was not read: only a signal does that here, and the run ends
    // with it, not with the status of a report nobody got.
    if tty::gave_up() {
        return ExitCode::from(signal_exit(term.recv().await));
    }
    if let Err(e) = written {
        // A closed pipe (`| head`) is not worth a message on a broken stream; still 2, as
        // the report was not delivered.
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            say(&format!("cannot write the report: {e}"));
        }
        return ExitCode::from(USAGE);
    }
    ExitCode::from(headless::exit_status(&view))
}

#[expect(
    clippy::too_many_lines,
    reason = "the whole interactive run, in the order it happens: setup, the loop, the way out"
)]
/// The whole interactive run, and its exit code.
///
/// Public for `tests/stuck.rs`, which runs it on a pty over a fake `clan`: the built binary only
/// runs the `clan` the fleet's lock builds in the nix store, which a test cannot fake.
#[doc(hidden)]
pub async fn tui(
    shell: &Arc<Shell>,
    config: Config,
    keymap: &Keymap,
    theme: &Theme,
    flake: &str,
    term: &mut Termination,
) -> u8 {
    // Not `ratatui::try_init`: its panic hook restores the terminal on whatever thread panicked,
    // which under a loop that goes on drawing leaves cooked mode and bracketed paste off. Ours
    // (below) does it for the loop thread only.
    let mut terminal = match tty::init() {
        Ok(t) => t,
        Err(e) => {
            say(&format!(
                "cannot use the terminal ({e}); try --plain or --json"
            ));
            return USAGE;
        }
    };
    // A panic on this thread ends auspex: the terminal is given back and what was cordoned for an
    // update that had not started is uncordoned. A panic anywhere else touches neither; it ends
    // the run through the loop, in order (see `panics`).
    let loop_thread = std::thread::current().id();
    shell.set_loop_thread(loop_thread);
    let hooks = Hooks::install(loop_thread, shell.cordons(), Arc::new(panics::Real));
    // A panic here leaves no way out that closes the action log's rows: the hook does it.
    hooks.on_left({
        let shell = Arc::clone(shell);
        move |lines| shell.record_left(lines)
    });
    enter_bracketed_paste();
    // Where `s` asks for the terminal; before the first key, so a request always has an answer.
    let (handoff_tx, mut handoff_rx) = tokio::sync::mpsc::unbounded_channel();
    shell.set_handoff(handoff_tx);
    shell.send(Event::Start(config));
    let mut ui = Ui::default();
    let mut events = TerminalEvents::start();
    // The terminal is the shell's, not ours: ssh was stopped by a signal and auspex is leaving.
    let mut terminal_left = false;
    let mut frames = tokio::time::interval(FRAME);
    let mut failure: Option<String> = None;
    // When the current refresh started, so a second `r` can tell a list that is merely
    // starting from one that hangs.
    let mut refresh = (shell.view().refresh.generation, std::time::Instant::now());
    let mut code: u8 = 0;
    let mut ended_by_panic = false;
    loop {
        // Before anything looks at the core: a panic in a task is recorded by the hook before it
        // unwinds, and the core's lock it may hold is poisoned only after that.
        let panicked = hooks.task_panic();
        // The hook marks the core failed before it records the message: a loop that passes between
        // the two sees the flag first, and that is the panic too.
        if panicked.is_some() || shell.core_failed() {
            let message = panicked.unwrap_or_else(|| "a call into the core panicked".to_owned());
            // The wind-down below can take a while and draws nothing: say why, once, now.
            let status = "a task panicked, so auspex is stopping the run";
            shell.log.line(&format!("{status}: {message}"));
            shell.warn(status);
            let log = shell.log.lines();
            let ctx = Context {
                theme,
                keymap,
                flake,
                log: &log,
                output: shell.output(),
                now: std::time::Instant::now(),
            };
            let _ = terminal.draw(|f| shell.draw(f, &mut ui, &ctx));
            ended_by_panic = true;
            code = USAGE;
            break;
        }
        if shell.view().quit {
            break;
        }
        tokio::select! {
            _ = frames.tick() => {
                ui.frame = ui.frame.wrapping_add(1);
                let log = shell.log.lines();
                let ctx = Context { theme, keymap, flake, log: &log, output: shell.output(), now: std::time::Instant::now() };
                if let Err(e) = terminal.draw(|f| shell.draw(f, &mut ui, &ctx)) {
                    failure = Some(format!("cannot draw: {e}"));
                    code = USAGE;
                    break;
                }
            }
            event = events.next() => match event {
                Some(Ok(crossterm::event::Event::FocusGained)) => shell.set_focus(Some(true)),
                Some(Ok(crossterm::event::Event::FocusLost)) => shell.set_focus(Some(false)),
                Some(Ok(event)) => {
                    let view = shell.view();
                    if view.refresh.generation != refresh.0 {
                        refresh = (view.refresh.generation, std::time::Instant::now());
                    }
                    // A paste is its own event (bracketed paste is on), never typed keys.
                    let events = if let crossterm::event::Event::Paste(text) = &event {
                        ui.paste(text, &view, refresh.1.elapsed(), keymap, std::time::Instant::now())
                    } else if let Some(key) =
                        event.as_key_press_event().and_then(|k| Key::from_event(&k))
                    {
                        ui.key(key, &view, refresh.1.elapsed(), keymap, std::time::Instant::now())
                    } else {
                        continue;
                    };
                    for e in events {
                        shell.send(e);
                    }
                }
                // Matched here rather than as a `Some(Ok(..))` pattern on the arm, which
                // `select!` answers by disabling the branch: the frame timer would go on
                // painting a screen no key can reach.
                Some(Err(e)) => {
                    // Said after the terminal is restored, so it is readable (review finding 6).
                    failure = Some(format!("cannot read the terminal: {e}"));
                    code = USAGE;
                    break;
                }
                None => shell.send(Event::Terminate),
            },
            // `s`: the terminal goes to ssh until it ends. Nothing is drawn and no key is read
            // meanwhile (this arm does not return), but the runtime goes on without us.
            Some(request) = handoff_rx.recv() => {
                // The reader is stopped before ssh starts, or it would take ssh's keys.
                events.stop();
                handoff::leave_terminal(&hooks);
                // A terminal given up on while leaving it: auspex is ending, and ssh would be
                // started on it, with auspex alive and no longer waiting for it afterwards.
                if tty::gave_up() {
                    let _ = request.reply.send(ShellEnd::NotStarted {
                        reason: "auspex is ending".to_owned(),
                    });
                    tokio::select! {
                        // With both pending, the signal: not tokio's pick.
                        biased;
                        signal = term.recv() => code = signal_exit(signal),
                        _ = hooks.task_panicked() => {
                            ended_by_panic = true;
                            code = USAGE;
                        }
                    }
                    break;
                }
                // Nothing reports the focus until the terminal is taken back.
                shell.set_focus(None);
                let session = handoff::run(&request.program, &request.args, term).await;
                if let Some(signal) = session.stopped_by {
                    // ssh is gone and the terminal is already the shell's: leave it so.
                    terminal_left = true;
                    code = signal_exit(signal);
                    let _ = request.reply.send(session.end);
                    break;
                }
                if let Err(e) = handoff::enter_terminal(&mut terminal, &hooks) {
                    terminal_left = true;
                    failure = Some(format!("cannot take the terminal back from ssh: {e}"));
                    code = USAGE;
                    let _ = request.reply.send(session.end);
                    break;
                }
                events = TerminalEvents::start();
                // The frames that were due while ssh ran are not owed.
                frames.reset();
                let _ = request.reply.send(session.end);
            }
            signal = term.recv() => {
                code = signal_exit(signal);
                break;
            }
            // A panic outside this thread: the top of the loop ends the run in order, as for a signal.
            _ = hooks.task_panicked() => {}
        }
    }
    // Leaving, whatever the reason: from here no write waits long for the terminal.
    tty::end();
    // Cancel and reap first, then give the terminal back. A second signal ends the wait for the
    // roll to stop, but not the uncordon after it.
    let (code, lines) = wind_down(
        shell,
        &hooks,
        Leaving {
            code,
            ended_by_panic,
            terminal_left,
            failure,
        },
        async {
            let _ = term.recv().await;
        },
    )
    .await;
    for line in lines {
        say(&line);
    }
    code
}

/// Why and how the loop is leaving.
#[derive(Debug)]
pub struct Leaving {
    /// The exit code so far: 0 for a quit, 128 + n for a signal, `USAGE` for auspex's own failure.
    pub code: u8,
    /// A panic in a task ended the loop.
    pub ended_by_panic: bool,
    /// The terminal is the shell's already (ssh was stopped by a signal, or could not be taken back).
    pub terminal_left: bool,
    /// What went wrong in the loop itself, to say once the terminal is back.
    pub failure: Option<String>,
}

/// The way out, in order, the same for a `q`, a signal and a panic in a task.
///
/// The roll is stopped (what an action runs is killed and reaped, its row logged `cancelled`, a
/// drained node uncordoned: [`Shell::terminate_with`]), then **the loop gives the terminal back**
/// (the panic hook does not, for a panic in a task). Returns the exit code, and the lines to say
/// now that the terminal can show them: what went wrong in the loop, a panic in a task if there
/// was one (said whether it ended the run or happened while a `q` or a signal was ending it,
/// and never a success), and the nodes auspex cordoned and could not give back or left cordoned
/// on purpose, each with its command.
pub async fn wind_down(
    shell: &Arc<Shell>,
    hooks: &Hooks,
    leaving: Leaving,
    interrupt: impl Future<Output = ()>,
) -> (u8, Vec<String>) {
    shell.terminate_with(interrupt).await;
    hooks.terminal().paste_and_focus_off();
    if !leaving.terminal_left {
        hooks.terminal().restore();
    }
    // The terminal is back for good: a task that panics from here on is printed as it happens, and
    // makes the exit a failure ([`panics::late_task_panic`]); the record is read next.
    hooks.finish();
    let mut code = leaving.code;
    let mut lines: Vec<String> = leaving.failure.into_iter().collect();
    if let Some(message) = hooks.task_panic() {
        lines.push(if leaving.ended_by_panic {
            format!("a panic in a task ended the run: {message}")
        } else {
            format!("a task panicked during the run: {message}")
        });
        if code == 0 {
            code = USAGE;
        }
    }
    lines.extend(shell.exit_report());
    (code, lines)
}

/// Asks the terminal to deliver a paste as one `Event::Paste` instead of typed keys, and to say
/// when the window gains or loses the focus (for the desktop notifications).
///
/// Without it a paste arrives as keystrokes: pasted `Ayuy` would turn on act mode and start an
/// update. See [`Ui::paste`] for what a paste may do. Undone at exit, and by a panic on the loop
/// thread (see [`panics`]), which would otherwise leave the operator's shell with bracketed paste on.
fn enter_bracketed_paste() {
    let mut screen = tty::Screen::default();
    let _ = crossterm::execute!(
        screen,
        crossterm::event::EnableBracketedPaste,
        crossterm::event::EnableFocusChange
    );
}
