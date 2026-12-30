//! When the core asks for the operator to be told (AUS-14): a hand-driven shell, no I/O.

mod support;

use auspex_core::effects::{ActionEnd, ActionResult, EvalAnswer};
use auspex_core::{Config, Event};
use auspex_domain::notify::{Action, Message, Outcome};
use auspex_domain::observe::ProbeOutcome;
use support::{Shell, THREE, clean_preflight, evaluated, inventory, observed, path, unreachable};

const ALL: [&str; 3] = ["luna", "sol", "terra"];

fn config() -> Config {
    Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        ..Config::default()
    }
}

fn new(m: &str) -> String {
    path('b', &format!("nixos-system-{m}-new"))
}

fn up() -> ProbeOutcome {
    observed(&path('a', "nixos-system-old"), "")
}

fn down() -> ProbeOutcome {
    unreachable("ssh: connect to host: No route to host")
}

/// Answers the list and the evaluation of the refresh just started, and these probes.
fn answer(s: &mut Shell, probes: &[(&str, ProbeOutcome)]) {
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(inventory(THREE)));
    let mut eval = s.take_eval();
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for (m, outcome) in probes {
        s.probe(m, outcome.clone());
    }
}

/// One whole refresh: luna, sol and terra answer as given.
fn scan(s: &mut Shell, outcomes: [ProbeOutcome; 3]) {
    // What an earlier refresh left unanswered has been cancelled, or is not this one's.
    s.send(Event::Refresh);
    s.drop_cancelled();
    let probes: Vec<_> = ALL.into_iter().zip(outcomes).collect();
    answer(s, &probes);
    assert!(s.view().refresh.settled);
}

fn started(luna: ProbeOutcome) -> Shell {
    let mut s = Shell::new();
    s.send(Event::Start(config()));
    answer(&mut s, &[("luna", luna), ("sol", up()), ("terra", up())]);
    assert!(s.view().refresh.settled);
    s
}

fn told(s: &mut Shell) -> Vec<Message> {
    s.notifications.drain(..).map(|n| n.message).collect()
}

fn lost(names: &[&str]) -> Vec<Message> {
    vec![Message::Unreachable {
        machines: names.iter().map(|n| (*n).to_owned()).collect(),
    }]
}

#[test]
fn the_first_refresh_has_nothing_to_compare_with() {
    let mut s = started(down());
    assert_eq!(told(&mut s), Vec::<Message>::new());
    scan(&mut s, [down(), up(), up()]);
    assert_eq!(told(&mut s), Vec::<Message>::new(), "never seen up");
}

#[test]
fn several_machines_lost_in_one_refresh_are_one_message_and_told_once() {
    let mut s = started(up());
    scan(&mut s, [down(), up(), down()]);
    assert_eq!(told(&mut s), lost(&["luna", "terra"]));
    scan(&mut s, [down(), up(), down()]);
    assert_eq!(told(&mut s), Vec::<Message>::new(), "not again while down");
    scan(&mut s, [up(), up(), down()]);
    assert_eq!(told(&mut s), Vec::<Message>::new());
    scan(&mut s, [down(), up(), down()]);
    assert_eq!(
        told(&mut s),
        lost(&["luna"]),
        "seen up again, so news again"
    );
}

#[test]
fn a_probe_that_failed_on_a_reachable_machine_is_not_unreachable() {
    let mut s = started(up());
    let failed = ProbeOutcome::Failed {
        reason: "the probe printed nothing".to_owned(),
    };
    scan(&mut s, [failed, up(), up()]);
    assert_eq!(told(&mut s), Vec::<Message>::new());
    scan(&mut s, [down(), up(), up()]);
    assert_eq!(
        told(&mut s),
        lost(&["luna"]),
        "the last observation still counts"
    );
}

#[test]
fn a_refresh_that_ran_into_the_deadline_is_not_compared() {
    let mut s = started(up());
    s.send(Event::Refresh);
    answer(&mut s, &[("luna", down()), ("sol", up())]);
    let generation = s.view().refresh.generation;
    s.send(Event::DeadlinePassed { generation });
    assert!(s.view().refresh.settled && s.view().refresh.timed_out);
    assert_eq!(told(&mut s), Vec::<Message>::new());
    scan(&mut s, [down(), up(), up()]);
    assert_eq!(told(&mut s), lost(&["luna"]), "against the last whole look");
}

fn update(s: &mut Shell) -> crux_core::Request<auspex_core::effects::ActionRequest> {
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::UpdateSelected);
    let mut checks = s.take_preflight();
    s.resolve(&mut checks, clean_preflight());
    s.send(Event::ConfirmAnswer(true));
    s.take_action()
}

fn end(result: ActionResult) -> ActionEnd {
    ActionEnd {
        result,
        exit_code: None,
        summary: vec!["secret output".to_owned()],
        explanation: None,
        preview: None,
        switch_lock: None,
    }
}

#[test]
fn how_an_update_ends_is_told_with_its_id_and_no_output() {
    for (result, outcome) in [
        (ActionResult::Succeeded, Some(Outcome::Succeeded)),
        (ActionResult::Failed, Some(Outcome::Failed)),
        (ActionResult::TimedOut, Some(Outcome::TimedOut)),
        (ActionResult::Cancelled, None),
        (ActionResult::Refused, None),
    ] {
        let mut s = started(up());
        let mut action = update(&mut s);
        let id = action.operation.id;
        assert_eq!(told(&mut s), Vec::<Message>::new(), "nothing at the start");
        s.resolve(&mut action, end(result));
        let expected = outcome.map(|outcome| Message::Ended {
            action: Action::Update,
            machine: "luna".to_owned(),
            outcome,
        });
        assert_eq!(
            s.notifications.first().and_then(|n| n.since),
            expected.as_ref().map(|_| id),
            "{result:?}"
        );
        assert_eq!(told(&mut s), Vec::from_iter(expected), "{result:?}");
    }
}

#[test]
fn a_build_is_told_as_a_build() {
    let mut s = started(up());
    s.send(Event::BuildSelected);
    let mut action = s.take_action();
    s.resolve(&mut action, end(ActionResult::Succeeded));
    assert_eq!(
        told(&mut s),
        [Message::Ended {
            action: Action::Build,
            machine: "luna".to_owned(),
            outcome: Outcome::Succeeded,
        }]
    );
}

#[test]
fn an_update_the_operator_quits_is_not_told_however_it_ends() {
    for result in [ActionResult::Cancelled, ActionResult::Succeeded] {
        let mut s = started(up());
        let mut action = update(&mut s);
        s.send(Event::Quit);
        s.send(Event::ConfirmAnswer(true));
        s.resolve(&mut action, end(result));
        assert_eq!(told(&mut s), Vec::<Message>::new(), "{result:?}");
    }
}

#[test]
fn the_machine_being_updated_is_not_reported_lost_until_auspex_is_done_with_it() {
    let mut s = started(up());
    let mut action = update(&mut s);
    scan(&mut s, [down(), down(), up()]);
    assert_eq!(told(&mut s), lost(&["sol"]), "luna is rebooting, maybe");
    s.resolve(&mut action, end(ActionResult::Failed));
    s.notifications.clear();
    scan(&mut s, [down(), down(), up()]);
    assert_eq!(
        told(&mut s),
        lost(&["luna"]),
        "still down once auspex let go"
    );
}

#[test]
fn an_update_that_ends_before_the_refresh_settles_still_excuses_its_machine() {
    let mut s = started(up());
    let mut action = update(&mut s);
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(inventory(THREE)));
    // luna's probe, taken while it was being updated, says down.
    s.probe("luna", down());
    s.resolve(&mut action, end(ActionResult::Cancelled));
    // The machine is read again after its update, and is still down.
    s.probe("luna", down());
    s.probe("sol", up());
    s.probe("terra", up());
    let mut eval = s.evals.remove(0);
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    assert!(s.view().refresh.settled, "compared");
    assert_eq!(told(&mut s), Vec::<Message>::new());
    scan(&mut s, [down(), up(), up()]);
    assert_eq!(told(&mut s), lost(&["luna"]));
}

/// `X`, luna's name, Enter.
fn reboot(s: &mut Shell) -> crux_core::Request<auspex_core::effects::ActionRequest> {
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::RebootSelected);
    for c in "luna".chars() {
        s.send(Event::ConfirmChar(c));
    }
    s.send(Event::ConfirmSubmit);
    s.take_action()
}

#[test]
fn how_a_reboot_ends_is_told() {
    for (result, outcome) in [
        (ActionResult::Succeeded, Some(Outcome::Succeeded)),
        // Asked for and refused by the machine, or never asked for: both are `Failed`.
        (ActionResult::Failed, Some(Outcome::Failed)),
        (ActionResult::TimedOut, Some(Outcome::TimedOut)),
        (ActionResult::Cancelled, None),
        (ActionResult::Refused, None),
    ] {
        let mut s = started(up());
        let mut action = reboot(&mut s);
        s.resolve(&mut action, end(result));
        let expected = outcome.map(|outcome| Message::Ended {
            action: Action::Reboot,
            machine: "luna".to_owned(),
            outcome,
        });
        assert_eq!(told(&mut s), Vec::from_iter(expected), "{result:?}");
    }
}

#[test]
fn a_machine_being_rebooted_is_not_reported_lost() {
    let mut s = started(up());
    let mut action = reboot(&mut s);
    scan(&mut s, [down(), down(), up()]);
    assert_eq!(told(&mut s), lost(&["sol"]), "luna is rebooting");
    s.resolve(&mut action, end(ActionResult::TimedOut));
    s.notifications.clear();
    scan(&mut s, [down(), down(), up()]);
    assert_eq!(
        told(&mut s),
        lost(&["luna"]),
        "still down once auspex let go"
    );
}
