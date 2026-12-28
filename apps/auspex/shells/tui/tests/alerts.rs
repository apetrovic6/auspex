//! What the TUI says about alerts: the status bar and the detail panel, in each state.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use auspex_core::{Event, SourceStatus, ViewModel};
use auspex_domain::alerts::Alert;
use auspex_domain::report::MachineReport;
use auspex_tui::backend::Backend;
use auspex_tui::demo::{self, Demo};
use auspex_tui::keymap::Keymap;
use auspex_tui::log::Log;
use auspex_tui::shell::Shell;
use auspex_tui::ui::{PanelSources, Ui, detail_lines, status_text};
use common::{render, settled_demo};

fn machine<'a>(view: &'a ViewModel, name: &str) -> &'a MachineReport {
    view.report
        .machines
        .iter()
        .find(|m| m.name == name)
        .unwrap()
}

fn row(view: &ViewModel, m: &MachineReport, configured: bool) -> Option<String> {
    let sources = PanelSources {
        cache: true,
        alerts: configured,
    };
    detail_lines(m, &view.freeze, sources, None, 60)
        .into_iter()
        .find(|(label, _)| *label == "alerts")
        .map(|(_, value)| value)
}

#[tokio::test(start_paused = true)]
async fn the_status_bar_says_the_state_and_nothing_when_not_configured() {
    let shell = settled_demo().await;
    let mut view = shell.view();
    let ui = Ui::default();
    for (state, want) in [
        (SourceStatus::NotConfigured, None),
        (SourceStatus::NotAsked, Some("alerts: not asked")),
        (SourceStatus::Pending, Some("alerts: …")),
        (SourceStatus::Available, Some("alerts: ok")),
        (
            SourceStatus::Unavailable {
                reason: "refused".to_owned(),
            },
            Some("alerts: down"),
        ),
    ] {
        view.alertmanager = state;
        let (text, _) = status_text(&view, &ui);
        match want {
            Some(want) => assert!(text.contains(want), "{text}"),
            None => assert!(!text.contains("alerts"), "{text}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_detail_panel_names_the_alerts_or_says_why_not() {
    let shell = settled_demo().await;
    let view = shell.view();
    let terra = machine(&view, "terra");
    assert_eq!(
        row(&view, terra, true).as_deref(),
        Some("SmartDeviceUnhealthy (warning): SMART reports reallocated sectors")
    );
    assert_eq!(row(&view, terra, false), None);
    assert_eq!(
        row(&view, machine(&view, "sol"), true).as_deref(),
        Some("none")
    );

    let mut m = terra.clone();
    m.alerts = None;
    assert_eq!(row(&view, &m, true).as_deref(), Some("unknown"));
    m.alerts = Some(vec![
        Alert::new("A", None, None).unwrap(),
        Alert::new("B", None, Some("why")).unwrap(),
    ]);
    assert_eq!(row(&view, &m, true).as_deref(), Some("A, B: why"));
}

#[tokio::test(start_paused = true)]
async fn the_status_bar_counts_the_alerts_no_row_shows() {
    let shell = settled_demo().await;
    let mut view = shell.view();
    view.alerts_unmatched = 3;
    let (text, _) = status_text(&view, &Ui::default());
    assert!(text.contains("alerts: 3 unmatched"), "{text}");
    assert!(!text.contains("alerts: ok"), "{text}");
}

/// The drawn panel, not only its lines: a failed source must read as unknown there.
#[tokio::test(start_paused = true)]
async fn the_drawn_panel_says_unknown_when_alertmanager_is_down() {
    let shell = settled_demo().await;
    let mut view = shell.view();
    view.alertmanager = SourceStatus::Unavailable {
        reason: "refused".to_owned(),
    };
    for m in &mut view.report.machines {
        m.alerts = None;
    }
    let frame = render(&view, &mut Ui::default(), &Keymap::defaults(), &[], 120, 40);
    assert!(frame.contains("alerts    unknown"), "{frame}");
}

/// A refresh cancels the request that is out, rather than leave it running.
#[tokio::test(start_paused = true)]
async fn a_refresh_cancels_the_alerts_request() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let demo = Demo {
        hang_alerts: Some(Arc::clone(&cancelled)),
        ..Demo::default()
    };
    let shell = Shell::new(Backend::Demo(demo), Log::memory(), Duration::from_secs(120));
    shell.send(Event::Start(demo::config()));
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(!cancelled.load(Ordering::SeqCst));
    shell.send(Event::Refresh);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(cancelled.load(Ordering::SeqCst));
}
