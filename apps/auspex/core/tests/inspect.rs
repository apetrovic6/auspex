//! The config inspector through the core: what is asked of the evaluator, and what is given up.

mod support;

use auspex_core::effects::{InspectOp, InspectRequest};
use auspex_core::{Event, InspectEvent};
use auspex_domain::inspect::compare::{Compared, Verdict};
use auspex_domain::inspect::files::{FileList, FileRows, Found, Module, RowFound, What};
use auspex_domain::inspect::{Answer, Loaded, Value};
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
    opened_at(0)
}

fn opened_at(row: usize) -> (Shell, Request<InspectRequest>) {
    let mut shell = Shell::new();
    shell.start_with(bare_config(), THREE);
    shell.send(Event::MoveDown(row));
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

/// The question a comparison has out, and which machine it is about.
fn compared(shell: &mut Shell) -> (Request<InspectRequest>, String) {
    let asked = take(shell);
    let InspectOp::Compare { machine, .. } = &asked.operation.op else {
        panic!("not a comparison: {:?}", asked.operation.op);
    };
    let machine = machine.clone();
    (asked, machine)
}

fn found(shell: &mut Shell, request: &mut Request<InspectRequest>, text: &str) {
    let answer = Answer {
        source: None,
        node: Ok(Value::Compared(Box::new(Compared::Value {
            text: text.to_owned(),
            rootless: None,
            secret: false,
        }))),
        loaded: Some(Loaded {
            repl: 1,
            fingerprint: Some("a".to_owned()),
        }),
    };
    shell.resolve(request, answer);
}

fn verdicts(shell: &Shell) -> Vec<Verdict> {
    let inspector = shell.view().inspector.expect("the inspector");
    let compare = inspector.compare.expect("the comparison");
    compare.rows.iter().map(|r| r.verdict).collect()
}

/// The inspector with its cursor on `a`, the tree's next node out, and `c` pressed.
fn comparing() -> (Shell, Request<InspectRequest>) {
    comparing_at(0)
}

/// The same, on the machine this many rows down the list.
fn comparing_at(row: usize) -> (Shell, Request<InspectRequest>) {
    let (mut shell, child) = opened_at(row);
    send(&mut shell, InspectEvent::Move(1));
    send(&mut shell, InspectEvent::Compare);
    (shell, child)
}

#[test]
fn c_asks_one_machine_at_a_time_the_one_shown_first() {
    let (mut shell, child) = comparing_at(2);
    // The node the tree had out goes on beside it; the tree asks nothing new meanwhile.
    assert_eq!(shell.cancels, []);
    let mut first = take(&mut shell);
    let InspectOp::Compare {
        machine,
        path,
        reveal,
        ..
    } = first.operation.op.clone()
    else {
        panic!("not a comparison");
    };
    assert_eq!(auspex_domain::inspect::show_path("c", &path), "c.a");
    assert!(!reveal);
    let shown = shell.view().inspector.unwrap().machine;
    assert_eq!(machine, shown);
    found(&mut shell, &mut first, "1");
    let (mut second, other) = compared(&mut shell);
    assert_ne!(other, shown);
    found(&mut shell, &mut second, "2");
    let (mut third, _) = compared(&mut shell);
    found(&mut shell, &mut third, "1");
    assert_eq!(shell.inspects.len(), 0);
    assert_eq!(
        verdicts(&shell),
        [Verdict::Reference, Verdict::Differs, Verdict::Equal]
    );
    drop(child);
}

#[test]
fn x_skips_esc_goes_back_and_closing_cancels() {
    let (mut shell, _child) = comparing();
    let (first, _) = compared(&mut shell);
    send(&mut shell, InspectEvent::GiveUp);
    assert_eq!(shell.cancels, [first.operation.id]);
    let (second, _) = compared(&mut shell);
    send(&mut shell, InspectEvent::Back);
    assert_eq!(shell.cancels, [first.operation.id, second.operation.id]);
    assert!(shell.view().inspector.unwrap().compare.is_none());
    assert_eq!(shell.inspects.len(), 0, "the tree's node is still out");

    send(&mut shell, InspectEvent::Compare);
    let (third, _) = compared(&mut shell);
    send(&mut shell, InspectEvent::Close);
    assert!(shell.cancels.contains(&third.operation.id));
}

#[test]
fn c_on_the_root_compares_nothing() {
    let (mut shell, _child) = opened();
    send(&mut shell, InspectEvent::Compare);
    assert!(
        shell.view().inspector.unwrap().compare.is_none(),
        "the root is no option"
    );
    let inspector = shell.view().inspector.unwrap();
    assert!(inspector.notice.unwrap().contains("move to one"));
}

const REVISION: &str = "1234567890123456789012345678901234567890";

/// The comparison open with the reference answered, the second machine's question out, and the
/// cursor this many rows down; every machine's probe has `revision`.
fn compared_with(revision: &str, down: isize) -> (Shell, Request<InspectRequest>, String) {
    let (mut shell, _child) = opened();
    for m in ["terra", "luna", "sol"] {
        shell.probe(
            m,
            observed(
                &path('a', "nixos-system-old"),
                &format!("configuration_revision={revision}\n"),
            ),
        );
    }
    send(&mut shell, InspectEvent::Move(1));
    send(&mut shell, InspectEvent::Compare);
    let (mut first, _) = compared(&mut shell);
    found(&mut shell, &mut first, "1");
    let (second, other) = compared(&mut shell);
    send(&mut shell, InspectEvent::Move(down));
    (shell, second, other)
}

#[test]
fn d_leaves_the_machines_run_for_the_one_under_the_cursor_and_comes_back() {
    let (mut shell, second, other) = compared_with(REVISION, 1);
    send(&mut shell, InspectEvent::Deployed);
    assert_eq!(shell.cancels, [second.operation.id]);
    let look = take(&mut shell);
    let InspectOp::Compare {
        machine,
        at,
        look: only,
        reveal,
        ..
    } = look.operation.op.clone()
    else {
        panic!("not a question of D");
    };
    assert_eq!(machine, other);
    assert_eq!(at.expect("the commit").id(), REVISION);
    assert!(only && !reveal);
    let view = shell.view().inspector.unwrap().compare.unwrap();
    assert!(view.deployed);
    assert_eq!(view.title, format!("{other} at 12345678: config.a"));

    // `D` again, or Esc, is back at the machines, whose run goes on.
    for back in [InspectEvent::Deployed, InspectEvent::Back] {
        shell.cancels.clear();
        let id = if back == InspectEvent::Back {
            send(&mut shell, InspectEvent::Deployed);
            take(&mut shell).operation.id
        } else {
            look.operation.id
        };
        send(&mut shell, back);
        assert!(shell.cancels.contains(&id));
        let view = shell.view().inspector.unwrap().compare.unwrap();
        assert!(!view.deployed);
        assert_eq!(view.cursor, 1);
        let (_again, asked) = compared(&mut shell);
        assert_eq!(asked, other);
    }
}

#[test]
fn d_refuses_in_the_option_diffs_words() {
    for (revision, words) in [
        ("", "the machine records no configuration revision"),
        (
            "main",
            "the machine's configuration revision is not a commit",
        ),
        (
            "1234567890123456789012345678901234567890-dirty",
            "it was deployed from a tree with uncommitted changes",
        ),
    ] {
        let (mut shell, _second, _) = compared_with(revision, 0);
        send(&mut shell, InspectEvent::Deployed);
        assert_eq!(shell.inspects.len(), 0, "nothing is asked");
        let view = shell.view().inspector.unwrap().compare.unwrap();
        assert_eq!(view.detail, [words]);
        assert_eq!(view.note.as_deref(), Some("cannot compare"));
    }
    let (mut shell, _child) = comparing();
    send(&mut shell, InspectEvent::Deployed);
    let view = shell.view().inspector.unwrap().compare.unwrap();
    assert_eq!(view.detail, ["the machine was not observed"]);
}

#[test]
fn d_outside_a_comparison_does_nothing_and_closing_cancels_it() {
    let (mut shell, _child) = opened();
    send(&mut shell, InspectEvent::Deployed);
    assert!(shell.view().inspector.unwrap().compare.is_none());
    assert_eq!(shell.inspects.len(), 0);

    let (mut shell, _second, _) = compared_with(REVISION, 0);
    send(&mut shell, InspectEvent::Deployed);
    let look = take(&mut shell);
    send(&mut shell, InspectEvent::Close);
    assert!(shell.cancels.contains(&look.operation.id));
}

#[test]
fn d_refuses_a_mac() {
    let mut shell = Shell::new();
    shell.start_with(
        bare_config(),
        r#"{
          "luna": {"deploy": {"targetHost": "root@192.168.1.11"}},
          "mini": {"machineClass": "darwin", "deploy": {"targetHost": "root@192.168.1.13"}}
        }"#,
    );
    for m in ["luna", "mini"] {
        shell.probe(
            m,
            observed(
                &path('a', "nixos-system-old"),
                &format!("configuration_revision={REVISION}\n"),
            ),
        );
    }
    send(&mut shell, InspectEvent::Open);
    let mut root = take(&mut shell);
    shell.resolve(
        &mut root,
        Answer {
            source: None,
            node: Ok(Value::Set {
                total: 1,
                names: vec!["a".to_owned()],
            }),
            loaded: None,
        },
    );
    send(&mut shell, InspectEvent::Move(1));
    send(&mut shell, InspectEvent::Compare);
    shell.inspects.clear();
    send(&mut shell, InspectEvent::Move(1));
    send(&mut shell, InspectEvent::Deployed);
    let view = shell.view().inspector.unwrap().compare.unwrap();
    assert!(view.title.starts_with("mini:"), "{}", view.title);
    assert_eq!(view.detail, ["nix-darwin machines are not supported"]);
    assert_eq!(shell.inspects.len(), 0, "nothing is asked of a Mac");
}
