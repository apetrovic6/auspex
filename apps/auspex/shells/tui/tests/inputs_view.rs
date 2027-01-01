//! `:inputs` through the real shell and keys, over the demo: the view at three widths, `r`,
//! scrolling and closing.
//!
//! The expected frames are in `tests/fixtures/snapshots/`; set `AUSPEX_UPDATE_SNAPSHOTS=1`
//! to rewrite them after a deliberate change, and review the diff.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{InputsRead, InputsState, InputsView, Mode};
use auspex_domain::inputs::parse_lock;
use auspex_tui::inputs::{Kind, lines, title};
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::shell::Shell;
use auspex_tui::ui::{Ui, wrap};
use common::{expect_file, press, render, settled_demo, type_keys};

/// The demo answers 200 ms after it is asked.
async fn pass() {
    tokio::time::sleep(Duration::from_millis(250)).await;
}

async fn opened() -> (Arc<Shell>, Ui, Keymap) {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, ":inputs\n");
    (shell, ui, km)
}

fn state(shell: &Arc<Shell>) -> Option<InputsState> {
    shell.view().inputs.map(|v| v.state)
}

#[tokio::test(start_paused = true)]
async fn the_view_at_three_widths() {
    let (shell, mut ui, km) = opened().await;
    assert_eq!(shell.view().mode, Mode::Observe);
    assert_eq!(state(&shell), Some(InputsState::Loading));
    pass().await;
    for (width, file) in [
        (120, "inputs_120.txt"),
        (80, "inputs_80.txt"),
        (40, "inputs_40.txt"),
    ] {
        let got = render(&shell.view(), &mut ui, &km, &[], width, 30);
        assert!(got.contains("flake inputs: 6"), "{got}");
        assert!(got.contains("pinned"), "{got}");
        expect_file("snapshots", file, &got);
    }
}

#[tokio::test(start_paused = true)]
async fn it_scrolls_r_reads_again_and_q_and_esc_close() {
    let (shell, mut ui, km) = opened().await;
    pass().await;
    let top = render(&shell.view(), &mut ui, &km, &[], 40, 10);
    type_keys(&shell, &mut ui, &km, "G");
    let bottom = render(&shell.view(), &mut ui, &km, &[], 40, 10);
    assert_ne!(top, bottom);
    assert!(bottom.contains("transitive"), "{bottom}");
    // Keys that act on the list do nothing behind it.
    let selected = shell.view().selected;
    type_keys(&shell, &mut ui, &km, "jfdRAuJH:/v");
    let view = shell.view();
    assert_eq!(view.selected, selected);
    assert!(view.confirm.is_none() && view.journal.is_none() && view.vars.is_none());
    assert!(!ui.input.diff_open && ui.input.prompt.is_none());
    type_keys(&shell, &mut ui, &km, "r");
    assert_eq!(state(&shell), Some(InputsState::Loading));
    assert_eq!(ui.input.inputs_scroll, 0);
    pass().await;
    assert!(matches!(state(&shell), Some(InputsState::Read(_))));
    type_keys(&shell, &mut ui, &km, "q");
    assert_eq!(state(&shell), None);
    assert!(!shell.view().quit);
    // Closed while it reads: the answer has nowhere to go.
    type_keys(&shell, &mut ui, &km, ":inputs\n\u{1b}");
    pass().await;
    assert_eq!(state(&shell), None);
}

#[tokio::test(start_paused = true)]
async fn esc_closes_when_it_is_no_longer_a_quit_key() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let overrides = BTreeMap::from([("quit".to_owned(), vec!["q".to_owned()])]);
    let km = Keymap::with_overrides(&overrides, &mut Vec::new()).unwrap();
    type_keys(&shell, &mut ui, &km, ":inputs\n\u{1b}");
    assert_eq!(state(&shell), None);
}

#[tokio::test(start_paused = true)]
async fn ctrl_c_quits_from_the_view() {
    let (shell, mut ui, km) = opened().await;
    press(&shell, &mut ui, &km, Key::ctrl('c'));
    assert!(shell.view().quit);
}

/// What the demo's lock does not show: a future date, `follows` that go nowhere or round, and
/// titles without a known or a believable age.
#[test]
fn future_dates_and_odd_follows_are_said() {
    let view = |lock: &str, now| InputsView {
        state: InputsState::Read(InputsRead {
            inputs: parse_lock(lock.as_bytes(), &|| false).unwrap(),
            now,
        }),
    };
    let odd = view(
        r#"{"version": 7, "root": "r", "nodes": {
            "r": {"inputs": {"soon": "s", "gone": ["no"], "round": ["round"], "none": []}},
            "s": {"locked": {"type": "path", "path": "/s", "lastModified": 2000000}}
        }}"#,
        1_000_000,
    );
    assert_eq!(title(&odd), "flake inputs: 4 · oldest in the future");
    let said = lines(&odd, 120, wrap);
    for (kind, words) in [
        (Kind::Trouble, "in the future 1970-01-24"),
        (Kind::Trouble, "follows no (leads nowhere)"),
        (Kind::Trouble, "follows round (goes round)"),
        (Kind::Note, "follows the flake itself"),
    ] {
        assert!(
            said.iter().any(|(k, l)| *k == kind && l.contains(words)),
            "{words}: {said:?}"
        );
    }
    let unknown = view(
        r#"{"version": 7, "root": "r", "nodes": {"r": {"inputs": {"a": "gone"}}}}"#,
        1,
    );
    assert_eq!(title(&unknown), "flake inputs: 1 · oldest unknown");
}

fn read_view(lock: &str) -> InputsView {
    InputsView {
        state: InputsState::Read(InputsRead {
            inputs: parse_lock(lock.as_bytes(), &|| false).unwrap(),
            now: 1_000_000,
        }),
    }
}

#[test]
fn rows_left_out_are_said_and_a_long_name_stacks_the_rows() {
    let inputs: Vec<String> = (0..502).map(|i| format!(r#""i{i}": "n""#)).collect();
    let many = read_view(&format!(
        r#"{{"version": 7, "root": "r", "nodes": {{"r": {{"inputs": {{{}}}}}, "n": {{}}}}}}"#,
        inputs.join(",")
    ));
    let said = lines(&many, 120, wrap);
    assert!(
        said.iter().any(|(_, l)| l.starts_with("2 more inputs")),
        "{:?}",
        said.last()
    );

    let named = |name: &str| {
        let lock = format!(
            r#"{{"version": 7, "root": "r", "nodes": {{"r": {{"inputs": {{"{name}": "n"}}}},
                "n": {{"locked": {{"type": "path", "path": "/p", "lastModified": 5}}}}}}}}"#
        );
        lines(&read_view(&lock), 200, wrap)
    };
    let one_line = |said: &[(Kind, String)]| {
        said.iter()
            .any(|(_, l)| l.contains("nnn") && l.contains("path:/p"))
    };
    assert!(one_line(&named(&"n".repeat(24))));
    assert!(!one_line(&named(&"n".repeat(25))));
}

#[tokio::test(start_paused = true)]
async fn a_low_terminal_still_shows_lines() {
    let (shell, mut ui, km) = opened().await;
    pass().await;
    for height in [3, 4, 5, 6, 7] {
        let got = render(&shell.view(), &mut ui, &km, &[], 80, height);
        assert!(got.contains("An age is"), "{height}: {got}");
        assert!(!got.contains("–0/"), "{height}: {got}");
    }
}
