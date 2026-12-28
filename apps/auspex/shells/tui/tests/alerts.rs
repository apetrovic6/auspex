//! What the TUI says about alerts: the status bar and the detail panel, in each state.

mod common;

use auspex_core::{SourceStatus, ViewModel};
use auspex_domain::alerts::Alert;
use auspex_domain::report::MachineReport;
use auspex_tui::ui::{Ui, detail_lines, status_text};
use common::settled_demo;

fn machine<'a>(view: &'a ViewModel, name: &str) -> &'a MachineReport {
    view.report
        .machines
        .iter()
        .find(|m| m.name == name)
        .unwrap()
}

fn row(view: &ViewModel, m: &MachineReport, configured: bool) -> Option<String> {
    detail_lines(m, &view.freeze, true, configured, None, 60)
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
