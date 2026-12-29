//! The history view (`H`) on screen: the demo at 40 and 120 columns, every state in words,
//! scrolling, closing and a remapped key.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{GenerationsState, TimelineState, ViewModel};
use auspex_domain::history::{Generations, Timeline};
use auspex_tui::keymap::Keymap;
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{render, settled_demo, type_keys};

fn frame(view: &ViewModel, ui: &mut Ui, km: &Keymap, width: u16, height: u16) -> String {
    render(view, ui, km, &[], width, height)
}

/// Lets the demo's scripted answers arrive (time is paused).
async fn answered(shell: &Arc<Shell>) {
    tokio::time::sleep(Duration::from_secs(1)).await;
    let history = shell.view().history.expect("open");
    assert!(matches!(history.timeline, TimelineState::Read(_)));
    assert!(matches!(history.generations, GenerationsState::Read(_)));
}

/// Everything the view says, scrolled through, as one run of words.
fn whole(view: &ViewModel, ui: &mut Ui, km: &Keymap, width: u16) -> String {
    let history = view.history.as_ref().expect("open");
    let _ = frame(view, ui, km, width, 24);
    auspex_tui::history::lines(history)
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(start_paused = true)]
async fn the_demo_shows_both_sections_and_scrolls_at_40_by_24() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nH");
    let loading = frame(&shell.view(), &mut ui, &km, 40, 24);
    assert!(loading.contains("loading…"), "{loading}");
    answered(&shell).await;
    let top = frame(&shell.view(), &mut ui, &km, 40, 24);
    assert!(top.contains("history: cerberus"), "{top}");
    assert!(top.contains("this computer"), "{top}");
    type_keys(&shell, &mut ui, &km, "G");
    let end = frame(&shell.view(), &mut ui, &km, 40, 24);
    assert!(end.contains("3 older not shown"), "{end}");
    assert_ne!(end, top);
    type_keys(&shell, &mut ui, &km, "gg");
    assert_eq!(frame(&shell.view(), &mut ui, &km, 40, 24), top);
    type_keys(&shell, &mut ui, &km, "j");
    assert_ne!(frame(&shell.view(), &mut ui, &km, 40, 24), top);

    let text = whole(&shell.view(), &mut ui, &km, 120);
    for want in [
        "✗ ",
        "FAILED",
        "TIMED OUT",
        "INTERRUPTED",
        "ok, 4m12s",
        "demo@laptop",
        "generation 42",
        "closure 2.5 GiB",
        "[current] [boot default]",
        "[booted]",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    // `q` closes the view; it does not quit from under it.
    type_keys(&shell, &mut ui, &km, "q");
    assert_eq!(shell.view().history, None);
    assert!(!shell.view().quit);
}

#[tokio::test(start_paused = true)]
async fn other_keys_do_nothing_behind_it_and_esc_closes() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nH");
    let selected = shell.view().selected;
    type_keys(&shell, &mut ui, &km, "fdRr:J/uUbsAXy");
    let view = shell.view();
    assert_eq!(view.selected, selected);
    assert!(view.confirm.is_none() && view.action.is_none() && view.journal.is_none());
    assert!(!ui.input.diff_open && !ui.input.runners_open && ui.input.prompt.is_none());
    assert!(view.history.is_some());
    type_keys(&shell, &mut ui, &km, "\u{1b}");
    assert_eq!(shell.view().history, None);
}

#[tokio::test(start_paused = true)]
async fn a_remapped_key_opens_and_the_default_no_longer_does() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let overrides = BTreeMap::from([("history".to_owned(), vec!["x".to_owned()])]);
    let km = Keymap::with_overrides(&overrides, &mut Vec::new()).unwrap();
    type_keys(&shell, &mut ui, &km, "/cerberus\nH");
    assert_eq!(shell.view().history, None);
    type_keys(&shell, &mut ui, &km, "x");
    assert!(shell.view().history.is_some());
}

#[tokio::test(start_paused = true)]
async fn every_state_has_its_own_words() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nH");
    let mut view = shell.view();
    let empty = Generations {
        list: Vec::new(),
        older: 0,
        profile: None,
        current: None,
        booted: None,
        now: None,
        clock_ahead: Some(3600),
    };
    let nothing = Timeline {
        entries: Vec::new(),
        older: false,
    };
    let states = [
        (GenerationsState::Loading, "loading…"),
        (GenerationsState::NotProbed, "not probed yet"),
        (
            GenerationsState::Unreachable("no route".to_owned()),
            "unreachable:\nno route",
        ),
        (
            GenerationsState::ProbeFailed("odd".to_owned()),
            "the probe failed on this machine:\nodd",
        ),
        (
            GenerationsState::Failed("torn".to_owned()),
            "could not read them:\ntorn",
        ),
        (GenerationsState::Read(empty), "no generations"),
    ];
    for (state, words) in states {
        view.history.as_mut().unwrap().generations = state;
        let text = whole(&view, &mut ui, &km, 40);
        assert!(text.contains(words), "{words}: {text}");
    }
    assert!(whole(&view, &mut ui, &km, 40).contains("clock is 1h00m ahead of this one"));
    for (state, words) in [
        (TimelineState::Read(nothing), "nothing logged yet"),
        (
            TimelineState::Failed("busy".to_owned()),
            "could not read the log:\nbusy",
        ),
    ] {
        view.history.as_mut().unwrap().timeline = state;
        let text = whole(&view, &mut ui, &km, 40);
        assert!(text.contains(words), "{words}: {text}");
    }
}
