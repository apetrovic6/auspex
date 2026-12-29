//! The config inspector through the core: what is asked of the evaluator, and what is given up.

mod support;

use auspex_core::effects::{InspectOp, InspectRequest};
use auspex_core::{Event, InspectEvent};
use auspex_domain::inspect::{Answer, Value};
use crux_core::Request;
use support::*;

fn send(shell: &mut Shell, event: InspectEvent) {
    shell.send(Event::Inspect(event));
}

/// The only request out, taken.
fn take(shell: &mut Shell) -> Request<InspectRequest> {
    assert_eq!(shell.inspects.len(), 1);
    shell.inspects.pop().unwrap()
}

/// The inspector open on a machine, its root answered and the first child being evaluated.
fn opened() -> (Shell, Request<InspectRequest>) {
    let mut shell = Shell::new();
    shell.start_with(bare_config(), THREE);
    send(&mut shell, InspectEvent::Open);
    let mut root = take(&mut shell);
    let answer = Answer {
        source: None,
        node: Ok(Value::Set {
            total: 2,
            names: vec!["a".to_owned(), "b".to_owned()],
        }),
        loaded: None,
    };
    shell.resolve(&mut root, answer);
    let child = take(&mut shell);
    (shell, child)
}

#[test]
fn closing_the_parent_cancels_the_running_request() {
    let (mut shell, child) = opened();
    assert_eq!(shell.cancels, []);
    send(&mut shell, InspectEvent::Collapse);
    assert_eq!(shell.cancels, [child.operation.id]);
    assert_eq!(shell.inspects.len(), 0);
}

#[test]
fn giving_up_cancels_and_goes_on_with_the_next() {
    let (mut shell, child) = opened();
    send(&mut shell, InspectEvent::GiveUp);
    assert_eq!(shell.cancels, [child.operation.id]);
    let next = take(&mut shell);
    let InspectOp::Eval { path, .. } = next.operation.op else {
        panic!("not an evaluation");
    };
    assert_eq!(auspex_domain::inspect::show_path("c", &path), "c.b");
}
