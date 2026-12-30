//! A machine's history through the core: when it is asked for, when it is dropped, and what a
//! deploy made. Requests are resolved by hand.

mod support;

use auspex_core::effects::{ActionEnd, ActionResult, EvalAnswer};
use auspex_core::{
    Config, Event, GENERATIONS_TIMEOUT_SECONDS, GenerationsState, HistoryView, TimelineState,
};
use auspex_domain::history::Timeline;
use auspex_domain::notify::{Action as Told, Message, Outcome};
use auspex_domain::observe::{ProbeOutcome, StorePath};
use support::*;

fn config() -> Config {
    Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        ..Config::default()
    }
}

const FLEET: &str = r#"{
  "terra": {"deploy": {"targetHost": "root@192.168.1.10"}},
  "luna":  {"deploy": {"targetHost": "root@192.168.1.11"}},
  "mac":   {"deploy": {"targetHost": "admin@192.168.1.12"}, "machineClass": "darwin"},
  "broken": {"deploy": {"targetHost": "-oProxyCommand=sh"}}
}"#;

fn running(c: char) -> ProbeOutcome {
    observed(
        &path(c, "nixos-system-now"),
        "configuration_revision=abc1234\n",
    )
}

fn select(shell: &mut Shell, name: &str) {
    shell.send(Event::Search(name.to_owned()));
    let view = shell.view();
    assert_eq!(view.report.machines[view.selected.unwrap()].name, name);
}

fn started() -> Shell {
    let mut shell = Shell::new();
    shell.start_with(config(), FLEET);
    shell.probe("luna", running('0'));
    select(&mut shell, "luna");
    shell
}

fn history(shell: &Shell) -> HistoryView {
    shell.view().history.expect("the view is open")
}

const fn nothing_logged() -> Timeline {
    Timeline {
        entries: Vec::new(),
        older: false,
    }
}

#[test]
fn nothing_is_asked_until_it_is_opened_then_both_are_answered() {
    let mut shell = started();
    assert!(shell.timelines.is_empty() && shell.generations.is_empty());
    shell.send(Event::History);
    let view = history(&shell);
    assert_eq!(view.timeline, TimelineState::Loading);
    assert_eq!(view.generations, GenerationsState::Loading);
    let mut timeline = shell.timelines.pop().unwrap();
    let mut generations = shell.generations.pop().unwrap();
    assert_eq!(generations.operation.machine, "luna");
    assert_eq!(generations.operation.target.host(), "192.168.1.11");
    assert_eq!(
        generations.operation.timeout_seconds,
        GENERATIONS_TIMEOUT_SECONDS
    );
    shell.resolve(&mut timeline, Ok(nothing_logged()));
    shell.resolve(&mut generations, Err("boom".to_owned()));
    let view = history(&shell);
    assert_eq!(view.timeline, TimelineState::Read(nothing_logged()));
    assert_eq!(
        view.generations,
        GenerationsState::Failed("boom".to_owned())
    );
}

#[test]
fn an_unreached_machine_is_not_asked_but_its_log_is_read() {
    let mut shell = started();
    for (name, want) in [("terra", true), ("broken", false)] {
        select(&mut shell, name);
        shell.send(Event::History);
        let state = history(&shell).generations;
        assert_eq!(state == GenerationsState::NotProbed, want, "{state:?}");
        assert!(shell.generations.is_empty());
        assert_eq!(shell.timelines.pop().unwrap().operation.machine, name);
    }
    shell.probe("terra", unreachable("no route"));
    select(&mut shell, "terra");
    shell.send(Event::History);
    assert_eq!(
        history(&shell).generations,
        GenerationsState::Unreachable("no route".to_owned())
    );
    assert!(shell.generations.is_empty());
}

/// Opens the view and returns the ids of its two requests.
fn open(shell: &mut Shell) -> [auspex_core::RequestId; 2] {
    shell.send(Event::History);
    [
        shell.timelines.pop().unwrap().operation.id,
        shell.generations.pop().unwrap().operation.id,
    ]
}

#[test]
fn closing_moving_refreshing_and_reading_again_cancel_both() {
    for event in [
        Event::HistoryClose,
        Event::Search("terra".to_owned()),
        Event::Refresh,
        Event::History,
        Event::Journal,
    ] {
        let mut shell = started();
        let ids = open(&mut shell);
        shell.send(event.clone());
        for id in ids {
            assert!(shell.cancels.contains(&id), "{event:?} {:?}", shell.cancels);
        }
    }
}

#[test]
fn a_late_answer_is_dropped() {
    let mut shell = started();
    shell.send(Event::History);
    let mut old = shell.generations.pop().unwrap();
    shell.send(Event::History);
    shell.resolve(&mut old, Err("old".to_owned()));
    assert_eq!(history(&shell).generations, GenerationsState::Loading);
    select(&mut shell, "terra");
    assert_eq!(shell.view().history, None);
}

/// `u`, a clean check, `y`, and the action's end.
fn deploy(shell: &mut Shell, result: ActionResult) {
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    shell.send(Event::UpdateSelected);
    let mut checks = shell.take_preflight();
    shell.resolve(&mut checks, clean_preflight());
    shell.send(Event::ConfirmAnswer(true));
    let mut action = shell.take_action();
    shell.resolve(
        &mut action,
        ActionEnd {
            result,
            exit_code: None,
            summary: Vec::new(),
            explanation: None,
            preview: None,
            switch_lock: None,
        },
    );
}

/// Every machine of [`FLEET`] evaluated and probed, `luna` with an update pending.
fn ready_to_deploy() -> Shell {
    let mut shell = Shell::new();
    shell.start_with(config(), FLEET);
    evaluate_and_probe(&mut shell, &running('0'));
    shell
}

/// Answers a scan: every machine evaluated, the reachable ones answering `probe`.
fn evaluate_and_probe(shell: &mut Shell, probe: &ProbeOutcome) {
    let mut eval = shell.take_eval();
    for name in ["broken", "luna", "mac", "terra"] {
        let pending = path('1', "nixos-system-new");
        shell.eval_item(&mut eval, name, evaluated(name, &pending));
    }
    shell.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for name in ["luna", "mac", "terra"] {
        shell.probe(name, probe.clone());
    }
    select(shell, "luna");
}

#[test]
fn what_a_successful_update_made_is_what_the_machine_says_next() {
    let mut shell = ready_to_deploy();
    let ids = open(&mut shell);
    deploy(&mut shell, ActionResult::Succeeded);
    assert!(shell.view().history.is_none(), "the machine is read again");
    assert!(ids.iter().all(|id| shell.cancels.contains(id)));
    assert_eq!(shell.made.len(), 0, "not before the machine answers");
    shell.probe("luna", confirmed());
    assert_eq!(shell.made.len(), 1);
    let note = &shell.made[0];
    assert_eq!(note.machine, "luna");
    assert_eq!(
        note.system,
        StorePath::new(path('1', "nixos-system-new")).unwrap()
    );
    assert_eq!(note.revision.as_deref(), Some("abc1234"));
}

#[test]
fn a_note_names_the_deploy_it_is_of() {
    let mut shell = ready_to_deploy();
    deploy(&mut shell, ActionResult::Succeeded);
    let first = *shell.issued_actions.last().expect("one action");
    shell.probe("luna", confirmed());
    assert_eq!(shell.made[0].action, first);
}

#[test]
fn another_system_than_the_confirmed_one_or_none_records_nothing() {
    for result in [ActionResult::Succeeded, ActionResult::Failed] {
        let mut shell = ready_to_deploy();
        deploy(&mut shell, result);
        shell.probe("luna", running('9'));
        assert_eq!(shell.made.len(), 0, "{result:?}");
    }

    let mut shell = ready_to_deploy();
    deploy(&mut shell, ActionResult::Succeeded);
    shell.probe("luna", unreachable("rebooting"));
    assert_eq!(shell.made.len(), 0);
}

/// The system the update of [`ready_to_deploy`] is confirmed for.
fn confirmed() -> ProbeOutcome {
    observed(
        &path('1', "nixos-system-new"),
        "configuration_revision=abc1234\n",
    )
}

#[test]
fn an_update_that_failed_but_switched_is_recorded_a_refused_or_cancelled_one_is_not() {
    for (result, recorded) in [
        (ActionResult::Failed, 1),
        (ActionResult::TimedOut, 1),
        (ActionResult::Refused, 0),
        (ActionResult::Cancelled, 0),
    ] {
        let mut shell = ready_to_deploy();
        deploy(&mut shell, result);
        // A refused or cancelled one is probed again too.
        shell.probe("luna", confirmed());
        assert_eq!(shell.made.len(), recorded, "{result:?}");
    }
}

#[test]
fn a_failed_update_of_a_machine_that_ran_it_already_records_nothing() {
    let mut shell = ready_to_deploy();
    shell.send(Event::Refresh);
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(FLEET)));
    evaluate_and_probe(&mut shell, &confirmed());
    deploy(&mut shell, ActionResult::Failed);
    shell.probe("luna", confirmed());
    assert_eq!(shell.made.len(), 0);
}

#[test]
fn a_refresh_or_the_next_action_forgets_a_deploy_not_yet_seen() {
    let mut shell = ready_to_deploy();
    deploy(&mut shell, ActionResult::Succeeded);
    shell.send(Event::Refresh);
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(FLEET)));
    shell.probes.retain(|p| p.operation.machine == "luna");
    let mut probe = shell.probes.pop().expect("the new scan's probe");
    shell.resolve(&mut probe, confirmed());
    assert_eq!(shell.made.len(), 0, "a refresh came first");

    let mut shell = ready_to_deploy();
    deploy(&mut shell, ActionResult::Succeeded);
    // A reboot before the machine answers: what it runs next is the reboot's.
    shell.send(Event::RebootSelected);
    for c in "luna".chars() {
        shell.send(Event::ConfirmChar(c));
    }
    shell.send(Event::ConfirmSubmit);
    let mut reboot = shell.take_action();
    shell.resolve(
        &mut reboot,
        ActionEnd {
            result: ActionResult::Refused,
            exit_code: None,
            summary: Vec::new(),
            explanation: None,
            preview: None,
            switch_lock: None,
        },
    );
    // The last probe asked for: the one before it was cancelled, and its answer is not read.
    let mut probe = shell.probes.pop().expect("read again after the reboot");
    assert_eq!(probe.operation.machine, "luna");
    shell.resolve(&mut probe, confirmed());
    assert_eq!(shell.made.len(), 0, "the machine was read again first");
}

#[test]
fn h_leaves_the_journal_view_and_ends_its_ssh() {
    let mut shell = started();
    shell.send(Event::Refresh);
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(FLEET)));
    shell.probes.retain(|p| p.operation.machine == "luna");
    let mut probe = shell.probes.pop().unwrap();
    shell.resolve(
        &mut probe,
        observed(
            &path('0', "nixos-system-now"),
            "failed_units=[{\"unit\":\"a.service\"}]\n",
        ),
    );
    select(&mut shell, "luna");
    shell.send(Event::Journal);
    let journal = shell.journals.pop().expect("asked").operation.id;
    shell.send(Event::History);
    assert_eq!(shell.view().journal, None);
    assert!(shell.cancels.contains(&journal));
}

/// The end of an update is told (AUS-14) and what it made is recorded, from the same answer.
#[test]
fn an_update_that_ends_is_told_and_what_it_made_is_recorded() {
    for (result, outcome) in [
        (ActionResult::Succeeded, Outcome::Succeeded),
        (ActionResult::Failed, Outcome::Failed),
    ] {
        let mut shell = ready_to_deploy();
        deploy(&mut shell, result);
        let told: Vec<_> = shell.notifications.iter().map(|n| &n.message).collect();
        assert_eq!(
            told,
            [&Message::Ended {
                action: Told::Update,
                machine: "luna".to_owned(),
                outcome,
            }]
        );
        shell.probe("luna", confirmed());
        assert_eq!(shell.made.len(), 1, "{result:?}");
    }
}

#[test]
fn a_late_timeline_answer_is_dropped() {
    let mut shell = started();
    shell.send(Event::History);
    let mut old = shell.timelines.pop().unwrap();
    shell.send(Event::History);
    shell.resolve(&mut old, Err("old".to_owned()));
    assert_eq!(history(&shell).timeline, TimelineState::Loading);
}

#[test]
fn a_second_probe_does_not_record_the_deploy_again() {
    let mut shell = ready_to_deploy();
    deploy(&mut shell, ActionResult::Succeeded);
    shell.probe("luna", confirmed());
    assert_eq!(shell.made.len(), 1);
    shell.send(Event::Refresh);
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(FLEET)));
    shell.probe("luna", confirmed());
    assert_eq!(shell.made.len(), 1);
}
