//! No drawing function may loop or panic at any terminal size, in any view state, whatever
//! the text: review finding 1 was `ui::wrap` looping forever at width 1 on a two-cell
//! character, which hung the TUI inside `terminal.draw` where no signal is looked at.
//!
//! The text here is injected straight into the view model, bypassing the domain's
//! sanitiser, so the drawing code is tested against the worst it could ever be handed:
//! wide, combining, zero-width and bidi characters, emoji, and very long words. Every test
//! runs on a thread under a time bound, so a regression fails instead of hanging CI.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use auspex_core::{
    HostJournal, HostState, InputsRead, InputsState, InputsView, JournalState, JournalView,
    UnitJournalView, VarsState, VarsView, ViewModel,
};
use auspex_domain::inputs::{Input, Inputs, Locked, Target};
use auspex_domain::journal::Journal;
use auspex_domain::journals::{MergedLine, Since};
use auspex_domain::vars::{VarRow, VarStatus, VarsReport, Wrong};
use auspex_tui::input::Prompt;
use auspex_tui::keymap::Keymap;
use auspex_tui::ui::{Ui, wrap};
use common::{render, settled_demo};

/// A backstop for a whole test. The whole fuzz takes about 2 s here and about 27 s on one
/// loaded CPU; a hang is caught much sooner by the per-case [`Watchdog`].
const BOUND: Duration = Duration::from_secs(60);

/// No fuzz case may take longer than this. Each takes milliseconds.
const PER_CASE: Duration = Duration::from_secs(5);

/// The most address space this test binary may use. A renderer that loops while
/// allocating (finding 1's grew about 40 MB/s per thread) then fails its allocation and
/// aborts instead of taking the machine's memory: the first version of this fuzz reached
/// 20 GB before its time bound (review N3). A normal run peaks at about 130 MB resident and
/// 0.9 GB of address space (thread stacks and allocator arenas), so 1.5 GiB leaves room.
const ADDRESS_SPACE: u64 = 1536 << 20;

fn limit_memory() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use rustix::process::{Resource, Rlimit, setrlimit};
        let limit = Rlimit {
            current: Some(ADDRESS_SPACE),
            maximum: Some(ADDRESS_SPACE),
        };
        setrlimit(Resource::As, limit).expect("lowering RLIMIT_AS");
    });
}

/// Aborts the whole test process when `tick` has not been called for [`PER_CASE`]: a
/// hung case fails in seconds, before it can grow, and a thread stuck in a loop is not
/// left running.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

struct Watchdog {
    last: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
    start: Instant,
}

impl Watchdog {
    fn new(what: &'static str) -> Self {
        limit_memory();
        let last = Arc::new(AtomicU64::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let (l, d) = (Arc::clone(&last), Arc::clone(&done));
        std::thread::spawn(move || {
            while !d.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                let since = millis(start.elapsed()).saturating_sub(l.load(Ordering::Relaxed));
                if since > millis(PER_CASE) && !d.load(Ordering::Relaxed) {
                    eprintln!("{what}: one case took over {PER_CASE:?}: a loop; aborting");
                    std::process::abort();
                }
            }
        });
        Self { last, done, start }
    }

    fn tick(&self) {
        self.last
            .store(millis(self.start.elapsed()), Ordering::Relaxed);
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

fn bounded<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    bounded_for(what, BOUND, f)
}

fn bounded_for<T: Send + 'static>(
    what: &str,
    bound: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    limit_memory();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(bound)
        .unwrap_or_else(|_| panic!("{what} did not finish within {bound:?}: a loop, or a panic"))
}

const NASTY: &[&str] = &[
    "日本語のホスト名が長い",
    "ssh: 接続がタイムアウトしました",
    "e\u{301}\u{301}\u{301}\u{301} combining",
    "zero\u{200b}width\u{200d}joiner\u{feff}",
    "\u{202e}reversed\u{202c} bidi \u{2066}isolate\u{2069}",
    "🦀🦀🦀 crab 🏳️‍🌈",
    "ＦＵＬＬＷＩＤＴＨ　ＳＰＡＣＥ",
    "",
    " ",
];

fn long_word() -> String {
    "日x".repeat(300)
}

fn poison(view: &mut ViewModel) {
    let long = long_word();
    for (i, m) in view.report.machines.iter_mut().enumerate() {
        let n = NASTY[i % NASTY.len()];
        m.name = format!("{n}{i}");
        m.reason = Some(format!("{n} {long} {n}"));
        m.target = Some(format!("{n}@{long}"));
        m.tags = vec![n.to_owned(), long.clone()];
        m.build_host = Some(n.to_owned());
        m.target_error = Some(n.to_owned());
        m.deployed_revision = Some(long.clone());
        m.commits_behind_unknown = Some(long.clone());
        m.failed_units = Some(vec![n.to_owned(), long.clone()]);
        m.system_state = Some(n.to_owned());
    }
    for e in &mut view.report.errors {
        e.reason = format!("{long} {}", NASTY[0]);
    }
}

#[derive(Clone, Copy, Debug)]
enum State {
    List,
    Detail,
    Help,
    Search,
    Command,
    Log,
    Message,
    Journal,
    JournalScrolled,
    JournalSentence,
    Vars,
    VarsScrolled,
    UnitJournal,
    UnitJournalScrolled,
    UnitJournalWaiting,
    Inputs,
    InputsScrolled,
    InputsFailed,
}

const STATES: [State; 18] = [
    State::List,
    State::Detail,
    State::Help,
    State::Search,
    State::Command,
    State::Log,
    State::Message,
    State::Journal,
    State::JournalScrolled,
    State::JournalSentence,
    State::Vars,
    State::VarsScrolled,
    State::UnitJournal,
    State::UnitJournalScrolled,
    State::UnitJournalWaiting,
    State::Inputs,
    State::InputsScrolled,
    State::InputsFailed,
];

/// Escape sequences and control characters, as a journal could carry them.
const CONTROLS: &str = "a\u{1b}[31mred\u{1b}]0;title\u{7}b\rc\td\u{8}\u{0}\u{7f}\u{9b}2J\ne";

/// The journal view over text that no sanitiser has seen.
fn journal(state: State) -> Option<JournalView> {
    let long = long_word();
    let state = match state {
        State::Journal | State::JournalScrolled => JournalState::Read(Journal::Lines {
            lines: NASTY
                .iter()
                .flat_map(|n| {
                    [
                        format!("{n} {long}"),
                        format!("{}{n} {n} {n}", " ".repeat(60)),
                    ]
                })
                .chain([CONTROLS.to_owned(), format!("    {CONTROLS}")])
                .collect(),
            cut: true,
            partial: true,
        }),
        State::JournalSentence => {
            JournalState::Failed(format!("{CONTROLS} {} {long}", NASTY.join("\n")))
        }
        _ => return None,
    };
    Some(JournalView {
        machine: format!("{}{CONTROLS}", NASTY[0]),
        unit: Some(format!("{CONTROLS}{}", long_word())),
        position: Some((1, 2)),
        state,
    })
}

/// The vars tab over names that no sanitiser has seen.
fn vars(state: State) -> Option<VarsView> {
    if !matches!(state, State::Vars | State::VarsScrolled) {
        return None;
    }
    let names: Vec<String> = NASTY
        .iter()
        .map(|n| format!("{n} {}", long_word()))
        .chain([CONTROLS.to_owned()])
        .collect();
    let rows = names
        .iter()
        .map(|name| VarRow {
            generator: name.clone(),
            status: VarStatus::Missing,
            shared: Some(true),
            wrong: Wrong {
                missing_secret: names.iter().cloned().collect(),
                invalid: true,
                ..Wrong::default()
            },
            only_in_check: true,
        })
        .collect();
    Some(VarsView {
        machine: format!("{}{CONTROLS}", NASTY[0]),
        state: VarsState::Read(VarsReport {
            rows,
            check_note: Some(CONTROLS.to_owned()),
            list_note: Some(long_word()),
            list_cut: false,
        }),
    })
}

/// `:journal`'s view over names, reasons and lines that no sanitiser has seen.
fn unit_journal(state: State) -> Option<UnitJournalView> {
    let waiting = matches!(state, State::UnitJournalWaiting);
    if !waiting && !matches!(state, State::UnitJournal | State::UnitJournalScrolled) {
        return None;
    }
    let long = long_word();
    let names: Vec<String> = NASTY
        .iter()
        .map(|n| format!("{n} {long}"))
        .chain([CONTROLS.to_owned()])
        .collect();
    let states = [
        HostState::Lines {
            partial: true,
            unread: usize::MAX,
        },
        HostState::Failed(format!("{CONTROLS} {long}")),
        HostState::Quiet,
        HostState::Mac,
        HostState::Waiting,
    ];
    let lines = names
        .iter()
        .enumerate()
        .flat_map(|(at, name)| {
            let text = |time: Option<&str>, text: Option<String>| MergedLine {
                machine: name.clone(),
                at,
                time: time.map(str::to_owned),
                text,
            };
            [
                text(None, None),
                text(Some(CONTROLS), Some(format!("{CONTROLS} {long}"))),
                text(None, Some(format!("{}{name}", " ".repeat(60)))),
                text(
                    Some("日本語の時刻が長い日本語の時刻が長い"),
                    Some(String::new()),
                ),
            ]
        })
        .collect();
    Some(UnitJournalView {
        unit: format!("{CONTROLS}{long}"),
        since: Since::parse("7d").unwrap(),
        hosts: names
            .iter()
            .zip(states.iter().cycle())
            .map(|(machine, state)| HostJournal {
                machine: machine.clone(),
                state: state.clone(),
            })
            .collect(),
        lines: Arc::new(if waiting { Vec::new() } else { lines }),
        asked: 1,
    })
}

/// The inputs view over names, sources and reasons that no sanitiser has seen.
fn inputs(state: State) -> Option<InputsView> {
    let nasty = || format!("{CONTROLS} {} {}", NASTY.join(""), long_word());
    let node = |modified, pinned| Input {
        name: nasty(),
        locked: Locked::Node {
            modified,
            source: nasty(),
            rev: nasty(),
            pinned,
        },
    };
    let follows = |target| Input {
        name: "日本".to_owned(),
        locked: Locked::Follows {
            path: nasty(),
            target,
        },
    };
    let state = match state {
        State::Inputs | State::InputsScrolled => InputsState::Read(InputsRead {
            inputs: Inputs {
                rows: vec![
                    node(None, false),
                    node(Some(i64::MAX), true),
                    node(Some(1), true),
                    follows(Target::Loops),
                    follows(Target::Nowhere),
                    Input {
                        name: String::new(),
                        locked: Locked::Missing,
                    },
                ],
                direct: usize::MAX,
                transitive: usize::MAX,
                oldest: Some(i64::MIN),
                unknown: usize::MAX,
            },
            now: i64::MAX,
        }),
        State::InputsFailed => InputsState::Failed(nasty()),
        _ => return None,
    };
    Some(InputsView { state })
}

fn ui_for(state: State) -> (Ui, bool) {
    let mut ui = Ui::default();
    let text = format!("{} {}", NASTY.join(""), long_word());
    let mut help = false;
    match state {
        State::List
        | State::Journal
        | State::JournalSentence
        | State::Vars
        | State::UnitJournal
        | State::UnitJournalWaiting
        | State::Inputs
        | State::InputsFailed => {}
        State::InputsScrolled => ui.input.inputs_scroll = usize::MAX,
        State::UnitJournalScrolled => {
            ui.input.unit_journal.asked = 1;
            ui.input.unit_journal.moved = -7;
        }
        State::Detail => ui.input.detail_open = true,
        State::Help => help = true,
        State::Search => {
            ui.input.prompt = Some(Prompt::Search {
                input: text,
                previous: String::new(),
                origin: None,
            });
        }
        State::Command => ui.input.prompt = Some(Prompt::Command { input: text }),
        State::Log => ui.input.log_open = true,
        State::Message => ui.input.message = Some(text),
        State::JournalScrolled => ui.input.journal_back = usize::MAX,
        State::VarsScrolled => ui.input.vars_scroll = usize::MAX,
    }
    (ui, help)
}

fn sizes() -> Vec<(u16, u16)> {
    let mut s = Vec::new();
    for w in 0..=20 {
        for h in 0..=10 {
            s.push((w, h));
        }
    }
    for w in (21..=200).step_by(7) {
        for h in [1, 2, 3, 10, 40] {
            s.push((w, h));
        }
    }
    s.push((200, 60));
    s
}

#[test]
fn wrap_takes_at_least_one_character_per_line() {
    let lines = bounded("wrap", || wrap("日本", 1));
    assert_eq!(lines, ["日", "本"]);
    let lines = bounded("wrap", || wrap("a日b", 2));
    assert_eq!(lines, ["a", "日", "b"]);
    assert_eq!(bounded("wrap", || wrap("ab", 1)), ["a", "b"]);
    assert_eq!(bounded("wrap", || wrap("", 1)), [""]);
    // Zero-width characters cost no cells but still move forward.
    let z = bounded("wrap", || wrap("\u{200b}\u{200b}日", 1));
    assert!(z.concat().contains('日'), "{z:?}");
}

#[tokio::test(start_paused = true)]
async fn every_view_at_every_size_draws_and_returns() {
    let shell = settled_demo().await;
    let mut view = shell.view();
    poison(&mut view);
    // The last row selected, so scrolling is exercised too.
    view.selected = Some(view.report.machines.len() - 1);
    let log: Vec<String> = NASTY
        .iter()
        .map(|n| format!("{n} {}", long_word()))
        .collect();
    let dog = Watchdog::new("rendering");
    bounded("rendering", move || {
        let km = Keymap::defaults();
        let mut frames = 0usize;
        for state in STATES {
            for (w, h) in sizes() {
                let (mut ui, help) = ui_for(state);
                let mut v = view.clone();
                v.help_open = help;
                v.journal = journal(state);
                v.vars = vars(state);
                v.unit_journal = unit_journal(state);
                v.inputs = inputs(state);
                // A spinner frame other than 0, so the pending glyphs are drawn too.
                ui.frame = u64::from(w) * 3;
                let _ = render(&v, &mut ui, &km, &log, w, h);
                dog.tick();
                frames += 1;
            }
        }
        frames
    });
}

#[tokio::test(start_paused = true)]
async fn a_mid_scan_view_with_spinners_draws_at_every_size() {
    let shell = common::started_demo();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut view = shell.view();
    poison(&mut view);
    let dog = Watchdog::new("rendering");
    bounded("rendering", move || {
        let km = Keymap::defaults();
        for (w, h) in sizes() {
            for detail in [false, true] {
                let mut ui = Ui::default();
                ui.input.detail_open = detail;
                let _ = render(&view, &mut ui, &km, &[], w, h);
                dog.tick();
            }
        }
    });
}

/// Review N2: `wrap` rescanned the rest of an unbroken word for every piece, so its cost
/// grew with the square of the word: 250 KB from a remote host froze the detail view for
/// about 28 s a frame. Linear now, and the detail view wraps at most
/// `ui::DETAIL_VALUE_CAP` bytes of any one value.
#[test]
fn a_megabyte_word_wraps_in_linear_time() {
    let word = "a".repeat(1_000_000);
    let lines = bounded_for(
        "wrap of 1 MB at width 1",
        Duration::from_secs(10),
        move || wrap(&word, 1).len(),
    );
    assert_eq!(lines, 1_000_000);
    let wide = "日".repeat(300_000);
    let lines = bounded_for(
        "wrap of 900 KB of wide text at width 13",
        Duration::from_secs(10),
        move || wrap(&wide, 13).len(),
    );
    assert_eq!(lines, 50_000, "six two-cell characters per 13-cell line");
}

#[tokio::test(start_paused = true)]
async fn a_megabyte_revision_draws_the_narrow_detail_quickly() {
    let shell = settled_demo().await;
    let mut view = shell.view();
    let huge = "a".repeat(1_000_000);
    for m in &mut view.report.machines {
        m.deployed_revision = Some(huge.clone());
        m.commits_behind_unknown = Some(huge.clone());
        m.reason = Some(huge.clone());
    }
    bounded_for(
        "drawing a 1 MB value at 13 columns",
        Duration::from_secs(5),
        move || {
            let km = Keymap::defaults();
            let mut ui = Ui::default();
            ui.input.detail_open = true;
            for _ in 0..3 {
                let _ = render(&view, &mut ui, &km, &[], 13, 20);
            }
        },
    );
}

/// Review N2: a value longer than `ui::DETAIL_VALUE_CAP` is cut (with `…`) before it is
/// wrapped, so the detail panel never lays out more than a few screens of one value.
#[tokio::test(start_paused = true)]
async fn a_long_detail_value_is_cut_to_the_cap() {
    let shell = settled_demo().await;
    let mut view = shell.view();
    view.selected = Some(0);
    view.report.machines[0].deployed_revision = Some("z".repeat(100_000));
    let km = Keymap::defaults();
    let mut ui = Ui::default();
    // Wide layout, a panel tall enough for the whole value if it were not cut.
    let frame = render(&view, &mut ui, &km, &[], 120, 4000);
    let zs: usize = frame.chars().filter(|c| *c == 'z').count();
    assert!(
        zs <= auspex_tui::ui::DETAIL_VALUE_CAP,
        "{zs} characters of the value drawn"
    );
    assert!(zs > 1000, "the start of it is still shown: {zs}");
    assert!(frame.contains("z…"), "and it says it was cut");
}

#[tokio::test(start_paused = true)]
async fn no_control_character_of_a_journal_is_drawn() {
    let shell = settled_demo().await;
    let view = shell.view();
    let km = Keymap::defaults();
    for state in [
        State::Journal,
        State::JournalScrolled,
        State::JournalSentence,
        State::Inputs,
        State::InputsFailed,
    ] {
        for (w, h) in [(40, 20), (120, 40), (200, 60)] {
            let (mut ui, _) = ui_for(state);
            let mut v = view.clone();
            v.journal = journal(state);
            v.inputs = inputs(state);
            let frame = render(&v, &mut ui, &km, &[], w, h);
            let drawn: Vec<char> = frame
                .chars()
                .filter(|c| c.is_control() && *c != '\n')
                .collect();
            assert!(drawn.is_empty(), "{state:?} {w}x{h}: {drawn:?}");
        }
    }
}

/// At 40 columns, with too little height for one badge a row, every label is still whole and
/// none has fallen off the bottom.
#[tokio::test(start_paused = true)]
async fn the_help_legend_cuts_no_label_at_40_columns() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    let mut view = shell.view();
    view.help_open = true;
    let help = render(&view, &mut ui, &km, &[], 40, 38);
    for label in [
        "checking",
        "evaluating",
        "in sync",
        "update pending",
        "cached",
        "failed units / alerts",
        "reboot needed",
        "not installed",
        "unreachable",
        "eval error",
        "frozen",
    ] {
        assert!(help.contains(label), "{label}: {help}");
    }
}

/// Narrow and short at once: the pairs that do not fit take two rows, and what no longer fits
/// falls off inside the frame.
#[tokio::test(start_paused = true)]
async fn the_help_keeps_its_border_at_30_by_35() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    let mut view = shell.view();
    view.help_open = true;
    let help = render(&view, &mut ui, &km, &[], 30, 35);
    // The status bar is below the pane, so the frame's bottom is not the screen's last row.
    assert!(
        help.lines().any(|l| l.starts_with('└') && l.ends_with('┘')),
        "{help}"
    );
    for label in ["checking", "update pending", "failed units / alerts"] {
        assert!(help.contains(label), "{label}: {help}");
    }
}
