//! The restart preview on screen: asked for from the update dialog with Tab, on the demo (which
//! runs nothing), its scrolling at 80x24, and the keys it takes.

mod common;

use std::time::Duration;

use auspex_core::{ConfirmKind, Event, PreviewView};
use auspex_domain::restarts::{Change, DryRun};
use auspex_tui::input::{Input, Screen};
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::ui::Ui;
use common::{elapse, expect_file, render, settled_demo, type_keys_seen};
use crossterm::event::KeyCode;

#[tokio::test(start_paused = true)]
async fn tab_in_the_update_dialog_leads_to_the_demos_preview() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys_seen(&shell, &mut ui, &km, "A");
    type_keys_seen(&shell, &mut ui, &km, "y/luna\nu");
    while shell.view().confirm.as_ref().map(|c| c.kind) == Some(ConfirmKind::Checking) {
        shell.changed().await;
    }
    let frame = render(&shell.view(), &mut ui, &km, &[], 80, 24);
    assert!(frame.contains("Tab previews"), "{frame}");

    // The question has been read.
    elapse(Duration::from_secs(1));
    type_keys_seen(&shell, &mut ui, &km, "\t");
    let frame = render(&shell.view(), &mut ui, &km, &[], 80, 24);
    assert!(frame.contains("copies it to luna"), "{frame}");
    expect_file("snapshots", "restarts_question_80.txt", &frame);

    elapse(Duration::from_secs(1));
    type_keys_seen(&shell, &mut ui, &km, "y");
    while shell.view().preview.is_none() {
        shell.changed().await;
    }
    let frame = render(&shell.view(), &mut ui, &km, &[], 80, 24);
    assert!(frame.contains("! sshd.service  (your way in)"), "{frame}");
    expect_file("snapshots", "restarts_80.txt", &frame);
    elapse(Duration::from_secs(1));
    type_keys_seen(&shell, &mut ui, &km, "q");
    assert!(shell.view().preview.is_none());
    assert!(!shell.view().quit);
}

#[tokio::test(start_paused = true)]
async fn a_hundred_units_scroll_at_80_by_24() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    let units = (0..100).map(|i| format!("unit-{i:03}.service")).collect();
    let run = DryRun {
        groups: vec![(Change::Restart, units)],
        ..DryRun::default()
    };
    let mut view = shell.view();
    view.preview = Some(PreviewView {
        machine: "luna".to_owned(),
        system: "0a1b2c3d nixos-system-luna".to_owned(),
        lines: run.lines(),
    });
    let top = render(&view, &mut ui, &km, &[], 80, 24);
    assert!(top.contains("would restart (100)"), "{top}");
    assert!(
        top.contains("unit-000") && !top.contains("unit-099"),
        "{top}"
    );
    assert!(top.contains("u update  q/esc close"), "{top}");
    ui.input.preview_scroll = usize::MAX;
    let bottom = render(&view, &mut ui, &km, &[], 80, 24);
    assert!(bottom.contains("unit-099"), "{bottom}");
    assert!(bottom.contains("not listed: user units"), "{bottom}");
}

const fn screen(confirm: Option<ConfirmKind>) -> Screen {
    Screen {
        help_open: false,
        journal: None,
        history: false,
        vars: false,
        inspector: false,
        preview: false,
        panel: false,
        page: 20,
        matches: 0,
        listing_for: None,
        rows: 18,
        act: true,
        confirm,
    }
}

#[test]
fn the_preview_takes_the_keys_and_tab_is_free_in_a_typed_confirmation() {
    let km = Keymap::defaults();
    let mut input = Input::default();
    let base = screen(None);
    let mut feed = |screen, key| {
        input
            .key(key, screen, &km, "")
            .iter()
            .map(|e| format!("{e:?}"))
            .collect::<Vec<_>>()
    };
    let ev = |events: &[Event]| events.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>();
    for kind in [ConfirmKind::Update, ConfirmKind::UpdateTyped] {
        let screen = Screen {
            confirm: Some(kind),
            ..base
        };
        assert_eq!(
            feed(screen, Key::plain(KeyCode::Tab)),
            ev(&[Event::PreviewAsked])
        );
    }
    let open = Screen {
        preview: true,
        inspector: true,
        ..base
    };
    for (key, events) in [
        (Key::char('q'), vec![Event::PreviewClosed]),
        (Key::plain(KeyCode::Esc), vec![Event::PreviewClosed]),
        (
            Key::char('u'),
            vec![Event::UpdatePreviewed {
                machine: String::new(),
            }],
        ),
        (Key::char('j'), Vec::<Event>::new()),
        (Key::char('X'), vec![]),
        (Key::char('b'), vec![]),
    ] {
        assert_eq!(feed(open, key), ev(&events), "{key:?}");
    }
}

#[test]
fn a_new_preview_starts_at_its_top() {
    let km = Keymap::defaults();
    let mut input = Input {
        preview_scroll: 7,
        ..Input::default()
    };
    input.key(
        Key::plain(KeyCode::Tab),
        screen(Some(ConfirmKind::Update)),
        &km,
        "",
    );
    assert_eq!(input.preview_scroll, 0);
}

#[tokio::test(start_paused = true)]
async fn a_preview_that_just_opened_or_opens_over_a_prompt_takes_no_key() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    let mut view = shell.view();
    view.preview = Some(PreviewView {
        machine: "luna".to_owned(),
        system: "0a1b2c3d nixos-system-luna".to_owned(),
        lines: DryRun::default().lines(),
    });
    let now = std::time::Instant::now();
    render(&view, &mut ui, &km, &[], 80, 24);
    let since = std::time::Duration::ZERO;
    assert_eq!(ui.key(Key::char('u'), &view, since, &km, now).len(), 0);
    let later = now + Duration::from_secs(5);
    assert_eq!(ui.key(Key::char('u'), &view, since, &km, later).len(), 1);

    // Over a half-typed search it is not drawn, and the keys stay the search's.
    let mut ui = Ui::default();
    let none = shell.view();
    ui.key(Key::char('/'), &none, since, &km, now);
    let frame = render(&view, &mut ui, &km, &[], 80, 24);
    assert!(!frame.contains("would restart: luna"), "{frame}");
    let events = ui.key(Key::char('u'), &view, since, &km, later);
    assert!(
        events.iter().all(|e| matches!(e, Event::Search(_))),
        "{events:?}"
    );
}
