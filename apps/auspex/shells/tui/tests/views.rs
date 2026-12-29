//! `J`, `H`, `v` and `i` by their keys: each opens over the others (but `v` in the inspector is
//! its own), and one quit or Esc leaves none.

mod common;

use std::time::Duration;

use auspex_core::ViewModel;
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::ui::Ui;
use common::{press, render, settled_demo, type_keys};

fn open(view: &ViewModel) -> String {
    [
        view.journal.is_some().then_some('J'),
        view.history.is_some().then_some('H'),
        view.vars.is_some().then_some('v'),
        view.inspector.is_some().then_some('i'),
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[tokio::test(start_paused = true)]
async fn each_key_opens_over_the_others() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    for key in [
        "H", "v", "H", "J", "v", "J", "H", "v", "i", "H", "i", "J", "i",
    ] {
        type_keys(&shell, &mut ui, &km, key);
        tokio::time::sleep(Duration::from_secs(1)).await;
        // A frame between keys, as on a terminal: the scrolls and jumps are set by drawing.
        let _ = render(&shell.view(), &mut ui, &km, &[], 80, 24);
        assert_eq!(open(&shell.view()), key);
    }
    type_keys(&shell, &mut ui, &km, "\u{1b}");
    assert_eq!(open(&shell.view()), "");
    assert!(!shell.view().quit);
}

#[tokio::test(start_paused = true)]
async fn q_closes_and_ctrl_c_quits_from_each() {
    for key in ["J", "H", "v", "i"] {
        let shell = settled_demo().await;
        let (mut ui, km) = (Ui::default(), Keymap::defaults());
        type_keys(&shell, &mut ui, &km, key);
        type_keys(&shell, &mut ui, &km, "q");
        assert_eq!(open(&shell.view()), "", "{key}");
        assert!(!shell.view().quit, "{key}");
        type_keys(&shell, &mut ui, &km, key);
        press(&shell, &mut ui, &km, Key::ctrl('c'));
        assert!(shell.view().quit, "{key}");
    }
}

#[tokio::test(start_paused = true)]
async fn v_in_the_inspector_is_its_own() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "i");
    type_keys(&shell, &mut ui, &km, "v");
    assert_eq!(open(&shell.view()), "i");
    // And `i` again keeps the tree.
    type_keys(&shell, &mut ui, &km, "i");
    assert_eq!(open(&shell.view()), "i");
}
