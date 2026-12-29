//! A machine's history through the core: when it is asked for, when it is dropped, and what a
//! deploy made. Requests are resolved by hand.

mod support;

use auspex_core::effects::{ActionEnd, ActionResult, EvalAnswer};
use auspex_core::{
    Config, Event, GENERATIONS_TIMEOUT_SECONDS, GenerationsState, HistoryView, TimelineState,
};
use auspex_domain::history::Timeline;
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
        },
    );
}

/// Every machine of [`FLEET`] evaluated and probed, `luna` with an update pending.
fn ready_to_deploy() -> Shell {
    let mut shell = Shell::new();
    shell.start_with(config(), FLEET);
    let mut eval = shell.take_eval();
    for name in ["broken", "luna", "mac", "terra"] {
        let pending = path('1', "nixos-system-new");
        shell.eval_item(&mut eval, name, evaluated(name, &pending));
    }
    shell.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for name in ["luna", "mac", "terra"] {
        shell.probe(name, running('0'));
    }
    select(&mut shell, "luna");
    shell
}

#[test]
fn what_a_successful_update_made_is_what_the_machine_says_next() {
    let mut shell = ready_to_deploy();
    let ids = open(&mut shell);
    deploy(&mut shell, ActionResult::Succeeded);
    assert!(shell.view().history.is_none(), "the machine is read again");
    assert!(ids.iter().all(|id| shell.cancels.contains(id)));
    assert_eq!(shell.made.len(), 0, "not before the machine answers");
    shell.probe("luna", running('1'));
    assert_eq!(shell.made.len(), 1);
    let note = &shell.made[0];
    assert_eq!(note.machine, "luna");
    assert_eq!(
        note.system,
        StorePath::new(path('1', "nixos-system-now")).unwrap()
    );
    assert_eq!(note.revision.as_deref(), Some("abc1234"));
}

#[test]
fn a_failed_update_or_a_silent_machine_records_nothing() {
    let mut shell = ready_to_deploy();
    deploy(&mut shell, ActionResult::Failed);
    shell.probe("luna", running('1'));
    assert_eq!(shell.made.len(), 0);

    let mut shell = ready_to_deploy();
    deploy(&mut shell, ActionResult::Succeeded);
    shell.probe("luna", unreachable("rebooting"));
    assert_eq!(shell.made.len(), 0);
}
