//! `:journal` through the real shell and keys, over the demo: the view at three widths, the
//! limit of six at a time, `x`, `r`, closing, and words that are refused.
//!
//! The expected frames are in `tests/fixtures/snapshots/`; set `AUSPEX_UPDATE_SNAPSHOTS=1`
//! to rewrite them after a deliberate change, and review the diff.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{HostState, UnitJournalView};
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{elapse, expect_file, press, render, settled_demo, type_keys};

/// The demo answers each query 200 ms after it starts.
async fn pass(millis: u64) {
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

fn view(shell: &Arc<Shell>) -> UnitJournalView {
    shell.view().unit_journal.expect("the view is open")
}

fn waiting(shell: &Arc<Shell>) -> usize {
    view(shell)
        .hosts
        .iter()
        .filter(|h| h.state == HostState::Waiting)
        .count()
}

async fn opened(keys: &str) -> (Arc<Shell>, Ui, Keymap) {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, keys);
    (shell, ui, km)
}

#[tokio::test(start_paused = true)]
async fn six_at_a_time_and_the_view_at_three_widths() {
    let (shell, mut ui, km) = opened(":journal caddy\n").await;
    // 18 machines, less the Mac and the one that is not installed.
    assert_eq!(waiting(&shell), 16);
    pass(250).await;
    assert_eq!(waiting(&shell), 10);
    pass(200).await;
    assert_eq!(waiting(&shell), 4);
    pass(200).await;
    assert_eq!(waiting(&shell), 0);
    assert_eq!(view(&shell).unit, "caddy.service");
    for (width, file) in [
        (120, "unit_journal_120.txt"),
        (80, "unit_journal_80.txt"),
        (40, "unit_journal_40.txt"),
    ] {
        let got = render(&shell.view(), &mut ui, &km, &[], width, 30);
        assert!(got.contains("caddy.service"), "{got}");
        assert!(got.contains("exit-code"), "{got}");
        expect_file("snapshots", file, &got);
    }
}

#[tokio::test(start_paused = true)]
async fn x_stops_waiting_r_asks_again_and_q_closes() {
    let (shell, mut ui, km) = opened(":journal caddy 2h\n").await;
    pass(250).await;
    type_keys(&shell, &mut ui, &km, "x");
    let stopped = view(&shell);
    assert_eq!(waiting(&shell), 0);
    let given_up = stopped
        .hosts
        .iter()
        .filter(|h| h.state == HostState::NotWaited)
        .count();
    assert_eq!(given_up, 10);
    pass(1000).await;
    assert_eq!(view(&shell), stopped);
    type_keys(&shell, &mut ui, &km, "r");
    assert_eq!(waiting(&shell), 16);
    // Keys that act on the list do nothing behind it.
    let selected = shell.view().selected;
    type_keys(&shell, &mut ui, &km, "jfdRAuJH:/");
    assert_eq!(shell.view().selected, selected);
    assert!(shell.view().confirm.is_none() && shell.view().journal.is_none());
    assert!(!ui.input.diff_open && ui.input.prompt.is_none());
    type_keys(&shell, &mut ui, &km, "q");
    assert_eq!(shell.view().unit_journal, None);
    assert!(!shell.view().quit);
    // The places the cancelled queries held are free again.
    type_keys(&shell, &mut ui, &km, ":journal caddy\n");
    pass(700).await;
    assert_eq!(waiting(&shell), 0);
    type_keys(&shell, &mut ui, &km, "\u{1b}");
    assert_eq!(shell.view().unit_journal, None);
}

#[tokio::test(start_paused = true)]
async fn refused_words_ask_nothing() {
    for command in [
        ":journal\n",
        ":journal $(reboot)\n",
        ":journal a;reboot\n",
        ":journal `id`\n",
        ":journal -x\n",
        ":journal *\n",
        ":journal caddy 2w\n",
        ":journal caddy 1h;id\n",
        ":journal caddy 1h more\n",
    ] {
        let (shell, ui, _) = opened(command).await;
        assert_eq!(shell.view().unit_journal, None, "{command}");
        assert!(ui.input.message.is_some(), "{command}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_held_r_does_not_start_over_and_over() {
    let (shell, mut ui, km) = opened(":journal caddy\n").await;
    pass(250).await;
    for _ in 0..20 {
        type_keys(&shell, &mut ui, &km, "r");
        elapse(Duration::from_millis(50));
    }
    // Still the first asking: ten are answered and none was started again.
    assert_eq!(view(&shell).asked, 1);
    assert_eq!(waiting(&shell), 10);
    assert!(ui.input.message.is_some());
    elapse(Duration::from_secs(2));
    type_keys(&shell, &mut ui, &km, "r");
    assert_eq!(view(&shell).asked, 2);
    // With every answer in there is nothing to restart, however soon.
    pass(700).await;
    type_keys(&shell, &mut ui, &km, "r");
    assert_eq!(view(&shell).asked, 3);
}

#[tokio::test(start_paused = true)]
async fn ctrl_c_quits_from_the_view() {
    let (shell, mut ui, km) = opened(":journal caddy\n").await;
    press(&shell, &mut ui, &km, Key::ctrl('c'));
    assert!(shell.view().quit);
}

#[tokio::test(start_paused = true)]
async fn an_x_the_operator_bound_is_theirs() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let overrides = BTreeMap::from([("down".to_owned(), vec!["x".to_owned()])]);
    let km = Keymap::with_overrides(&overrides, &mut Vec::new()).unwrap();
    type_keys(&shell, &mut ui, &km, ":journal caddy\nx");
    assert_eq!(waiting(&shell), 16);
}
