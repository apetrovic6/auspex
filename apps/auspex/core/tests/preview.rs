//! Tab in the update dialog: the restart preview's rules in the core. No I/O: the requests are
//! kept and answered by hand, so nothing here can reach a machine.

mod support;

use auspex_core::effects::{ActionEnd, ActionKind, ActionRequest, ActionResult, EvalAnswer};
use auspex_core::{Config, ConfirmKind, Event, PreflightAnswer};
use auspex_domain::preflight::TreeState;
use auspex_domain::vars::{VarRow, VarStatus, VarsReport, Wrong};
use crux_core::Request;
use support::{Shell, clean_preflight, evaluated, observed, path};

const FLEET: &str = r#"{
  "luna": {"deploy": {"targetHost": "root@192.168.1.11", "buildHost": "localhost"}, "tags": ["base"]},
  "sol":  {"deploy": {"targetHost": "root@192.168.1.12"}},
  "terra": {"deploy": {"targetHost": "root@192.168.1.10", "buildHost": "root@builder"}, "tags": ["far"]}
}"#;

fn old(m: &str) -> String {
    path('a', &format!("nixos-system-{m}-old"))
}

fn new(m: &str) -> String {
    path('b', &format!("nixos-system-{m}-new"))
}

/// The three scanned to the end, in act mode, luna selected.
fn settled() -> Shell {
    settled_with(FLEET)
}

fn settled_with(fleet: &str) -> Shell {
    let mut s = Shell::new();
    let config = Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        ..Config::default()
    };
    s.start_with(config, fleet);
    let mut eval = s.take_eval();
    for m in ["luna", "sol", "terra"] {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ["luna", "sol", "terra"] {
        if s.probes.iter().any(|p| p.operation.machine == m) {
            s.probe(m, observed(&old(m), ""));
        }
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s
}

/// `u` and the checks' answer, then Tab.
fn tab(s: &mut Shell, answer: PreflightAnswer) {
    s.send(Event::UpdateSelected);
    let mut request = s.take_preflight();
    s.resolve(&mut request, answer);
    s.send(Event::PreviewAsked);
}

fn started(s: &mut Shell) -> Request<ActionRequest> {
    tab(s, clean_preflight());
    s.send(Event::ConfirmAnswer(true));
    s.take_action()
}

fn end(result: ActionResult, lines: Option<&[&str]>) -> ActionEnd {
    ActionEnd {
        result,
        exit_code: None,
        summary: vec!["why it failed".to_owned()],
        explanation: None,
        preview: lines.map(|l| l.iter().map(|s| (*s).to_owned()).collect()),
        switch_lock: None,
    }
}

const SAID: &[&str] = &[
    "would activate the configuration...",
    "would restart the following units: sshd.service",
];

fn notice(s: &Shell) -> String {
    s.view().notice.unwrap_or_default()
}

fn kind(s: &Shell) -> Option<ConfirmKind> {
    s.view().confirm.map(|c| c.kind)
}

#[test]
fn tab_says_what_will_happen_and_runs_nothing_before_the_yes() {
    let mut s = settled();
    tab(&mut s, clean_preflight());
    let confirm = s.view().confirm.unwrap();
    assert_eq!(confirm.kind, ConfirmKind::Preview);
    let said = confirm.lines.join(" ");
    for words in [
        "builds the pending system here",
        "copies it to luna",
        "dry-activate there as root",
        "no switch, no profile, no boot entry",
    ] {
        assert!(said.contains(words), "{words}: {said}");
    }
    assert!(s.actions.is_empty() && s.lock_requests.is_empty());
    s.send(Event::ConfirmAnswer(false));
    assert!(s.actions.is_empty() && s.lock_requests.is_empty());
    assert!(s.view().confirm.is_none());
}

#[test]
fn a_yes_takes_the_fleets_lock_and_asks_for_the_system_shown() {
    let mut s = settled();
    let action = started(&mut s);
    let op = &action.operation;
    assert_eq!(op.kind, ActionKind::Preview);
    assert_eq!(op.machine, "luna");
    assert_eq!(op.preview.as_ref().unwrap().as_str(), new("luna"));
    assert_eq!(s.lock_requests.len(), 1);
    assert_eq!(s.unlocks, Vec::new());
    // One action per machine, and one at all.
    s.send(Event::UpdateSelected);
    assert_eq!(notice(&s), "a preview of luna is already running");
}

#[test]
fn a_lock_that_is_taken_means_no_preview() {
    let mut s = settled();
    s.lock_answer = Err("another auspex is updating".to_owned());
    tab(&mut s, clean_preflight());
    s.send(Event::ConfirmAnswer(true));
    assert!(s.actions.is_empty());
    assert_eq!(notice(&s), "not previewing: another auspex is updating");
}

#[test]
fn the_answer_is_shown_until_closed_and_tab_shows_it_again() {
    let mut s = settled();
    let mut action = started(&mut s);
    assert!(s.view().preview.is_none());
    s.resolve(&mut action, end(ActionResult::Succeeded, Some(SAID)));
    assert_eq!(s.unlocks.len(), 1);
    let preview = s.view().preview.unwrap();
    assert_eq!(preview.machine, "luna");
    assert!(preview.system.ends_with("nixos-system-luna-new"));
    assert!(
        preview
            .lines
            .iter()
            .any(|l| l.text.starts_with("! sshd.service"))
    );
    // Nothing was changed: the machine is not probed or evaluated again.
    assert!(s.probes.is_empty() && s.evals.is_empty());
    s.send(Event::PreviewClosed);
    assert!(s.view().preview.is_none());
    tab(&mut s, clean_preflight());
    assert!(s.view().preview.is_some());
    assert!(s.view().confirm.is_none() && s.actions.is_empty());
}

#[test]
fn a_dry_run_that_did_not_say_so_is_no_preview() {
    for (result, lines, why) in [
        (ActionResult::Succeeded, Some(&[] as &[&str]), "did not say"),
        (ActionResult::Failed, None, "why it failed"),
        (ActionResult::Failed, Some(SAID), "why it failed"),
        (ActionResult::Cancelled, None, "it was stopped"),
    ] {
        let mut s = settled();
        let mut action = started(&mut s);
        s.resolve(&mut action, end(result, lines));
        assert!(s.view().preview.is_none());
        assert!(notice(&s).contains(why), "{}", notice(&s));
        assert!(notice(&s).contains("The update is as before"));
        // And it is.
        s.send(Event::UpdateSelected);
        assert_eq!(s.preflights.len(), 1);
    }
}

#[test]
fn a_fleet_read_again_drops_the_answer() {
    let mut s = settled();
    let mut action = started(&mut s);
    s.resolve(&mut action, end(ActionResult::Succeeded, Some(SAID)));
    s.send(Event::Refresh);
    assert!(s.view().preview.is_none());
    // Also while it runs: the answer that then comes is about a fleet that is gone.
    let mut s = settled();
    let mut action = started(&mut s);
    s.send(Event::Refresh);
    s.resolve(&mut action, end(ActionResult::Succeeded, Some(SAID)));
    assert!(s.view().preview.is_none());
    assert!(notice(&s).contains("was dropped"), "{}", notice(&s));
}

#[test]
fn the_question_says_where_clan_would_build_and_previews_all_the_same() {
    for (downs, said) in [
        (0, None),
        (
            1,
            Some("the inventory names no deploy.buildHost, so clan may build"),
        ),
        (2, Some("clan would build this on root@builder")),
    ] {
        let mut s = settled();
        for _ in 0..downs {
            s.send(Event::MoveDown(1));
        }
        tab(&mut s, clean_preflight());
        assert_eq!(kind(&s), Some(ConfirmKind::Preview), "{}", notice(&s));
        let lines = s.view().confirm.unwrap().lines.join(" ");
        assert!(lines.contains("modes of /root and /home"), "{lines}");
        assert!(lines.contains("/run/secrets.d"), "{lines}");
        match said {
            Some(words) => {
                assert!(lines.contains(words), "{lines}");
                assert!(lines.contains("the update will use this build"), "{lines}");
            }
            None => assert!(!lines.contains("would build this"), "{lines}"),
        }
    }
}

#[test]
fn u_in_the_preview_updates_the_previewed_machine_and_not_the_selected_one() {
    let mut s = settled();
    let mut action = started(&mut s);
    s.send(Event::MoveDown(1));
    s.resolve(&mut action, end(ActionResult::Succeeded, Some(SAID)));
    assert_eq!(s.view().preview.unwrap().machine, "luna");
    s.send(Event::UpdatePreviewed {
        machine: "luna".to_owned(),
    });
    assert!(s.view().preview.is_none());
    assert_eq!(
        s.view().selected,
        s.view()
            .report
            .machines
            .iter()
            .position(|m| m.name == "luna")
    );
    assert_eq!(s.take_preflight().operation.machine, "luna");

    let mut s = settled();
    s.send(Event::UpdatePreviewed {
        machine: "gone".to_owned(),
    });
    assert!(
        notice(&s).contains("gone cannot be selected"),
        "{}",
        notice(&s)
    );
    assert!(s.preflights.is_empty());
}

#[test]
fn an_answer_behind_a_question_is_said_once_the_question_is_closed() {
    let mut s = settled();
    let mut action = started(&mut s);
    s.send(Event::Quit);
    s.resolve(&mut action, end(ActionResult::Succeeded, Some(SAID)));
    assert!(s.view().preview.is_none(), "not over a question");
    assert_eq!(kind(&s), Some(ConfirmKind::Quit));
    s.send(Event::ConfirmAnswer(false));
    assert!(s.view().preview.is_none());
    assert_eq!(notice(&s), "the preview of luna is ready: u, then Tab");
}

#[test]
fn a_dry_run_lost_sight_of_holds_its_machine_until_the_lock_can_be_free() {
    let mut s = settled();
    let mut action = started(&mut s);
    let id = action.operation.id;
    let mut lost = end(ActionResult::Failed, None);
    lost.switch_lock = Some("2026-12-30 12:03Z".to_owned());
    s.resolve(&mut action, lost);
    assert!(
        notice(&s).contains("wait until 2026-12-30 12:03Z"),
        "{}",
        notice(&s)
    );
    assert!(!notice(&s).contains("as before"), "{}", notice(&s));
    for event in [Event::UpdateSelected, Event::RebootSelected] {
        s.send(event);
        assert!(notice(&s).contains("switch lock of luna"), "{}", notice(&s));
        assert!(s.view().confirm.is_none() && s.preflights.is_empty());
    }
    // Another machine is not held.
    s.send(Event::MoveDown(1));
    s.send(Event::UpdateSelected);
    assert_eq!(s.preflights.len(), 1);
    s.send(Event::ConfirmAnswer(false));
    s.preflights.clear();
    s.send(Event::MoveUp(1));
    // The end of an earlier hold lifts nothing.
    s.send(Event::SwitchLockFree {
        machine: "luna".to_owned(),
        id: auspex_core::effects::RequestId(id.0 + 1000),
    });
    s.send(Event::UpdateSelected);
    assert!(s.preflights.is_empty());
    s.send(Event::SwitchLockFree {
        machine: "luna".to_owned(),
        id,
    });
    s.send(Event::UpdateSelected);
    assert_eq!(s.preflights.len(), 1);
}

#[test]
fn an_update_of_all_leaves_a_held_machine_out() {
    let mut s = settled();
    let mut action = started(&mut s);
    let mut lost = end(ActionResult::Failed, None);
    lost.switch_lock = Some("2026-12-30 12:03Z".to_owned());
    s.resolve(&mut action, lost);
    s.send(Event::UpdateAll);
    let lines = s.view().confirm.expect("the plan").lines.join("\n");
    assert!(
        lines.contains("skipped luna: a preview's dry run"),
        "{lines}"
    );
}

#[test]
fn a_freeze_that_came_while_the_question_was_open_stops_the_preview() {
    let mut s = settled();
    tab(&mut s, clean_preflight());
    s.send(Event::ToggleFreeze);
    s.send(Event::ConfirmAnswer(true));
    assert!(s.actions.is_empty() && s.lock_requests.is_empty());
    assert!(notice(&s).contains("frozen"), "{}", notice(&s));
}

#[test]
fn a_freeze_that_came_while_the_lock_was_taken_gives_the_lock_back() {
    let mut s = settled();
    s.hold_lock = true;
    tab(&mut s, clean_preflight());
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::ToggleFreeze);
    let mut lock = s.held_locks.remove(0);
    let id = lock.operation.id;
    s.resolve(&mut lock, Ok(()));
    assert!(s.actions.is_empty());
    assert_eq!(s.unlocks, [id]);
    assert!(notice(&s).contains("frozen"), "{}", notice(&s));
}

#[test]
fn act_mode_turned_off_while_the_lock_was_taken_starts_nothing() {
    let mut s = settled();
    s.hold_lock = true;
    tab(&mut s, clean_preflight());
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::ToggleAct);
    let mut lock = s.held_locks.remove(0);
    let id = lock.operation.id;
    s.resolve(&mut lock, Ok(()));
    assert!(s.actions.is_empty());
    assert_eq!(s.unlocks, [id]);
}

#[test]
fn a_missing_var_is_said_before_the_preview() {
    let mut s = settled();
    s.send(Event::Vars);
    let mut request = s.vars.pop().unwrap();
    let report = VarsReport {
        rows: vec![VarRow {
            generator: "token".to_owned(),
            status: VarStatus::Missing,
            shared: None,
            wrong: Wrong::default(),
            only_in_check: false,
        }],
        check_note: None,
        list_note: None,
        list_cut: false,
    };
    s.resolve(&mut request, Ok(report));
    s.send(Event::VarsClose);
    tab(&mut s, clean_preflight());
    let lines = s.view().confirm.unwrap().lines.join(" ");
    assert!(lines.contains("a var of luna is missing"), "{lines}");
}

#[test]
fn a_tree_with_uncommitted_changes_has_no_preview() {
    let mut s = settled();
    let mut answer = clean_preflight();
    answer.tree = answer.tree.map(|t| TreeState {
        changed_files: 1,
        ..t
    });
    tab(&mut s, answer);
    assert!(notice(&s).contains("uncommitted changes"), "{}", notice(&s));
    assert_ne!(kind(&s), Some(ConfirmKind::Preview));
}

#[test]
fn quitting_stops_the_preview_and_says_what_may_go_on() {
    let mut s = settled();
    let action = started(&mut s);
    s.send(Event::Quit);
    let question = s.view().confirm.unwrap().question;
    assert!(
        question.contains("a preview of luna is running"),
        "{question}"
    );
    assert!(question.contains("a dry run already started"), "{question}");
    s.send(Event::ConfirmAnswer(true));
    assert!(s.cancels.contains(&action.operation.id), "{:?}", s.cancels);
    assert!(!s.view().quit, "not before the children are gone");
}

#[test]
fn u_in_the_preview_of_a_machine_the_filter_hides_updates_nothing() {
    let mut s = settled();
    let mut action = started(&mut s);
    s.send(Event::Filter(vec!["tag=far".to_owned()]));
    s.resolve(&mut action, end(ActionResult::Succeeded, Some(SAID)));
    s.send(Event::UpdatePreviewed {
        machine: "luna".to_owned(),
    });
    assert!(
        notice(&s).contains("hidden by the filter"),
        "{}",
        notice(&s)
    );
    assert!(s.preflights.is_empty() && s.view().confirm.is_none());
}
