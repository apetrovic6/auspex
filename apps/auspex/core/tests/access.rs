//! The option diff in the core (AUS-22): when it is asked for, what the dialog and the diff
//! view say while it is out and once it is in, and that it only ever adds a requirement.

mod support;

use std::collections::BTreeSet;

use auspex_core::effects::{EvalAnswer, PreflightAnswer};
use auspex_core::{Config, ConfirmKind, ConfirmView, Event};
use auspex_domain::access::{AccessConfig, OPTIONS, parse_config};
use serde_json::{Value, json};
use support::{HEAD_A, HEAD_B, Shell, clean_preflight, evaluated, observed, path};

type Sides = Result<(AccessConfig, AccessConfig, Option<String>), String>;

fn config(public: &[&str]) -> Config {
    Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        preflight_timeout_seconds: 90,
        access_check: true,
        public_machines: public
            .iter()
            .map(|m| (*m).to_owned())
            .collect::<BTreeSet<_>>(),
        ..Config::default()
    }
}

const FLEET: &str = r#"{
  "luna":  {"deploy": {"targetHost": "root@192.168.1.11"}},
  "sol":   {"deploy": {"targetHost": "root@192.168.1.12"}}
}"#;

fn new(m: &str) -> String {
    path('b', &format!("nixos-system-{m}-new"))
}

/// luna and sol with an update pending, deployed from `revision`, luna selected, act mode on.
fn ready_from(config: Config, revision: &str) -> Shell {
    let mut s = Shell::new();
    s.start_with(config, FLEET);
    let mut eval = s.take_eval();
    for m in ["luna", "sol"] {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ["luna", "sol"] {
        let old = path('a', &format!("nixos-system-{m}-old"));
        s.probe(
            m,
            observed(&old, &format!("configuration_revision={revision}\n")),
        );
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s
}

fn ready(config: Config) -> Shell {
    ready_from(config, HEAD_A)
}

fn side(port: u16, name_server: &str) -> AccessConfig {
    let mut all: serde_json::Map<String, Value> = OPTIONS
        .iter()
        .map(|(n, _)| ((*n).to_owned(), json!({ "absent": true })))
        .collect();
    for (name, v) in [
        ("services.openssh.enable", json!(true)),
        ("services.openssh.ports", json!([port])),
        ("networking.firewall.enable", json!(false)),
        ("networking.nameservers", json!([name_server])),
    ] {
        all.insert(name.to_owned(), json!({ "v": v }));
    }
    parse_config(&Value::Object(all).to_string()).unwrap()
}

#[expect(clippy::unnecessary_wraps, reason = "what the shell answers")]
fn lockout() -> Sides {
    Ok((side(22, "a"), side(2222, "a"), Some(HEAD_A.to_owned())))
}

#[expect(clippy::unnecessary_wraps, reason = "what the shell answers")]
fn harmless() -> Sides {
    Ok((side(22, "a"), side(22, "b"), Some(HEAD_A.to_owned())))
}

fn preflight_in(s: &mut Shell, answer: PreflightAnswer) -> ConfirmView {
    let mut r = s.take_preflight();
    s.tree_answer.clone_from(&answer.tree);
    s.resolve(&mut r, answer);
    s.view().confirm.expect("a dialog")
}

fn dialog(s: &mut Shell) -> ConfirmView {
    s.send(Event::UpdateSelected);
    preflight_in(s, clean_preflight())
}

fn answer(s: &mut Shell, sides: Sides) {
    assert_eq!(s.accesses.len(), 1, "one comparison outstanding");
    let mut r = s.accesses.remove(0);
    s.resolve(&mut r, sides);
}

fn texts(c: &ConfirmView) -> Vec<&str> {
    c.access.iter().map(|l| l.text.as_str()).collect()
}

fn now(s: &Shell) -> ConfirmView {
    s.view().confirm.expect("a dialog")
}

#[test]
fn the_dialog_asks_as_it_opens_and_says_checking_until_it_is_answered() {
    let mut s = ready(config(&[]));
    assert!(s.accesses.is_empty(), "a scan asks for none");
    let c = dialog(&mut s);
    let op = &s.accesses[0].operation;
    assert_eq!((op.machine.as_str(), op.commit.id()), ("luna", HEAD_A));
    assert_eq!(op.timeout_seconds, 90);
    assert_eq!(c.kind, ConfirmKind::Update);
    assert_eq!(
        texts(&c),
        ["checking the access options (ssh, firewall, network)…"]
    );
    let settled = |s: &Shell| {
        let report = s.view().report;
        report
            .machines
            .iter()
            .map(|m| m.settled)
            .collect::<Vec<_>>()
    };
    let asking = settled(&s);
    answer(&mut s, harmless());
    assert_eq!(asking, settled(&s), "it holds nothing unsettled");
}

#[test]
fn a_lockout_change_asks_for_the_name_and_is_not_red_on_a_private_machine() {
    let mut s = ready(config(&[]));
    let first = dialog(&mut s);
    answer(&mut s, lockout());
    let c = now(&s);
    assert!(c.serial > first.serial, "a new question");
    assert_eq!(c.kind, ConfirmKind::UpdateTyped);
    assert_eq!(texts(&c), ["lockout risk: ssh ports 22 → 2222"]);
    assert!(!c.access[0].alarm);
    assert!(c.question.contains("could lock you out"), "{}", c.question);
    s.send(Event::ConfirmAnswer(true));
    assert!(s.actions.is_empty(), "y is not enough");
    for ch in "luna".chars() {
        s.send(Event::ConfirmChar(ch));
    }
    s.send(Event::ConfirmSubmit);
    assert_eq!(s.actions.len(), 1);
}

#[test]
fn a_lockout_change_on_a_public_machine_is_red() {
    let mut s = ready(config(&["luna"]));
    dialog(&mut s);
    answer(&mut s, lockout());
    let c = now(&s);
    assert!(c.access[0].alarm);
    assert!(c.question.contains("marked public"), "{}", c.question);
}

#[test]
fn a_change_that_is_no_lockout_keeps_y() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, harmless());
    let c = now(&s);
    assert_eq!(c.kind, ConfirmKind::Update);
    assert_eq!(texts(&c), ["1 access option changed (d shows them)"]);
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.actions.len(), 1);
}

/// A comparison that says nothing new never makes a public machine's update easier.
#[test]
fn a_public_machine_keeps_its_typed_name_whatever_the_comparison_says() {
    for sides in [harmless(), Err("no".to_owned())] {
        let mut s = ready(config(&["luna"]));
        assert_eq!(dialog(&mut s).kind, ConfirmKind::UpdateTyped);
        answer(&mut s, sides);
        assert_eq!(now(&s).kind, ConfirmKind::UpdateTyped);
    }
}

#[test]
fn a_failed_comparison_is_said_and_keeps_y() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(
        &mut s,
        Err("the deployed commit 1a2b3c4d is not in the local fleet checkout".to_owned()),
    );
    let c = now(&s);
    assert_eq!(c.kind, ConfirmKind::Update);
    assert_eq!(
        texts(&c),
        [
            "cannot compare the access options: the deployed commit 1a2b3c4d is not in the local \
          fleet checkout"
        ]
    );
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.actions.len(), 1);
}

#[test]
fn what_cannot_be_compared_is_said_at_once_and_nothing_is_asked() {
    let dirty = format!("{HEAD_A}-dirty");
    for (revision, says) in [
        (dirty.as_str(), "uncommitted changes"),
        ("", "no configuration revision"),
        ("nonsense", "not a commit"),
    ] {
        let mut s = ready_from(config(&[]), revision);
        let c = dialog(&mut s);
        assert!(s.accesses.is_empty(), "{revision}");
        let line = &c.access[0].text;
        assert!(
            line.starts_with("cannot compare") && line.contains(says),
            "{line}"
        );
        s.send(Event::ConfirmAnswer(true));
        assert_eq!(s.actions.len(), 1);
    }
}

#[test]
fn a_confirmation_before_the_answer_is_asked_once_more_and_then_goes_ahead() {
    let mut s = ready(config(&[]));
    let first = dialog(&mut s);
    s.send(Event::ConfirmAnswer(true));
    assert!(s.actions.is_empty());
    let again = now(&s);
    assert!(again.serial > first.serial);
    let said = s.view().notice.expect("a notice");
    assert!(said.contains("confirm again"), "{said}");
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.actions.len(), 1);
    assert_eq!(s.cancels.len(), 1, "nobody waits for the comparison now");
}

#[test]
fn an_enter_in_the_typed_dialog_before_the_answer_is_not_enough_either() {
    let mut s = ready(config(&["luna"]));
    dialog(&mut s);
    let type_name = |s: &mut Shell| {
        for ch in "luna".chars() {
            s.send(Event::ConfirmChar(ch));
        }
        s.send(Event::ConfirmSubmit);
    };
    type_name(&mut s);
    assert!(s.actions.is_empty());
    type_name(&mut s);
    assert_eq!(s.actions.len(), 1);
}

/// The answer arriving after the early confirmation still turns the dialog into the typed one.
#[test]
fn a_lockout_that_answers_after_an_early_y_still_asks_for_the_name() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    s.send(Event::ConfirmAnswer(true));
    answer(&mut s, lockout());
    assert_eq!(now(&s).kind, ConfirmKind::UpdateTyped);
    s.send(Event::ConfirmAnswer(true));
    assert!(s.actions.is_empty());
}

#[test]
fn closing_the_dialog_cancels_the_comparison_and_a_late_answer_is_dropped() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    let id = s.accesses[0].operation.id;
    s.send(Event::ConfirmAnswer(false));
    assert_eq!(s.cancels, [id]);
    answer(&mut s, lockout());
    assert!(s.view().confirm.is_none());
    // And nothing of it was kept.
    dialog(&mut s);
    assert_eq!(s.accesses.len(), 1);
}

#[test]
fn a_refresh_cancels_the_comparison() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    let id = s.accesses[0].operation.id;
    s.send(Event::Refresh);
    assert!(s.cancels.contains(&id));
}

#[test]
fn an_answer_is_kept_and_a_failure_is_not() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, Err("no".to_owned()));
    s.send(Event::ConfirmAnswer(false));
    dialog(&mut s);
    answer(&mut s, harmless());
    s.send(Event::ConfirmAnswer(false));
    let c = dialog(&mut s);
    assert!(s.accesses.is_empty(), "known already");
    assert_eq!(texts(&c), ["1 access option changed (d shows them)"]);
}

#[test]
fn the_diff_view_asks_for_it_and_shows_each_change() {
    let mut s = ready(config(&["luna"]));
    s.send(Event::AccessViewOpened);
    let view = s.view().access.expect("a section");
    assert_eq!(view.machine, "luna");
    assert!(view.lines[0].checking && !view.lines[0].lockout);
    answer(&mut s, lockout());
    let lines = s.view().access.unwrap().lines;
    assert_eq!(lines[0].text, "lockout risk: ssh ports 22 → 2222");
    assert!(lines[0].lockout && lines[0].alarm && !lines[0].checking);
    assert_eq!(lines[1].text, "services.openssh.ports: [22] → [2222]");
    assert!(!lines[1].alarm);
    s.send(Event::AccessViewClosed);
    assert!(s.view().access.is_none());
}

#[test]
fn closing_the_diff_view_cancels_what_it_asked_for() {
    let mut s = ready(config(&[]));
    s.send(Event::AccessViewOpened);
    let id = s.accesses[0].operation.id;
    s.send(Event::AccessViewClosed);
    assert_eq!(s.cancels, [id]);
}

/// `U` plans with what is known: it evaluates nothing, names the lockout machine and says
/// what it did not compare.
#[test]
fn update_all_leaves_a_lockout_machine_to_u_and_says_what_it_did_not_compare() {
    let mut s = ready(config(&[]));
    s.send(Event::UpdateAll);
    let lines = now(&s).lines.join("\n");
    assert!(
        lines.contains("access options of 2 of these machines were not compared"),
        "{lines}"
    );
    assert!(s.accesses.is_empty());
    s.send(Event::ConfirmAnswer(false));

    s.send(Event::AccessViewOpened);
    answer(&mut s, lockout());
    s.send(Event::AccessViewClosed);
    s.send(Event::UpdateAll);
    let c = now(&s);
    let lines = c.lines.join("\n");
    assert!(
        lines.contains("skipped luna: lockout risk: ssh ports 22 → 2222: update it with u"),
        "{lines}"
    );
    assert!(lines.contains("update 1 machine:"), "{lines}");
    assert!(lines.contains("of 1 of these machines"), "{lines}");
}

/// The scan again: the pending systems are `pending-…` and the running ones say `revision`.
fn rescan(s: &mut Shell, pending: &str, revision: &str) {
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(support::inventory(FLEET)));
    let mut eval = s.take_eval();
    let system = |m: &str| path('b', &format!("nixos-system-{m}-{pending}"));
    for m in ["luna", "sol"] {
        s.eval_item(&mut eval, m, evaluated(m, &system(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ["luna", "sol"] {
        let old = path('a', &format!("nixos-system-{m}-old"));
        s.probe(
            m,
            observed(&old, &format!("configuration_revision={revision}\n")),
        );
    }
}

fn close(s: &mut Shell) {
    s.send(Event::ConfirmAnswer(false));
}

#[test]
fn an_answer_is_about_one_deployed_commit_and_one_pending_system() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, harmless());
    close(&mut s);
    rescan(&mut s, "new", HEAD_A);
    dialog(&mut s);
    assert!(s.accesses.is_empty(), "the same three: known");
    close(&mut s);
    rescan(&mut s, "newer", HEAD_A);
    dialog(&mut s);
    answer(&mut s, harmless());
    close(&mut s);
    rescan(&mut s, "newer", HEAD_B);
    dialog(&mut s);
    assert_eq!(s.accesses.len(), 1, "another deployed commit");
}

/// `harmless`, evaluated from `tree`.
#[expect(clippy::unnecessary_wraps, reason = "what the shell answers")]
fn from_tree(tree: Option<&str>) -> Sides {
    let Ok((old, new, _)) = harmless() else {
        unreachable!()
    };
    Ok((old, new, tree.map(str::to_owned)))
}

/// A dialog whose look at the tree saw uncommitted changes.
fn dirty_dialog(s: &mut Shell) -> ConfirmView {
    s.send(Event::UpdateSelected);
    let mut look = clean_preflight();
    if let Ok(tree) = &mut look.tree {
        tree.changed_files = 1;
    }
    preflight_in(s, look)
}

#[test]
fn an_answer_of_a_dirty_or_another_tree_is_not_used_again() {
    for tree in [None, Some(HEAD_B)] {
        let mut s = ready(config(&[]));
        s.send(Event::AccessViewOpened);
        answer(&mut s, from_tree(tree));
        s.send(Event::AccessViewClosed);
        // The dialog's look sees `HEAD_A`, clean.
        dialog(&mut s);
        assert_eq!(s.accesses.len(), 1, "{tree:?}");
    }
    // A dirty tree still gets its `y`.
    let mut s = ready(config(&[]));
    dirty_dialog(&mut s);
    answer(&mut s, from_tree(None));
    assert_eq!(texts(&now(&s)), ["1 access option changed (d shows them)"]);
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.actions.len(), 1);
    assert!(s.accesses.is_empty());
}

/// The dialog never shows an answer about a tree other than the one it looked at.
#[test]
fn an_answer_about_another_tree_is_asked_once_more_and_then_said() {
    for other in [None, Some(HEAD_B)] {
        let mut s = ready(config(&[]));
        dialog(&mut s);
        answer(&mut s, from_tree(other));
        let checking = ["checking the access options (ssh, firewall, network)…"];
        assert_eq!(texts(&now(&s)), checking, "{other:?}");
        assert_eq!(s.accesses.len(), 1, "asked again");
        answer(&mut s, from_tree(other));
        let said = ["cannot compare the access options: the fleet keeps changing"];
        assert_eq!(texts(&now(&s)), said);
        assert!(s.accesses.is_empty(), "at most once");
    }
    // The second answer is about the tree looked at.
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, from_tree(None));
    answer(&mut s, lockout());
    assert_eq!(now(&s).kind, ConfirmKind::UpdateTyped);
}

/// `d` on a dirty tree, the tree reverted, `u`: the request that is joined is the old one.
#[test]
fn a_dialog_does_not_take_what_was_asked_before_its_look() {
    let mut s = ready(config(&[]));
    s.send(Event::AccessViewOpened);
    dialog(&mut s);
    answer(&mut s, from_tree(None));
    assert_eq!(s.accesses.len(), 1, "asked again");

    // A dirty look cannot tell two dirty trees apart, so it asks anew at once.
    let mut s = ready(config(&[]));
    s.send(Event::AccessViewOpened);
    let first = s.accesses[0].operation.id;
    dirty_dialog(&mut s);
    assert!(s.cancels.contains(&first));
    assert_eq!(s.accesses.len(), 2);
}

#[test]
fn a_refresh_drops_what_the_view_holds_of_a_dirty_tree() {
    let mut s = ready(config(&[]));
    s.send(Event::AccessViewOpened);
    answer(&mut s, from_tree(None));
    rescan(&mut s, "new", HEAD_A);
    assert_eq!(s.accesses.len(), 1, "asked again");
}

#[test]
fn what_the_dialog_said_and_no_longer_holds_is_asked_again() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, harmless());
    rescan(&mut s, "new", &format!("{HEAD_A}-dirty"));
    s.send(Event::ConfirmAnswer(true));
    assert!(s.actions.is_empty(), "{:?}", s.view().notice);
    assert!(texts(&now(&s))[0].starts_with("cannot compare"));
}

#[test]
fn a_refresh_under_the_dialog_asks_again_and_forgets_a_failure() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    let first = s.accesses[0].operation.id;
    rescan(&mut s, "new", HEAD_A);
    assert!(s.cancels.contains(&first));
    let out = s.accesses.iter().map(|r| r.operation.id);
    let still_out = out.filter(|id| !s.cancels.contains(id)).count();
    assert_eq!(still_out, 1, "asked again");
    close(&mut s);

    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, Err("no".to_owned()));
    close(&mut s);
    rescan(&mut s, "new", HEAD_A);
    dialog(&mut s);
    assert_eq!(s.accesses.len(), 1, "a failure may pass");

    // Under a dialog that stays open, too.
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, Err("no".to_owned()));
    rescan(&mut s, "new", HEAD_A);
    assert_eq!(s.accesses.len(), 1, "asked again after the refresh");
}

#[test]
fn update_all_counts_an_unreadable_option_as_not_compared() {
    let mut s = ready(config(&[]));
    let Ok((old, new, tree)) = harmless() else {
        unreachable!()
    };
    let mut broken: serde_json::Map<String, Value> = OPTIONS
        .iter()
        .map(|(n, _)| ((*n).to_owned(), json!({ "failed": true })))
        .collect();
    broken.insert("services.openssh.enable".to_owned(), json!({ "v": true }));
    let broken = parse_config(&Value::Object(broken).to_string()).unwrap();
    for (sides, lines) in [((old, new), 1), ((broken.clone(), broken), 2)] {
        s.send(Event::AccessViewOpened);
        answer(&mut s, Ok((sides.0, sides.1, tree.clone())));
        s.send(Event::AccessViewClosed);
        s.send(Event::UpdateAll);
        let said = now(&s).lines.join("\n");
        assert!(
            said.contains(&format!("of {lines} of these machines")),
            "{said}"
        );
        close(&mut s);
        rescan(&mut s, "newer", HEAD_A);
    }
}

/// An answer about another tree can only take a machine out of the plan.
#[test]
fn update_all_still_skips_a_lockout_after_a_refresh() {
    let mut s = ready(config(&[]));
    s.send(Event::AccessViewOpened);
    answer(&mut s, lockout());
    s.send(Event::AccessViewClosed);
    rescan(&mut s, "new", HEAD_A);
    s.send(Event::UpdateAll);
    let said = now(&s).lines.join("\n");
    assert!(said.contains("skipped luna: lockout risk"), "{said}");
}

/// An answer for another machine moves the tree the cache is read by. The dialog keeps to the
/// tree it looked at.
#[test]
fn another_machines_answer_does_not_bring_an_old_comparison_into_the_dialog() {
    let mut s = ready(config(&[]));
    // luna's comparison of `HEAD_A`, kept.
    dialog(&mut s);
    answer(&mut s, harmless());
    close(&mut s);
    // sol's is asked for by the diff view and stays out.
    s.send(Event::MoveDown(1));
    s.send(Event::AccessViewOpened);
    assert_eq!(s.accesses[0].operation.machine, "sol");
    s.send(Event::MoveUp(1));
    // The fleet has moved on: luna's dialog looks at `HEAD_B` and asks again.
    s.send(Event::UpdateSelected);
    let mut look = clean_preflight();
    if let Ok(tree) = &mut look.tree {
        tree.head = Some(HEAD_B.to_owned());
    }
    preflight_in(&mut s, look);
    let checking = ["checking the access options (ssh, firewall, network)…"];
    assert_eq!(texts(&now(&s)), checking);
    // sol answers from the older tree.
    let at = s
        .accesses
        .iter()
        .position(|r| r.operation.machine == "sol")
        .expect("sol's is still out");
    let mut sol = s.accesses.remove(at);
    s.resolve(&mut sol, harmless());
    assert_eq!(texts(&now(&s)), checking);
    s.send(Event::ConfirmAnswer(true));
    assert!(
        s.actions.is_empty(),
        "asked once more, not taken on old lines"
    );
    assert_eq!(texts(&now(&s)), checking);
}

#[expect(clippy::unnecessary_wraps, reason = "what the shell answers")]
fn unsure(sides: Sides) -> Sides {
    let Ok((old, mut new, tree)) = sides else {
        unreachable!()
    };
    new.tree_unsure = true;
    Ok((old, new, tree))
}

/// A lockout that was found still asks for the name when the tree could not be looked at
/// again, and the comparison is not kept.
#[test]
fn an_unsure_tree_keeps_the_lockout_and_says_so() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, unsure(lockout()));
    let c = now(&s);
    assert_eq!(c.kind, ConfirmKind::UpdateTyped);
    assert_eq!(
        texts(&c),
        [
            "lockout risk: ssh ports 22 → 2222",
            "the tree may have changed (it could not be looked at again)"
        ]
    );
    assert!(s.accesses.is_empty(), "not asked for again");
    close(&mut s);
    dialog(&mut s);
    assert_eq!(s.accesses.len(), 1, "not kept");
}

/// The tree a dialog looked at is that dialog's: once it is closed, the fleet's counts again.
#[test]
fn the_dialogs_tree_does_not_outlive_the_dialog() {
    let mut s = ready(config(&[]));
    dialog(&mut s);
    answer(&mut s, harmless());
    close(&mut s);
    s.send(Event::MoveDown(1));
    s.send(Event::AccessViewOpened);
    s.send(Event::MoveUp(1));
    s.send(Event::UpdateSelected);
    let mut look = clean_preflight();
    if let Ok(tree) = &mut look.tree {
        tree.head = Some(HEAD_B.to_owned());
    }
    preflight_in(&mut s, look);
    close(&mut s);
    let at = s
        .accesses
        .iter()
        .position(|r| r.operation.machine == "sol")
        .expect("sol's is still out");
    let mut sol = s.accesses.remove(at);
    s.resolve(&mut sol, harmless());
    s.send(Event::AccessViewOpened);
    let view = s.view().access.expect("a section");
    assert_eq!(view.machine, "luna");
    assert!(!view.lines[0].checking, "{:?}", view.lines[0].text);
}
