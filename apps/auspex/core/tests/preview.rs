//! Tab in the update dialog: the restart preview's rules in the core. No I/O: the requests are
//! kept and answered by hand, so nothing here can reach a machine.

mod support;

use auspex_core::effects::{ActionEnd, ActionKind, ActionRequest, ActionResult, EvalAnswer};
use auspex_core::{Config, ConfirmKind, Event, PreflightAnswer};
use auspex_domain::preflight::TreeState;
use crux_core::Request;
use support::{Shell, clean_preflight, evaluated, observed, path};

const FLEET: &str = r#"{
  "luna": {"deploy": {"targetHost": "root@192.168.1.11", "buildHost": "localhost"}},
  "sol":  {"deploy": {"targetHost": "root@192.168.1.12"}},
  "terra": {"deploy": {"targetHost": "root@192.168.1.10", "buildHost": "root@builder"}}
}"#;

fn old(m: &str) -> String {
    path('a', &format!("nixos-system-{m}-old"))
}

fn new(m: &str) -> String {
    path('b', &format!("nixos-system-{m}-new"))
}

/// The three scanned to the end, in act mode, luna selected.
fn settled() -> Shell {
    let mut s = Shell::new();
    let config = Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        ..Config::default()
    };
    s.start_with(config, FLEET);
    let mut eval = s.take_eval();
    for m in ["luna", "sol", "terra"] {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ["luna", "sol", "terra"] {
        s.probe(m, observed(&old(m), ""));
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
        "nothing is switched",
        "no profile and no boot entry changes",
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
fn where_clan_would_not_build_here_the_reason_is_said_and_the_dialog_stays() {
    for (downs, why) in [
        (1, "builds it on the machine itself"),
        (2, "builds it on root@builder"),
    ] {
        let mut s = settled();
        for _ in 0..downs {
            s.send(Event::MoveDown(1));
        }
        tab(&mut s, clean_preflight());
        assert!(notice(&s).contains(why), "{}", notice(&s));
        assert_eq!(kind(&s), Some(ConfirmKind::Update));
        s.send(Event::ConfirmAnswer(true));
        assert_eq!(s.take_action().operation.kind, ActionKind::Update);
    }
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
