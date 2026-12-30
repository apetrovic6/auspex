//! The vars tab through the core: when it is asked for and when it is dropped. Requests are
//! resolved by hand.

mod support;

use auspex_core::effects::{ActionEnd, ActionResult, EvalAnswer};
use auspex_core::{Config, Event, RequestId, VarsState, VarsView};
use auspex_domain::vars::{Findings, Listing, VarsReport, join};
use support::*;

const FLEET: &str = r#"{
  "terra": {"deploy": {"targetHost": "root@192.168.1.10"}},
  "luna":  {"deploy": {"targetHost": "root@192.168.1.11"}},
  "mac":   {"deploy": {"targetHost": "admin@192.168.1.12"}, "machineClass": "darwin"}
}"#;

fn select(shell: &mut Shell, name: &str) {
    shell.send(Event::Search(name.to_owned()));
}

fn started() -> Shell {
    let mut shell = Shell::new();
    shell.start_with(bare_config(), FLEET);
    select(&mut shell, "luna");
    shell
}

fn tab(shell: &Shell) -> VarsView {
    shell.view().vars.expect("the tab is open")
}

fn report() -> VarsReport {
    join(Ok(Findings::default()), Ok(Listing::default()))
}

fn take(shell: &mut Shell) -> crux_core::Request<auspex_core::VarsRequest> {
    assert_eq!(shell.vars.len(), 1);
    shell.vars.pop().unwrap()
}

#[test]
fn asked_only_when_opened_and_answered_once() {
    let mut shell = started();
    // A scan, its answers and a refresh ask for no vars: what `--json` runs is exactly these.
    shell.send(Event::Refresh);
    assert!(shell.vars.is_empty());
    assert_eq!(shell.view().vars, None);

    let mut shell = started();
    shell.send(Event::Vars);
    assert_eq!(tab(&shell).state, VarsState::Loading);
    let mut request = take(&mut shell);
    let op = request.operation.clone();
    assert_eq!(op.machine, "luna");
    assert_ne!(op.flake, "");
    shell.resolve(&mut request, Ok(report()));
    assert_eq!(tab(&shell).state, VarsState::Read(report()));
    assert_eq!(shell.cancels, [] as [RequestId; 0]);
}

#[test]
fn closing_asking_again_refreshing_and_moving_cancel_it() {
    for (event, open) in [
        (Event::VarsClose, false),
        (Event::Vars, true),
        (Event::Refresh, false),
        (Event::Search("terra".to_owned()), false),
        (Event::MoveBottom, false),
        (Event::Terminate, false),
    ] {
        let mut shell = started();
        shell.send(Event::Vars);
        let mut first = take(&mut shell);
        let id: RequestId = first.operation.id;
        let what = format!("{event:?}");
        shell.send(event);
        assert!(shell.cancels.contains(&id), "{what}");
        assert_eq!(shell.view().vars.is_some(), open, "{what}");
        // The old answer, if it comes all the same, is not shown.
        shell.resolve(&mut first, Err("stale".to_owned()));
        match shell.view().vars {
            Some(v) => assert_eq!(v.state, VarsState::Loading, "{what}"),
            None => assert!(!open, "{what}"),
        }
    }
}

/// Act mode, luna evaluated to a new system and probed: `u` can be pressed.
fn ready_to_update() -> Shell {
    let mut shell = Shell::new();
    let config = Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        ..Config::default()
    };
    shell.start_with(config, THREE);
    let mut eval = shell.take_eval();
    for m in ["luna", "sol", "terra"] {
        shell.eval_item(&mut eval, m, evaluated(m, &path('b', m)));
    }
    shell.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ["luna", "sol", "terra"] {
        shell.probe(m, observed(&path('a', m), ""));
    }
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    select(&mut shell, "luna");
    shell
}

#[test]
fn an_update_takes_clan_from_it() {
    let mut shell = ready_to_update();
    shell.send(Event::Vars);
    let mut request = take(&mut shell);
    shell.send(Event::UpdateSelected);
    let mut checks = shell.take_preflight();
    shell.resolve(&mut checks, clean_preflight());
    // Still being asked about: nothing holds clan yet.
    assert_eq!(tab(&shell).state, VarsState::Loading);
    shell.send(Event::ConfirmAnswer(true));
    assert_eq!(shell.actions.len(), 1);
    assert!(shell.cancels.contains(&request.operation.id));
    assert_eq!(tab(&shell).state, VarsState::Busy);
    shell.resolve(&mut request, Ok(report()));
    assert_eq!(tab(&shell).state, VarsState::Busy);
    // And nothing is asked while it runs, however often.
    shell.send(Event::Vars);
    assert_eq!(tab(&shell).state, VarsState::Busy);
    assert!(shell.vars.is_empty());
}

#[test]
fn only_a_running_update_holds_clan() {
    let mut shell = ready_to_update();
    shell.send(Event::BuildSelected);
    assert_eq!(shell.actions.len(), 1, "a build is running");
    shell.send(Event::Vars);
    assert_eq!(tab(&shell).state, VarsState::Loading);

    let mut shell = ready_to_update();
    shell.send(Event::UpdateSelected);
    let mut checks = shell.take_preflight();
    shell.resolve(&mut checks, clean_preflight());
    shell.send(Event::ConfirmAnswer(true));
    let mut update = shell.take_action();
    shell.resolve(
        &mut update,
        ActionEnd {
            result: ActionResult::Failed,
            exit_code: Some(1),
            summary: Vec::new(),
            explanation: None,
            preview: None,
            switch_lock: None,
        },
    );
    shell.send(Event::Vars);
    assert_eq!(tab(&shell).state, VarsState::Loading);
}
