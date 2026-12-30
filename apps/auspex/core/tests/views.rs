//! The four views of one machine, `J` (journal), `H` (history), `v` (vars) and `i` (inspector):
//! at most one is
//! open, what another one asked for is cancelled, and everything that drops one drops each.

mod support;

use auspex_core::effects::{ActionEnd, ActionResult, EvalAnswer, InspectOp};
use auspex_core::{Config, Event, InspectEvent, RequestId, ViewModel};
use support::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    Journal,
    History,
    Vars,
    Inspect,
}

const VIEWS: [View; 4] = [View::Journal, View::History, View::Vars, View::Inspect];

fn which(view: &ViewModel) -> Vec<View> {
    [
        view.journal.is_some().then_some(View::Journal),
        view.history.is_some().then_some(View::History),
        view.vars.is_some().then_some(View::Vars),
        view.inspector.is_some().then_some(View::Inspect),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Act mode, three machines evaluated to a new system; luna is selected and has a failed unit.
fn ready() -> Shell {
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
    let failed = "failed_units=[{\"unit\":\"a.service\"}]\n";
    for m in ["luna", "sol", "terra"] {
        shell.probe(m, observed(&path('a', m), failed));
    }
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    shell.send(Event::Search("luna".to_owned()));
    shell
}

/// Opens `view`; the ids of what it asked for.
fn open(shell: &mut Shell, view: View) -> Vec<RequestId> {
    shell.send(match view {
        View::Journal => Event::Journal,
        View::History => Event::History,
        View::Vars => Event::Vars,
        View::Inspect => Event::Inspect(InspectEvent::Open),
    });
    let ids: Vec<RequestId> = match view {
        View::Journal => shell.journals.drain(..).map(|r| r.operation.id).collect(),
        View::History => shell
            .timelines
            .drain(..)
            .map(|r| r.operation.id)
            .chain(shell.generations.drain(..).map(|r| r.operation.id))
            .collect(),
        View::Vars => shell.vars.drain(..).map(|r| r.operation.id).collect(),
        View::Inspect => shell.inspects.drain(..).map(|r| r.operation.id).collect(),
    };
    assert!(!ids.is_empty(), "{view:?} asked for nothing");
    ids
}

/// Its requests cancelled and, for the inspector, its evaluator told to end.
fn all_cancelled(shell: &Shell, view: View, ids: &[RequestId], what: &str) {
    if view == View::Inspect {
        assert!(
            shell
                .inspects
                .iter()
                .any(|r| r.operation.op == InspectOp::Close),
            "{what}: the evaluator is left running"
        );
    }
    for id in ids {
        assert!(shell.cancels.contains(id), "{what}: {:?}", shell.cancels);
    }
}

#[test]
fn opening_one_closes_the_other_and_leaves_no_request_of_it() {
    for first in VIEWS {
        for second in VIEWS.into_iter().filter(|v| *v != first) {
            let mut shell = ready();
            let old = open(&mut shell, first);
            let new = open(&mut shell, second);
            let what = format!("{second:?} over {first:?}");
            assert_eq!(which(&shell.view()), [second], "{what}");
            all_cancelled(&shell, first, &old, &what);
            assert!(
                new.iter().all(|id| !shell.cancels.contains(id)),
                "{what}: the new one's requests are out"
            );
        }
    }
}

#[test]
fn a_refresh_a_new_selection_and_quitting_drop_each_alike() {
    for view in VIEWS {
        for event in [
            Event::Refresh,
            Event::Search("terra".to_owned()),
            Event::MoveBottom,
            Event::Terminate,
        ] {
            let mut shell = ready();
            let ids = open(&mut shell, view);
            let what = format!("{event:?} with {view:?} open");
            shell.send(event);
            assert_eq!(which(&shell.view()), [], "{what}");
            all_cancelled(&shell, view, &ids, &what);
        }
    }
}

#[test]
fn an_update_that_ends_drops_each_alike() {
    for view in VIEWS {
        let mut shell = ready();
        let ids = open(&mut shell, view);
        shell.send(Event::UpdateSelected);
        let mut checks = shell.take_preflight();
        shell.resolve(&mut checks, clean_preflight());
        shell.send(Event::ConfirmAnswer(true));
        let mut update = shell.take_action();
        shell.resolve(
            &mut update,
            ActionEnd {
                result: ActionResult::Succeeded,
                exit_code: Some(0),
                summary: Vec::new(),
                explanation: None,
                preview: None,
                switch_lock: None,
            },
        );
        let what = format!("an update with {view:?} open");
        assert_eq!(which(&shell.view()), [], "{what}");
        all_cancelled(&shell, view, &ids, &what);
    }
}
