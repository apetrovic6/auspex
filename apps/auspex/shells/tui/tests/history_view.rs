//! The history view (`H`) on screen: the demo at 40 and 120 columns, every state in words,
//! scrolling, closing and a remapped key.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{GenerationsState, TimelineState, ViewModel};
use auspex_domain::history::{Ended, Entry, Generations, Kind, SystemGeneration, Timeline};
use auspex_domain::observe::StorePath;
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{press, render, settled_demo, type_keys};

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
    type_keys(&shell, &mut ui, &km, "fdRr:/uUbsAXy");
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
        (
            GenerationsState::Loading,
            "waiting for ssh (approve the key if asked)",
        ),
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

/// The demo's view of cerberus, answered.
async fn opened() -> (Arc<Shell>, Ui, Keymap, ViewModel) {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "/cerberus\nH");
    answered(&shell).await;
    let view = shell.view();
    (shell, ui, km, view)
}

fn store(n: u64) -> StorePath {
    StorePath::new(format!(
        "/nix/store/0123456789abcdfghijklmnpqrsvwxy{}-system-{n}",
        n % 10
    ))
    .unwrap()
}

/// Generation `number` holding the store path of `path`.
fn generation(number: u64, path: u64) -> SystemGeneration {
    SystemGeneration {
        number,
        made: Some(0),
        store: Some(store(path)),
        version: None,
        revision: None,
        kernel: None,
        initrd: None,
        present: true,
    }
}

fn failed_deploy(system: Option<u64>) -> Entry {
    Entry {
        kind: Kind::Deploy,
        started: 0,
        finished: Some(1),
        result: Some(Ended::Failed),
        who: "w".to_owned(),
        host: "h".to_owned(),
        commit: None,
        dirty: None,
        system: system.map(store),
        closure_bytes: None,
    }
}

/// The view's text with `entries` and `generations` in place of the demo's.
fn said(view: &mut ViewModel, darwin: bool, entries: Vec<Entry>, g: Generations) -> String {
    let history = view.history.as_mut().unwrap();
    history.darwin = darwin;
    history.timeline = TimelineState::Read(Timeline {
        entries,
        older: false,
    });
    history.generations = GenerationsState::Read(g);
    auspex_tui::history::lines(history)
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn generations(list: Vec<SystemGeneration>, profile: u64, running: u64) -> Generations {
    Generations {
        list,
        older: 0,
        profile: Some(profile),
        current: Some(store(running)),
        booted: Some(store(running)),
        now: None,
        clock_ahead: None,
    }
}

#[tokio::test(start_paused = true)]
async fn a_shared_store_path_is_named_in_full_and_marked_where_the_profile_points() {
    let (_shell, _, _, mut view) = opened().await;
    let list = vec![generation(60, 1), generation(59, 2), generation(58, 1)];
    let text = said(
        &mut view,
        false,
        vec![failed_deploy(Some(1))],
        generations(list, 60, 1),
    );
    assert!(text.contains("generations 60, 58"), "{text}");
    assert_eq!(text.matches("[current]").count(), 1, "{text}");
    assert_eq!(text.matches("[booted]").count(), 1, "{text}");
    assert!(
        text.contains("system-1 [current] [booted] [boot default]"),
        "{text}"
    );
    assert!(
        text.contains("failed, but the machine runs the new system"),
        "{text}"
    );
    let text = said(
        &mut view,
        false,
        vec![failed_deploy(None)],
        generations(vec![generation(60, 1)], 60, 1),
    );
    assert!(!text.contains("but the machine runs"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn what_runs_or_boots_but_is_not_listed_is_named() {
    let (_shell, _, _, mut view) = opened().await;
    let g = generations(vec![generation(3000, 1)], 3, 7);
    let text = said(&mut view, false, Vec::new(), g.clone());
    for want in [
        "current: system-7 (not listed)",
        "booted: system-7 (not listed)",
        "system profile: generation 3 (not listed)",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    // A Mac has no boot default to name, listed or not.
    let text = said(&mut view, true, Vec::new(), g);
    assert!(
        !text.contains("boot default") && !text.contains("system profile"),
        "{text}"
    );
    let g = generations(vec![generation(3, 7)], 3, 7);
    let text = said(&mut view, true, Vec::new(), g);
    assert!(text.contains("[current]"), "{text}");
    assert!(
        !text.contains("boot default") && !text.contains("system profile"),
        "{text}"
    );
    assert!(!text.contains("not listed"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn the_indentation_reaches_the_screen_and_tab_jumps_between_the_sections() {
    let (shell, mut ui, km, view) = opened().await;
    let top = frame(&view, &mut ui, &km, 40, 24);
    assert!(top.contains("tab section"), "{top}");
    // The second line of a row, under its date.
    assert!(top.contains("│    demo@laptop"), "{top}");
    type_keys(&shell, &mut ui, &km, "\t");
    let second = frame(&shell.view(), &mut ui, &km, 40, 24);
    assert!(second.contains("generations on the machine"), "{second}");
    // A generation's number, right-aligned.
    // The cursor is on the newest.
    assert!(second.contains("│›  42  "), "{second}");
    type_keys(&shell, &mut ui, &km, "\t");
    assert_eq!(frame(&shell.view(), &mut ui, &km, 40, 24), top);
}

#[tokio::test(start_paused = true)]
async fn ctrl_c_over_the_view_quits() {
    let (shell, mut ui, km, _) = opened().await;
    press(&shell, &mut ui, &km, Key::ctrl('c'));
    assert!(shell.view().quit);
}

#[tokio::test(start_paused = true)]
async fn tab_finds_the_generations_where_the_heading_is_wrapped() {
    let (shell, mut ui, km, view) = opened().await;
    let top = frame(&view, &mut ui, &km, 24, 24);
    assert!(!top.contains("generations on"), "{top}");
    type_keys(&shell, &mut ui, &km, "\t");
    let second = frame(&shell.view(), &mut ui, &km, 24, 24);
    assert!(second.contains("generations on"), "{second}");
    // To the section, not only far enough to show the cursor: what follows it is there too.
    assert!(second.contains("older not shown"), "{second}");
}
