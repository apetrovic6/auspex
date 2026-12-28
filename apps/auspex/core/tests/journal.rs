//! A failed unit's journal through the core: when it is asked for, when it is not, and when it
//! is dropped. Requests are resolved by hand.

mod support;

use auspex_core::{Event, JOURNAL_TIMEOUT_SECONDS, JournalState, JournalView, RequestId};
use auspex_domain::journal::Journal;
use support::*;

const FLEET: &str = r#"{
  "terra": {"deploy": {"targetHost": "root@192.168.1.10"}},
  "luna":  {"deploy": {"targetHost": "root@192.168.1.11"}},
  "mac":   {"deploy": {"targetHost": "admin@192.168.1.12"}, "machineClass": "darwin"},
  "broken": {"deploy": {"targetHost": "-oProxyCommand=sh"}}
}"#;

fn units(list: &[&str]) -> auspex_domain::observe::ProbeOutcome {
    let json = list
        .iter()
        .map(|u| format!("{{\"unit\":\"{u}\"}}"))
        .collect::<Vec<_>>()
        .join(",");
    observed(
        &path('0', "nixos-system-now"),
        &format!("failed_units=[{json}]\n"),
    )
}

/// The fleet listed, `luna` probed with `luna`, selected.
fn started(luna: auspex_domain::observe::ProbeOutcome) -> Shell {
    let mut shell = Shell::new();
    shell.start_with(bare_config(), FLEET);
    shell.probe("luna", luna);
    select(&mut shell, "luna");
    shell
}

fn select(shell: &mut Shell, name: &str) {
    shell.send(Event::Search(name.to_owned()));
    let view = shell.view();
    assert_eq!(view.report.machines[view.selected.unwrap()].name, name);
}

fn journal(shell: &Shell) -> JournalView {
    shell.view().journal.expect("the view is open")
}

fn entries(text: &str) -> Journal {
    Journal::Lines {
        lines: vec![text.to_owned()],
        cut: false,
        partial: false,
    }
}

/// The only request out, taken.
fn take(shell: &mut Shell) -> crux_core::Request<auspex_core::JournalRequest> {
    assert_eq!(shell.journals.len(), 1);
    shell.journals.pop().unwrap()
}

#[test]
fn nothing_is_asked_until_the_view_is_opened() {
    let mut shell = started(units(&["a.service"]));
    assert!(shell.journals.is_empty());
    assert_eq!(shell.view().journal, None);
    shell.send(Event::Journal);
    assert_eq!(journal(&shell).state, JournalState::Loading);
    let mut request = take(&mut shell);
    let op = request.operation.clone();
    assert_eq!(op.machine, "luna");
    assert_eq!(op.unit.as_str(), "a.service");
    assert_eq!(op.target.host(), "192.168.1.11");
    assert_eq!(op.timeout_seconds, JOURNAL_TIMEOUT_SECONDS);
    shell.resolve(&mut request, Ok(entries("boom")));
    assert_eq!(journal(&shell).state, JournalState::Read(entries("boom")));
    assert_eq!(journal(&shell).position, Some((1, 1)));
}

#[test]
fn a_failure_is_its_own_state() {
    let mut shell = started(units(&["a.service"]));
    shell.send(Event::Journal);
    let mut request = take(&mut shell);
    shell.resolve(&mut request, Err("journal query exited 1".to_owned()));
    assert_eq!(
        journal(&shell).state,
        JournalState::Failed("journal query exited 1".to_owned())
    );
}

#[test]
fn a_name_that_may_not_reach_a_shell_is_never_asked_for() {
    // In the probe's character set, so the list is believed, but not a unit to ask about.
    for name in ["-x.service", "nosuffix"] {
        let mut shell = started(units(&[name]));
        shell.send(Event::Journal);
        assert!(shell.journals.is_empty(), "{name}");
        assert!(
            matches!(journal(&shell).state, JournalState::Refused(_)),
            "{name}"
        );
    }
}

#[test]
fn a_mac_a_healthy_machine_and_an_unprobed_one_are_not_asked() {
    let mut shell = started(units(&[]));
    shell.send(Event::Journal);
    assert_eq!(journal(&shell).state, JournalState::NoFailedUnit);
    assert_eq!(journal(&shell).unit, None);

    shell.send(Event::JournalClose);
    select(&mut shell, "terra");
    shell.send(Event::Journal);
    assert_eq!(journal(&shell).state, JournalState::NotProbed);

    shell.send(Event::JournalClose);
    shell.probe("mac", units(&["a.service"]));
    select(&mut shell, "mac");
    shell.send(Event::Journal);
    assert_eq!(journal(&shell).state, JournalState::Mac);

    assert!(shell.journals.is_empty());
}

#[test]
fn an_unreachable_machine_and_an_unreadable_list_say_so() {
    let mut shell = started(unreachable("Host key verification failed."));
    shell.send(Event::Journal);
    assert_eq!(
        journal(&shell).state,
        JournalState::Unreachable("Host key verification failed.".to_owned())
    );

    let mut shell = started(observed(
        &path('0', "nixos-system-now"),
        "failed_units=garbage\n",
    ));
    shell.send(Event::Journal);
    assert_eq!(journal(&shell).state, JournalState::UnitsUnknown);
    assert!(shell.journals.is_empty());
}

#[test]
fn pressing_again_goes_to_the_next_failed_unit_and_round() {
    let mut shell = started(units(&["a.service", "b.timer"]));
    let mut asked = Vec::new();
    let mut ids: Vec<RequestId> = Vec::new();
    for _ in 0..3 {
        shell.send(Event::Journal);
        let request = take(&mut shell);
        asked.push(request.operation.unit.as_str().to_owned());
        ids.push(request.operation.id);
    }
    assert_eq!(asked, ["a.service", "b.timer", "a.service"]);
    // Each move cancels what the last one still waited for.
    assert_eq!(shell.cancels, ids[..2]);
    assert_eq!(journal(&shell).position, Some((1, 2)));
    shell.send(Event::Journal);
    assert_eq!(journal(&shell).position, Some((2, 2)));
}

#[test]
fn a_repeated_name_does_not_hold_the_view_on_one_place() {
    let mut shell = started(units(&["a.service", "a.service", "b.timer"]));
    let mut seen = Vec::new();
    for _ in 0..4 {
        shell.send(Event::Journal);
        seen.push(journal(&shell).position.unwrap().0);
    }
    assert_eq!(seen, [1, 2, 3, 1]);
}

#[test]
fn a_list_that_changed_is_started_from_its_first() {
    let mut shell = started(units(&["a.service", "b.timer"]));
    shell.send(Event::Refresh);
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(FLEET)));
    // Opened again before the machine has answered, and pressed once more after it has.
    select(&mut shell, "luna");
    shell.send(Event::Journal);
    shell.probe("luna", units(&["c.service", "a.service", "b.timer"]));
    shell.send(Event::Journal);
    assert_eq!(journal(&shell).position, Some((1, 3)));
    assert_eq!(journal(&shell).unit.as_deref(), Some("c.service"));
}

#[test]
fn a_machine_gone_from_the_new_list_closes_its_view() {
    let mut shell = started(units(&["a.service"]));
    shell.send(Event::Refresh);
    let mut list = shell.take_inventory();
    // Opened again while the list is still out.
    shell.send(Event::Journal);
    assert!(shell.view().journal.is_some());
    let without = FLEET.replace("luna", "sol");
    shell.resolve(&mut list, Ok(inventory(&without)));
    assert_eq!(shell.view().journal, None);
}

#[test]
fn a_refused_target_and_a_failed_probe_say_so() {
    let mut shell = started(units(&[]));
    select(&mut shell, "broken");
    shell.send(Event::Journal);
    assert!(
        matches!(journal(&shell).state, JournalState::Unreachable(_)),
        "{:?}",
        journal(&shell).state
    );

    let mut shell = started(auspex_domain::observe::ProbeOutcome::Failed {
        reason: "the probe's output was cut short".to_owned(),
    });
    shell.send(Event::Journal);
    assert_eq!(
        journal(&shell).state,
        JournalState::ProbeFailed("the probe's output was cut short".to_owned())
    );
    assert!(shell.journals.is_empty());
}

#[test]
fn a_late_answer_for_the_last_unit_changes_nothing() {
    let mut shell = started(units(&["a.service", "b.timer"]));
    shell.send(Event::Journal);
    let mut first = take(&mut shell);
    shell.send(Event::Journal);
    let mut second = take(&mut shell);
    shell.resolve(&mut first, Ok(entries("from a")));
    assert_eq!(journal(&shell).state, JournalState::Loading);
    assert_eq!(journal(&shell).unit.as_deref(), Some("b.timer"));
    shell.resolve(&mut second, Ok(entries("from b")));
    assert_eq!(journal(&shell).state, JournalState::Read(entries("from b")));
}

#[test]
fn closing_cancels_and_a_late_answer_does_not_reopen() {
    let mut shell = started(units(&["a.service"]));
    shell.send(Event::Journal);
    let mut request = take(&mut shell);
    shell.send(Event::JournalClose);
    assert_eq!(shell.cancels, [request.operation.id]);
    assert_eq!(shell.view().journal, None);
    shell.resolve(&mut request, Ok(entries("late")));
    assert_eq!(shell.view().journal, None);
}

#[test]
fn a_change_of_machine_cancels_and_closes() {
    let mut shell = started(units(&["a.service"]));
    shell.send(Event::Journal);
    let request = take(&mut shell);
    shell.send(Event::MoveDown(1));
    assert_eq!(shell.cancels, [request.operation.id]);
    assert_eq!(shell.view().journal, None);
}

#[test]
fn a_refresh_and_a_quit_cancel_and_close() {
    for event in [Event::Refresh, Event::Quit] {
        let mut shell = started(units(&["a.service"]));
        shell.send(Event::Journal);
        let request = take(&mut shell);
        shell.send(event.clone());
        assert!(shell.cancels.contains(&request.operation.id), "{event:?}");
        assert_eq!(shell.view().journal, None, "{event:?}");
    }
}

#[test]
fn the_journal_holds_nothing_unsettled_and_outlives_the_deadline() {
    let mut shell = started(units(&["a.service"]));
    let generation = shell.view().refresh.generation;
    shell.send(Event::Journal);
    let mut request = take(&mut shell);
    shell.send(Event::DeadlinePassed { generation });
    assert!(shell.view().refresh.settled);
    assert!(!shell.cancels.contains(&request.operation.id));
    shell.resolve(&mut request, Ok(entries("after the deadline")));
    assert_eq!(
        journal(&shell).state,
        JournalState::Read(entries("after the deadline"))
    );
}
