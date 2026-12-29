//! The journal view (`J`) on screen: the demo's failed unit at 40 and 120 columns, every state
//! in words, scrolling, closing and a remapped key.
//!
//! The expected frames are in `tests/fixtures/snapshots/`; set `AUSPEX_UPDATE_SNAPSHOTS=1`
//! to rewrite them after a deliberate change, and review the diff.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{JournalState, Mode, ViewModel};
use auspex_domain::journal::{JOURNAL_LINES, Journal};
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{expect_file, now, press, render, settled_demo, type_keys};

/// Lets the demo's scripted journal answer (time is paused).
async fn answered(shell: &Arc<Shell>) {
    tokio::time::sleep(Duration::from_secs(1)).await;
    let state = shell.view().journal.map(|j| j.state);
    assert!(matches!(state, Some(JournalState::Read(_))), "{state:?}");
}

fn frame(view: &ViewModel, ui: &mut Ui, km: &Keymap, width: u16, height: u16) -> String {
    render(view, ui, km, &[], width, height)
}

#[tokio::test(start_paused = true)]
async fn the_demos_failed_unit_at_both_widths() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nJ");
    let loading = frame(&shell.view(), &mut ui, &km, 120, 30);
    assert!(loading.contains("loading…"), "{loading}");
    answered(&shell).await;
    for (width, height, file) in [(120, 30, "journal_120.txt"), (40, 30, "journal_40.txt")] {
        let got = frame(&shell.view(), &mut ui, &km, width, height);
        assert!(got.contains("journal: cerberus"), "{got}");
        assert!(got.contains("exit-code"), "{got}");
        expect_file("snapshots", file, &got);
    }

    // `q` closes the view; it does not quit from under it.
    type_keys(&shell, &mut ui, &km, "q");
    assert_eq!(shell.view().journal, None);
    assert!(!shell.view().quit);
}

#[tokio::test(start_paused = true)]
async fn esc_closes_and_other_keys_do_nothing_behind_it() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nJ");
    let selected = shell.view().selected;
    type_keys(&shell, &mut ui, &km, "jfdRr:");
    // Nor do the act-mode keys, the one that turns it on included.
    type_keys(&shell, &mut ui, &km, "uUbsAXy");
    let view = shell.view();
    assert_eq!(view.mode, Mode::Observe);
    assert!(view.confirm.is_none() && view.action.is_none());
    assert_eq!(shell.view().selected, selected);
    assert!(shell.view().journal.is_some());
    assert!(!ui.input.diff_open && !ui.input.runners_open && ui.input.prompt.is_none());
    type_keys(&shell, &mut ui, &km, "\u{1b}");
    assert_eq!(shell.view().journal, None);
}

#[tokio::test(start_paused = true)]
async fn it_starts_at_the_newest_and_scrolls() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nJ");
    // "loading…" is a sentence, read from its top: the keys must turn round once lines are in.
    let loading = frame(&shell.view(), &mut ui, &km, 60, 10);
    assert!(loading.contains("loading…"), "{loading}");
    answered(&shell).await;
    let end = frame(&shell.view(), &mut ui, &km, 60, 10);
    type_keys(&shell, &mut ui, &km, "k");
    assert_ne!(frame(&shell.view(), &mut ui, &km, 60, 10), end);
    type_keys(&shell, &mut ui, &km, "j");
    assert_eq!(frame(&shell.view(), &mut ui, &km, 60, 10), end);
    assert!(
        end.contains("exit-code") && !end.contains("Forgejo Actions runner."),
        "{end}"
    );
    type_keys(&shell, &mut ui, &km, "gg");
    let top = frame(&shell.view(), &mut ui, &km, 60, 10);
    assert!(
        top.contains("Forgejo Actions runner.") && !top.contains("exit-code"),
        "{top}"
    );
    type_keys(&shell, &mut ui, &km, "j");
    assert_ne!(frame(&shell.view(), &mut ui, &km, 60, 10), top);
    type_keys(&shell, &mut ui, &km, "k");
    assert_eq!(frame(&shell.view(), &mut ui, &km, 60, 10), top);
    type_keys(&shell, &mut ui, &km, "G");
    assert_eq!(frame(&shell.view(), &mut ui, &km, 60, 10), end);
}

#[tokio::test(start_paused = true)]
async fn a_remapped_key_opens_and_the_default_no_longer_does() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let overrides = BTreeMap::from([("journal".to_owned(), vec!["x".to_owned()])]);
    let km = Keymap::with_overrides(&overrides, &mut Vec::new()).unwrap();
    type_keys(&shell, &mut ui, &km, "/cerberus\nJ");
    assert_eq!(shell.view().journal, None);
    type_keys(&shell, &mut ui, &km, "x");
    let mut view = shell.view();
    assert!(view.journal.is_some());
    // The footer names the key that is bound, and only when there is a next unit.
    let alone = frame(&view, &mut ui, &km, 120, 30);
    assert!(!alone.contains("x next"), "{alone}");
    view.journal.as_mut().unwrap().position = Some((1, 2));
    let two = frame(&view, &mut ui, &km, 120, 30);
    assert!(two.contains("x next") && two.contains("(1/2)"), "{two}");
}

#[tokio::test(start_paused = true)]
async fn every_state_has_its_own_words() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nJ");
    let mut view = shell.view();
    let states = [
        (JournalState::Loading, "loading…"),
        (
            JournalState::Read(Journal::Lines {
                lines: vec!["    an entry".to_owned()],
                cut: true,
                partial: true,
            }),
            "    an entry",
        ),
        (
            JournalState::Read(Journal::Empty),
            "no journal lines for this unit",
        ),
        (JournalState::Read(Journal::Denied), "permission:"),
        (
            JournalState::Failed("journal query exited 1".to_owned()),
            "could not read the journal:",
        ),
        (JournalState::NoFailedUnit, "no failed unit on this machine"),
        (JournalState::UnitsUnknown, "could not read the failed-unit"),
        (JournalState::NotProbed, "not probed yet"),
        (
            JournalState::Unreachable("Host key verification failed.".to_owned()),
            "the probe did not reach this machine",
        ),
        (
            JournalState::ProbeFailed("the output was cut short".to_owned()),
            "the probe failed on this machine",
        ),
        (JournalState::Mac, "a Mac has no systemd"),
        (
            JournalState::Refused("the unit name starts with `-`".to_owned()),
            "may not be sent to a shell",
        ),
    ];
    for (state, needle) in states {
        view.journal.as_mut().unwrap().state = state;
        let got = frame(&view, &mut ui, &km, 120, 30);
        assert!(got.contains(needle), "{needle}\n{got}");
    }
    // The reason itself is there too, not only its heading.
    for (state, why) in [
        (JournalState::Failed("exited 1".to_owned()), "exited 1"),
        (
            JournalState::Unreachable("Host key verification failed.".to_owned()),
            "Host key verification failed.",
        ),
        (
            JournalState::Refused("it starts with `-`".to_owned()),
            "it starts with `-`",
        ),
    ] {
        view.journal.as_mut().unwrap().state = state;
        let got = frame(&view, &mut ui, &km, 120, 30);
        assert!(got.contains(why), "{why}\n{got}");
    }
    // A state whose words are wider than the pane wraps instead of being cut.
    view.journal.as_mut().unwrap().state = JournalState::Read(Journal::Denied);
    let narrow = frame(&view, &mut ui, &km, 40, 30);
    assert!(narrow.contains("systemd-journal"), "{narrow}");
    view.journal.as_mut().unwrap().state = JournalState::Read(Journal::Lines {
        lines: vec!["x".to_owned()],
        cut: true,
        partial: true,
    });
    let got = frame(&view, &mut ui, &km, 120, 30);
    assert!(got.contains("cut: only the newest"), "{got}");
    assert!(got.contains("does not see every message"), "{got}");
}

const fn read(lines: Vec<String>, cut: bool, partial: bool) -> JournalState {
    JournalState::Read(Journal::Lines {
        lines,
        cut,
        partial,
    })
}

/// The demo's view of cerberus, answered, for a test to put another state into.
async fn opened() -> (Arc<Shell>, Ui, Keymap, ViewModel) {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nJ");
    answered(&shell).await;
    let view = shell.view();
    (shell, ui, km, view)
}

/// What is inside the journal's frame, row by row.
fn inside(frame: &str) -> Vec<String> {
    let rows: Vec<Vec<char>> = frame.lines().map(|l| l.chars().collect()).collect();
    let top = rows
        .iter()
        .position(|r| r.iter().collect::<String>().contains("journal: "))
        .expect("the frame");
    rows[top + 1..]
        .iter()
        .take_while(|r| r.get(1) == Some(&'│'))
        .map(|r| r[2..r.len() - 2].iter().collect())
        .collect()
}

/// A message whose second line is made to look like an entry of systemd's: the indent is all
/// that says it is not, and no width may lose it.
#[tokio::test(start_paused = true)]
async fn text_inside_a_message_cannot_pass_for_a_new_entry() {
    let (_shell, mut ui, km, mut view) = opened().await;
    let forged = "2026-11-02T09:52:11+0000 cerberus systemd[1]: Forged entry that is long \
                  enough to wrap over the pane";
    view.journal.as_mut().unwrap().state = read(
        vec![
            "2026-11-02T09:52:10+0000 cerberus evil[1]: hello".to_owned(),
            format!("{}{forged}", " ".repeat(57)),
        ],
        false,
        false,
    );
    for width in [120, 40] {
        let got = frame(&view, &mut ui, &km, width, 30);
        let rows: Vec<String> = inside(&got)
            .into_iter()
            .filter(|r| !r.trim().is_empty())
            .collect();
        let at_the_edge: Vec<&String> = rows
            .iter()
            .filter(|r| !r.starts_with(' ') && !r.starts_with('↪'))
            .collect();
        assert_eq!(at_the_edge.len(), 1, "{got}");
        assert!(at_the_edge[0].starts_with("2026-11-02T09:52:10"), "{got}");
        let second = rows
            .iter()
            .find(|r| r.contains("2026-11-02T09:52:11") || r.contains("  2026-11"))
            .expect("the second line is shown");
        assert!(second.starts_with("    "), "{got}");
        assert!(rows.iter().any(|r| r.starts_with('↪')), "{got}");
    }
}

#[tokio::test(start_paused = true)]
async fn cut_and_partial_are_in_the_frame_wherever_it_is_scrolled() {
    let (shell, mut ui, km, mut view) = opened().await;
    let lines = (0..100).map(|i| format!("line {i}")).collect();
    view.journal.as_mut().unwrap().state = read(lines, true, true);
    for (width, said) in [
        (120, "[partial: not all messages · cut: not all lines]"),
        (40, "[partial · cut]"),
    ] {
        type_keys(&shell, &mut ui, &km, "G");
        let end = frame(&view, &mut ui, &km, width, 30);
        assert!(end.contains("line 99") && end.contains(said), "{end}");
        type_keys(&shell, &mut ui, &km, "gg");
        let top = frame(&view, &mut ui, &km, width, 30);
        assert!(!top.contains("line 99") && top.contains(said), "{top}");
    }
    for (cut, partial, said) in [(true, false, "[cut]"), (false, true, "[partial]")] {
        view.journal.as_mut().unwrap().state = read(vec!["x".to_owned()], cut, partial);
        let one = frame(&view, &mut ui, &km, 40, 30);
        // The unit still shows beside the flag.
        assert!(
            one.contains(said) && one.contains("cerberus forgejo"),
            "{one}"
        );
    }
    view.journal.as_mut().unwrap().state = read(vec!["x".to_owned()], false, false);
    let whole = frame(&view, &mut ui, &km, 120, 30);
    assert!(!whole.contains('['), "{whole}");
}

/// journalctl drops entries past the newest 200 itself, so a full answer says there may be more.
#[tokio::test(start_paused = true)]
async fn a_full_answer_says_there_may_be_older_lines() {
    let (shell, mut ui, km, mut view) = opened().await;
    for (count, said) in [(JOURNAL_LINES - 1, false), (JOURNAL_LINES, true)] {
        let lines = (0..count).map(|i| format!("line {i}")).collect();
        view.journal.as_mut().unwrap().state = read(lines, false, false);
        type_keys(&shell, &mut ui, &km, "gg");
        let top = frame(&view, &mut ui, &km, 120, 30);
        assert_eq!(top.contains("there may be older ones"), said, "{top}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_short_terminal_scrolls_a_sentence_from_its_top() {
    let (_shell, mut ui, km, mut view) = opened().await;
    view.journal.as_mut().unwrap().state = JournalState::Read(Journal::Denied);
    // Keys against this view, which the shell itself does not have.
    let keys = |ui: &mut Ui, keys: &[Key]| {
        for key in keys {
            let events = ui.key(*key, &view, Duration::from_secs(3600), &km, now());
            assert!(events.is_empty(), "{events:?}");
        }
    };
    let top = frame(&view, &mut ui, &km, 40, 8);
    assert!(
        top.contains("permission:") && !top.contains("group"),
        "{top}"
    );
    let (g, end) = (Key::char('g'), Key::char('G'));
    for (down, up) in [
        (vec![Key::char('j')], vec![Key::char('k')]),
        (vec![end], vec![g, g]),
        (vec![Key::ctrl('d')], vec![Key::ctrl('u')]),
    ] {
        keys(&mut ui, &down);
        assert_ne!(frame(&view, &mut ui, &km, 40, 8), top, "{down:?}");
        keys(&mut ui, &up);
        assert_eq!(frame(&view, &mut ui, &km, 40, 8), top, "{up:?}");
    }
    keys(&mut ui, &[end]);
    let bottom = frame(&view, &mut ui, &km, 40, 8);
    assert!(bottom.contains("group"), "{bottom}");
}

#[tokio::test(start_paused = true)]
async fn half_pages_move_and_the_next_unit_starts_at_the_newest_again() {
    let (shell, mut ui, km, _) = opened().await;
    let end = frame(&shell.view(), &mut ui, &km, 60, 10);
    press(&shell, &mut ui, &km, Key::ctrl('u'));
    assert_ne!(frame(&shell.view(), &mut ui, &km, 60, 10), end);
    press(&shell, &mut ui, &km, Key::ctrl('d'));
    assert_eq!(frame(&shell.view(), &mut ui, &km, 60, 10), end);

    type_keys(&shell, &mut ui, &km, "gg");
    frame(&shell.view(), &mut ui, &km, 60, 10);
    type_keys(&shell, &mut ui, &km, "J");
    answered(&shell).await;
    assert_eq!(frame(&shell.view(), &mut ui, &km, 60, 10), end);
}

/// Keys can come faster than frames: what a key does follows the view, not the last one drawn.
#[tokio::test(start_paused = true)]
async fn a_key_before_the_next_frame_scrolls_the_right_way() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nJ");
    frame(&shell.view(), &mut ui, &km, 60, 10);
    answered(&shell).await;
    type_keys(&shell, &mut ui, &km, "k");
    assert_eq!(ui.input.journal_back, 1);
}

#[tokio::test(start_paused = true)]
async fn ctrl_c_quits_from_the_view() {
    let (shell, mut ui, km, _) = opened().await;
    press(&shell, &mut ui, &km, Key::ctrl('c'));
    assert!(shell.view().quit);
}
