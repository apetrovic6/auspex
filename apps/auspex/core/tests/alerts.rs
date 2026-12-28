//! Alertmanager in the core: when it is asked, what its answer does to the rows, and that
//! neither it nor Prometheus depends on the other.

mod support;

use std::collections::BTreeMap;

use auspex_core::{ALERTMANAGER_TIMED_OUT, AlertmanagerConfig, Config, Event, SourceStatus};
use auspex_domain::alerts::{Alert, FiredAlert};
use auspex_domain::report::MachineReport;
use auspex_domain::status::Badge;
use support::*;

fn config() -> Config {
    Config {
        alertmanager: Some(AlertmanagerConfig {
            instances: BTreeMap::from([("luna".to_owned(), "moon:9100".to_owned())]),
        }),
        ..bare_config()
    }
}

fn fired(instance: &str, name: &str) -> FiredAlert {
    FiredAlert {
        instance: instance.to_owned(),
        alert: Alert::new(name, Some("warning"), None).unwrap(),
    }
}

fn names(row: &MachineReport) -> Option<Vec<&str>> {
    row.alerts
        .as_ref()
        .map(|a| a.iter().map(Alert::name).collect())
}

/// Every machine up, in sync and resolved; only the fleet-wide queries are left.
fn scanned(config: Config) -> Shell {
    let mut shell = Shell::new();
    shell.start_with(config, THREE);
    let sys = path('0', "nixos-system-a");
    let mut eval = shell.take_eval();
    for m in ["luna", "sol", "terra"] {
        shell.probe(m, observed(&sys, ""));
        shell.eval_item(&mut eval, m, evaluated(m, &sys));
    }
    shell.resolve(
        &mut eval,
        auspex_core::effects::EvalAnswer::Finished { error: None },
    );
    shell
}

#[test]
fn asked_only_after_the_machine_list() {
    let mut shell = Shell::new();
    shell.send(Event::Start(config()));
    assert!(shell.alerts.is_empty());
    assert_eq!(shell.view().alertmanager, SourceStatus::Pending);
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(THREE)));
    assert_eq!(shell.alerts.len(), 1);
    assert!(shell.prometheus.is_empty(), "Prometheus is not configured");
}

#[test]
fn not_asked_when_unconfigured_and_independent_of_prometheus() {
    let mut shell = Shell::new();
    shell.start_with(full_config(), THREE);
    assert!(shell.alerts.is_empty());
    assert_eq!(shell.prometheus.len(), 1);
    assert_eq!(shell.view().alertmanager, SourceStatus::NotConfigured);
    assert_eq!(shell.row("terra").alerts, None);

    let mut shell = Shell::new();
    shell.start_with(
        Config {
            alertmanager: Some(AlertmanagerConfig::default()),
            ..full_config()
        },
        THREE,
    );
    assert_eq!((shell.alerts.len(), shell.prometheus.len()), (1, 1));
}

#[test]
fn an_empty_or_failed_list_has_nothing_to_ask_about() {
    for list_answer in [Ok(Vec::new()), Err("boom".to_owned())] {
        let mut shell = Shell::new();
        shell.send(Event::Start(config()));
        let mut list = shell.take_inventory();
        shell.resolve(&mut list, list_answer);
        assert!(shell.alerts.is_empty());
        assert_eq!(shell.view().alertmanager, SourceStatus::NotAsked);
    }
}

#[test]
fn it_holds_settling_and_the_answer_reaches_each_machine() {
    let mut shell = scanned(config());
    let view = shell.view();
    assert!(!view.refresh.settled && !view.report.settled);
    assert!(view.report.machines.iter().all(|m| !m.settled));
    assert_eq!(shell.row("terra").alerts, None, "unknown until it answers");

    let mut ask = shell.take_alerts();
    shell.resolve(
        &mut ask,
        Ok(vec![
            fired("terra:9633", "Smart"),
            // luna's configured label; `luna:9100` is nobody's.
            fired("moon:9100", "Down"),
            fired("luna:9100", "Stray"),
        ]),
    );
    let view = shell.view();
    assert!(view.refresh.settled && view.report.settled);
    assert_eq!(view.alertmanager, SourceStatus::Available);
    assert_eq!(names(&shell.row("terra")), Some(vec!["Smart"]));
    assert_eq!(names(&shell.row("luna")), Some(vec!["Down"]));
    assert_eq!(names(&shell.row("sol")), Some(vec![]), "none, not unknown");
    assert_eq!(view.alerts_unmatched, 1, "luna:9100 is nobody's");
    let terra = shell.row("terra");
    assert_eq!(terra.badges, [Badge::InSync, Badge::FailedUnits]);
    assert_eq!(terra.reason.as_deref(), Some("1 alert firing"));
    assert_eq!(shell.row("sol").badges, [Badge::InSync]);
}

#[test]
fn a_failure_leaves_the_alerts_unknown_and_is_no_fleet_error() {
    let mut shell = scanned(config());
    let mut ask = shell.take_alerts();
    shell.resolve(&mut ask, Err("refused".to_owned()));
    let view = shell.view();
    assert!(view.refresh.settled && view.report.settled);
    assert_eq!(view.report.errors, []);
    assert_eq!(
        view.alertmanager,
        SourceStatus::Unavailable {
            reason: "refused".to_owned()
        }
    );
    assert!(view.report.machines.iter().all(|m| m.alerts.is_none()));
}

#[test]
fn the_deadline_leaves_the_alerts_unknown() {
    let mut shell = scanned(config());
    let generation = shell.view().refresh.generation;
    let id = shell.alerts[0].operation.id;
    shell.send(Event::DeadlinePassed { generation });
    let view = shell.view();
    assert!(view.refresh.settled && view.refresh.timed_out);
    assert_eq!(view.report.errors, []);
    assert_eq!(
        view.alertmanager,
        SourceStatus::Unavailable {
            reason: ALERTMANAGER_TIMED_OUT.to_owned()
        }
    );
    assert!(view.report.machines.iter().all(|m| m.alerts.is_none()));
    assert!(shell.cancels.contains(&id));
}

#[test]
fn a_list_that_misses_the_deadline_leaves_nothing_to_ask_about() {
    let mut shell = Shell::new();
    shell.send(Event::Start(config()));
    let generation = shell.view().refresh.generation;
    shell.send(Event::DeadlinePassed { generation });
    assert_eq!(shell.view().alertmanager, SourceStatus::NotAsked);
}

#[test]
fn a_refresh_clears_the_alerts_and_drops_the_old_answer() {
    let mut shell = scanned(config());
    let mut ask = shell.take_alerts();
    shell.resolve(
        &mut ask,
        Ok(vec![
            fired("terra:9100", "Old"),
            fired("elsewhere:9100", "Out"),
        ]),
    );
    assert_eq!(shell.view().alerts_unmatched, 1);
    shell.send(Event::Refresh);
    assert_eq!(shell.view().alerts_unmatched, 0);
    assert_eq!(shell.view().alertmanager, SourceStatus::Pending);
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(THREE)));
    assert_eq!(shell.row("terra").alerts, None);
    let mut old = shell.take_alerts();

    shell.send(Event::Refresh);
    assert!(shell.cancels.contains(&old.operation.id));
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(THREE)));
    shell.resolve(&mut old, Ok(vec![fired("terra:9100", "Older")]));
    assert_eq!(
        shell.row("terra").alerts,
        None,
        "an old generation's answer"
    );
    assert_eq!(shell.view().alertmanager, SourceStatus::Pending);
}
