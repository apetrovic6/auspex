//! What the TUI says about commits behind: the detail panel's revision row, for each
//! answer the demo gives, at both widths. The JSON is in `headless.rs`'s `demo.json`.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use auspex_core::BEHIND_TIMED_OUT;
use auspex_tui::demo::Demo;
use auspex_tui::keymap::Keymap;
use auspex_tui::shell::MAX_BEHIND_LOOKUPS;
use auspex_tui::ui::{PanelSources, Ui, detail_lines};
use common::{expect_file, render, settled_demo, started_demo_with, type_keys};

#[tokio::test(start_paused = true)]
async fn the_revision_row_gives_each_answer() {
    let shell = settled_demo().await;
    let view = shell.view();
    let row = |name: &str| {
        let m = view
            .report
            .machines
            .iter()
            .find(|m| m.name == name)
            .unwrap();
        let sources = PanelSources {
            cache: true,
            alerts: false,
        };
        let lines = detail_lines(m, &view.freeze, sources, None, 60);
        lines
            .into_iter()
            .find(|(label, _)| *label == "revision")
            .unwrap()
            .1
    };
    for (name, want) in [
        ("terra", "6a2f1c0e9d8b · up to date with HEAD"),
        ("luna", "6a2f1c0e9d8b · 3 commits behind HEAD"),
        (
            "sol",
            "6a2f1c0e9d8b · diverged: 1 commit behind HEAD, 2 not in HEAD",
        ),
        (
            "cypramundi",
            "6a2f1c0e9d8b · 12 commits behind HEAD; deployed with uncommitted changes",
        ),
        (
            "callisto",
            "6a2f1c0e9d8b · unknown: the deployed commit is not in this checkout (a pull may help)",
        ),
        (
            "genetor",
            "no revision set: import auspex's configurationRevision module",
        ),
        // Not installed, and unreachable: nothing to say.
        ("deimos", "not set"),
        ("mars", "not set"),
    ] {
        assert_eq!(row(name), want, "{name}");
    }
}

/// Narrow, where the detail is a view of its own. At 120 columns the panel is in `diff_view.rs`'s
/// frames of the same machines.
#[tokio::test(start_paused = true)]
async fn the_answers_are_readable_at_40_columns() {
    let shell = settled_demo().await;
    let km = Keymap::defaults();
    for (machine, file) in [("sol", "diverged"), ("cypramundi", "dirty")] {
        let mut ui = Ui::default();
        type_keys(&shell, &mut ui, &km, &format!("/{machine}\n\n"));
        let frame = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 40, 40);
        assert!(!frame.contains("… more"), "all of it fits\n{frame}");
        expect_file("snapshots", &format!("behind_{file}_40.txt"), &frame);
    }
}

/// The panel does not scroll: what matters most before an update must fit a 24-row terminal.
#[tokio::test(start_paused = true)]
async fn the_failed_units_still_show_on_a_short_terminal() {
    let shell = settled_demo().await;
    let km = Keymap::defaults();
    for machine in ["luna", "sol", "cypramundi"] {
        let mut ui = Ui::default();
        type_keys(&shell, &mut ui, &km, &format!("/{machine}\n\n"));
        let frame = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 40, 24);
        assert!(frame.contains("│systemd "), "{machine}\n{frame}");
        assert!(frame.contains("│failed "), "{machine}\n{frame}");
        // What did not fit is not dropped in silence.
        assert!(frame.contains(" … more "), "{machine}\n{frame}");
    }
}

/// A hung `git`: the counts hold their own few slots and none of the probes', and those still
/// out at the deadline are unknown without making the scan a timed-out one.
#[tokio::test(start_paused = true)]
async fn hung_counts_have_their_own_slots_and_do_not_time_the_scan_out() {
    let started = Arc::new(AtomicUsize::new(0));
    let shell = started_demo_with(Demo {
        hang_behind: Some(Arc::clone(&started)),
        ..Demo::default()
    });
    // Every probe and lookup is done; only the counts are left.
    while shell.view().report.machines.is_empty()
        || shell.view().refresh.pending_machines > 0
        || shell.running_per_machine() > 0
    {
        shell.changed().await;
    }
    assert!(!shell.view().refresh.settled);
    assert_eq!(shell.running_behinds(), MAX_BEHIND_LOOKUPS);
    assert_eq!(started.load(Ordering::SeqCst), MAX_BEHIND_LOOKUPS);
    while !shell.view().refresh.settled {
        shell.changed().await;
    }
    let view = shell.view();
    assert!(!view.refresh.timed_out);
    let unknown = view
        .report
        .machines
        .iter()
        .filter(|m| m.commits_behind_unknown.as_deref() == Some(BEHIND_TIMED_OUT))
        .count();
    assert!(unknown > MAX_BEHIND_LOOKUPS, "{unknown}");
}
