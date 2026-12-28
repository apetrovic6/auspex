//! The journal view (`J`) on screen: the demo's failed unit at 40 and 120 columns, every state
//! in words, scrolling, closing and a remapped key.
//!
//! The expected frames are in `tests/fixtures/snapshots/`; set `AUSPEX_UPDATE_SNAPSHOTS=1`
//! to rewrite them after a deliberate change, and review the diff.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{JournalState, ViewModel};
use auspex_domain::journal::Journal;
use auspex_tui::keymap::Keymap;
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{expect_file, render, settled_demo, type_keys};

/// Lets the demo's scripted journal answer (time is paused).
async fn answered(shell: &Arc<Shell>) {
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_ne!(
        shell.view().journal.map(|j| j.state),
        Some(JournalState::Loading)
    );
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
    answered(&shell).await;
    let end = frame(&shell.view(), &mut ui, &km, 60, 10);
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
            "no journal entries for this unit",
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
            "Host key verification failed.",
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
