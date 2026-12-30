//! The config inspector through the core: what is asked of the evaluator, and what is given up.

mod support;

use auspex_core::effects::{InspectOp, InspectRequest};
use auspex_core::{Event, InspectEvent};
use auspex_domain::inspect::files::{FileList, FileRows, Found, Module, RowFound, What};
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

#[test]
fn the_panel_waits_for_the_node_out_goes_first_and_is_cancelled_on_close() {
    let (mut shell, mut child) = opened();
    send(&mut shell, InspectEvent::Origin);
    assert_eq!(shell.inspects.len(), 0, "one request at a time");
    let answer = Answer {
        source: None,
        node: Ok(Value::Scalar("1".to_owned())),
        loaded: None,
    };
    shell.resolve(&mut child, answer);
    let asked = take(&mut shell);
    let InspectOp::Origin { path, reveal, .. } = &asked.operation.op else {
        panic!("not the panel's question");
    };
    assert!(path.is_empty() && *reveal);
    send(&mut shell, InspectEvent::CloseOrigin);
    assert_eq!(shell.cancels, [asked.operation.id]);
    let next = take(&mut shell);
    assert!(matches!(next.operation.op, InspectOp::Eval { .. }));
}

#[test]
fn leaving_cancels_what_runs_and_not_the_close_itself() {
    let (mut shell, child) = opened();
    send(&mut shell, InspectEvent::Close);
    assert_eq!(shell.cancels, [child.operation.id]);
    let close = take(&mut shell);
    assert_eq!(close.operation.op, InspectOp::Close);
    assert!(!shell.cancels.contains(&close.operation.id));
}

#[test]
fn r_in_the_panel_asks_the_panel_again() {
    let (mut shell, mut child) = opened();
    send(&mut shell, InspectEvent::GiveUp);
    let _ = (take(&mut shell), &mut child);
    send(&mut shell, InspectEvent::GiveUp);
    shell.inspects.clear();
    send(&mut shell, InspectEvent::Origin);
    let mut asked = take(&mut shell);
    assert!(matches!(asked.operation.op, InspectOp::Origin { .. }));
    shell.resolve(&mut asked, Answer::failed("no"));
    shell.inspects.clear();
    send(&mut shell, InspectEvent::Again);
    let again = take(&mut shell);
    assert!(matches!(again.operation.op, InspectOp::Origin { .. }));
}

#[test]
fn the_files_view_asks_one_thing_at_a_time_and_leaving_it_cancels_a_walk() {
    let (mut shell, mut child) = opened();
    send(&mut shell, InspectEvent::Files);
    assert_eq!(shell.inspects.len(), 0, "one request at a time");
    let answer = Answer {
        source: None,
        node: Ok(Value::Scalar("1".to_owned())),
        loaded: None,
    };
    shell.resolve(&mut child, answer);
    let asked = take(&mut shell);
    let InspectOp::Files { what, .. } = &asked.operation.op else {
        panic!("not a question about files");
    };
    assert_eq!(*what, What::Files);
    send(&mut shell, InspectEvent::Back);
    assert_eq!(shell.cancels, [asked.operation.id]);
    let next = take(&mut shell);
    assert!(matches!(next.operation.op, InspectOp::Eval { .. }));
}

#[test]
fn a_secret_rows_mark_is_asked_with_errors_hidden() {
    let (mut shell, mut child) = opened();
    send(&mut shell, InspectEvent::Files);
    let scalar = Answer {
        source: None,
        node: Ok(Value::Scalar("1".to_owned())),
        loaded: None,
    };
    shell.resolve(&mut child, scalar);
    let mut list = take(&mut shell);
    let files = FileList {
        modules: vec![Module {
            file: "/f/a.nix".to_owned(),
            inline: false,
            declares: false,
        }],
        ..FileList::default()
    };
    let answer = |node| Answer {
        source: None,
        node: Ok(node),
        loaded: None,
    };
    shell.resolve(&mut list, answer(Value::Files(Box::new(files))));
    // The tree goes on behind the list until a file is chosen.
    let mut node = take(&mut shell);
    shell.resolve(&mut node, answer(Value::Scalar("2".to_owned())));
    send(&mut shell, InspectEvent::Expand);
    let mut rows = take(&mut shell);
    let found = FileRows {
        modules: 1,
        rows: vec![RowFound {
            path: vec!["password".to_owned()],
            found: Found::Option,
        }],
        ..FileRows::default()
    };
    shell.resolve(&mut rows, answer(Value::FileRows(Box::new(found))));
    let mark = take(&mut shell);
    let InspectOp::Files { reveal, .. } = &mark.operation.op else {
        panic!("not a question about files");
    };
    assert!(!reveal);
}
