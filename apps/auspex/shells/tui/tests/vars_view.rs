//! The vars tab (`v`) on the demo: a machine of each state, 40 and 120 columns, scrolling,
//! closing, asking again and a remapped key.
//!
//! The expected frames are in `tests/fixtures/snapshots/`; set `AUSPEX_UPDATE_SNAPSHOTS=1`
//! to rewrite them after a deliberate change, and review the diff.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{Event, Mode, VarsState, ViewModel};
use auspex_tui::backend::Backend;
use auspex_tui::demo::{Demo, VarsRuns};
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::log::Log;
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{expect_file, press, render, settled_demo, type_keys};

fn frame(view: &ViewModel, ui: &mut Ui, km: &Keymap, width: u16, height: u16) -> String {
    render(view, ui, km, &[], width, height)
}

/// The tab's own lines: the status bar behind it has its own "ok"s.
fn tab(shell: &Shell) -> String {
    let view = shell.view().vars.expect("the tab is open");
    auspex_tui::vars::lines(&view)
        .into_iter()
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Selects `machine`, opens the tab and lets the demo answer (time is paused).
async fn open(shell: &Arc<Shell>, ui: &mut Ui, km: &Keymap, machine: &str) {
    type_keys(shell, ui, km, &format!("/{machine}\nv"));
    assert_eq!(shell.view().vars.map(|v| v.state), Some(VarsState::Loading));
    let loading = frame(&shell.view(), ui, km, 40, 20);
    assert!(loading.contains("loading…"), "{loading}");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn the_demo_has_a_machine_of_each_state() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    assert_eq!(shell.view().vars, None, "nothing is fetched by a scan");
    for (machine, wants) in [
        (
            "alfrost",
            &[
                "1 missing, 1 needs regeneration",
                "[shared]",
                "clan vars fix",
            ][..],
        ),
        ("luna", &["all 5 ok"][..]),
        ("cerberus", &["no vars"][..]),
        ("mars", &["failed (exit 1)", "openssh: unknown"][..]),
        ("sol", &["does not know"][..]),
        ("terra", &["without the full list", "zerotier: missing"][..]),
    ] {
        open(&shell, &mut ui, &km, machine).await;
        let drawn = frame(&shell.view(), &mut ui, &km, 120, 40);
        assert!(drawn.contains(&format!("vars: {machine}")), "{drawn}");
        let got = tab(&shell);
        for want in wants {
            assert!(got.contains(want), "{machine} {want}: {got}");
        }
        type_keys(&shell, &mut ui, &km, "q");
        assert_eq!(shell.view().vars, None);
        assert!(!shell.view().quit);
    }
}

#[tokio::test(start_paused = true)]
async fn forty_columns_scrolls_to_the_end() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    open(&shell, &mut ui, &km, "alfrost").await;
    let top = frame(&shell.view(), &mut ui, &km, 40, 14);
    expect_file("snapshots", "vars_40.txt", &top);
    type_keys(&shell, &mut ui, &km, "G");
    let end = frame(&shell.view(), &mut ui, &km, 40, 14);
    assert!(end.contains("clan vars fix alfrost"), "{end}");
    assert!(!end.contains("1 missing"), "{end}");
    type_keys(&shell, &mut ui, &km, "k");
    assert_ne!(frame(&shell.view(), &mut ui, &km, 40, 14), end);
    type_keys(&shell, &mut ui, &km, "gg");
    assert_eq!(frame(&shell.view(), &mut ui, &km, 40, 14), top);
    expect_file(
        "snapshots",
        "vars_120.txt",
        &frame(&shell.view(), &mut ui, &km, 120, 30),
    );
}

#[tokio::test(start_paused = true)]
async fn r_asks_again_esc_closes_and_other_keys_do_nothing_behind_it() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    open(&shell, &mut ui, &km, "luna").await;
    let selected = shell.view().selected;
    type_keys(&shell, &mut ui, &km, "jfdRLJ:uUbsAXy");
    let view = shell.view();
    assert_eq!(view.mode, Mode::Observe);
    assert!(view.confirm.is_none() && view.action.is_none() && view.journal.is_none());
    assert_eq!(view.selected, selected);
    assert!(!ui.input.diff_open && !ui.input.runners_open && !ui.input.log_open);
    assert!(view.vars.is_some());
    type_keys(&shell, &mut ui, &km, "r");
    assert_eq!(shell.view().vars.map(|v| v.state), Some(VarsState::Loading));
    assert_eq!(
        shell.view().refresh.generation,
        auspex_core::Generation(1),
        "the fleet is not scanned"
    );
    type_keys(&shell, &mut ui, &km, "\u{1b}");
    assert_eq!(shell.view().vars, None);
}

#[tokio::test(start_paused = true)]
async fn the_key_can_be_remapped() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let overrides = BTreeMap::from([("vars".to_owned(), vec!["V".to_owned()])]);
    let km = Keymap::with_overrides(&overrides, &mut Vec::new()).unwrap();
    type_keys(&shell, &mut ui, &km, "v");
    assert_eq!(shell.view().vars, None);
    type_keys(&shell, &mut ui, &km, "V");
    assert!(shell.view().vars.is_some());
    type_keys(&shell, &mut ui, &km, "V");
    assert_eq!(shell.view().vars, None);
}

#[tokio::test(start_paused = true)]
async fn half_a_page_scrolls_and_ctrl_c_still_quits() {
    let shell = settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    open(&shell, &mut ui, &km, "alfrost").await;
    let top = frame(&shell.view(), &mut ui, &km, 40, 14);
    press(&shell, &mut ui, &km, Key::ctrl('d'));
    assert_ne!(frame(&shell.view(), &mut ui, &km, 40, 14), top);
    press(&shell, &mut ui, &km, Key::ctrl('u'));
    assert_eq!(frame(&shell.view(), &mut ui, &km, 40, 14), top);
    press(&shell, &mut ui, &km, Key::ctrl('c'));
    assert!(shell.view().quit);
}

#[test]
fn the_help_names_the_key_that_asks_again() {
    let overrides = BTreeMap::from([("refresh".to_owned(), vec!["z".to_owned()])]);
    let km = Keymap::with_overrides(&overrides, &mut Vec::new());
    let km = km.expect("a keymap");
    let help = auspex_tui::ui::help_lines(&km);
    assert!(
        help.iter()
            .any(|(_, what)| what == "vars tab (z there: ask again)"),
        "{help:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn asking_again_waits_for_the_fetch_before_to_stop() {
    let runs = Arc::new(VarsRuns::default());
    let backend = Backend::Demo(Demo {
        slow_vars: Some(Arc::clone(&runs)),
        ..Demo::default()
    });
    let shell = Shell::new(backend, Log::memory(), Duration::from_secs(120));
    shell.send(Event::Start(auspex_tui::demo::config()));
    tokio::time::sleep(Duration::from_secs(30)).await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &km, "v");
    tokio::time::sleep(Duration::from_millis(50)).await;
    type_keys(&shell, &mut ui, &km, "r");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let state = shell.view().vars.map(|v| v.state);
    assert!(matches!(state, Some(VarsState::Read(_))), "{state:?}");
    assert_eq!(runs.most(), 1);
}
