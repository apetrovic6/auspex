//! `B` and the offer after an update, through the core. No I/O: the requests are kept and
//! answered by hand, so nothing here can reach a machine.

mod support;

use auspex_core::effects::{ActionEnd, ActionKind, ActionResult, EvalAnswer};
use auspex_core::{
    Chosen, Config, ConfirmKind, Event, OfferTrouble, OfferedGeneration, ViewModel, WatchAnswer,
};
use auspex_domain::history::{Generations, SystemGeneration};
use auspex_domain::observe::{ProbeExit, ProbeOutcome, StorePath, parse_probe};
use support::*;

const FLEET: &str = r#"{
  "luna":  {"deploy": {"targetHost": "root@192.168.1.11"}, "tags": ["base"]},
  "mac":   {"deploy": {"targetHost": "admin@192.168.1.12"}, "machineClass": "darwin", "tags": ["desk"]}
}"#;

fn config() -> Config {
    Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        watch_seconds: 120,
        ..Config::default()
    }
}

fn system(c: char) -> StorePath {
    StorePath::new(path(c, "nixos-system-luna")).unwrap()
}

fn running(c: char, failed: &str) -> ProbeOutcome {
    let units: Vec<String> = failed
        .split_whitespace()
        .map(|u| format!("{{\"unit\":\"{u}\"}}"))
        .collect();
    parse_probe(
        &format!(
            "auspex_probe=1\nprobe=nixos\ncurrent_system={}\nsystem_state=running\n\
             failed_units=[{}]\nuptime_seconds=100\nload=0.5 0.25 0.125\n\
             root_disk_kb=1000 400 600\nauspex_end=1\n",
            path(c, "nixos-system-luna"),
            units.join(",")
        ),
        "",
        ProbeExit::Code(0),
    )
}

/// The fleet evaluated and probed; `luna`, which runs `b`, is selected.
fn started(config: Config, probe: &ProbeOutcome) -> Shell {
    let mut s = Shell::new();
    s.start_with(config, FLEET);
    let mut eval = s.take_eval();
    for name in ["luna", "mac"] {
        let pending = path('c', "nixos-system-new");
        s.eval_item(&mut eval, name, evaluated(name, &pending));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    while !s.probes.is_empty() {
        let mut r = s.probes.remove(0);
        s.resolve(&mut r, probe.clone());
    }
    s.send(Event::Search("luna".to_owned()));
    s
}

fn act_on(s: &mut Shell) {
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
}

fn generation(number: u64, c: char, present: bool) -> SystemGeneration {
    SystemGeneration {
        number,
        made: Some(1_700_000_000),
        store: Some(system(c)),
        version: Some("25.11".to_owned()),
        revision: None,
        kernel: None,
        initrd: None,
        present,
    }
}

/// 58 is `b`, what runs; 57 is `a`; 56's system is gone.
fn generations() -> Generations {
    Generations {
        list: vec![
            generation(58, 'b', true),
            generation(57, 'a', true),
            generation(56, 'd', false),
        ],
        older: 0,
        current: Some(system('b')),
        booted: Some(system('b')),
        profile: Some(58),
        now: None,
        clock_ahead: None,
    }
}

/// `H`, the generations answered, the cursor `down` rows down, `B`.
fn ask(s: &mut Shell, down: i64) {
    s.send(Event::History);
    let mut request = s
        .generations
        .pop()
        .unwrap_or_else(|| panic!("{:?}", s.view().notice));
    s.resolve(&mut request, Ok(generations()));
    s.send(Event::HistoryCursor(down));
    s.send(Event::Rollback);
}

fn type_name(s: &mut Shell, name: &str) {
    for c in name.chars() {
        s.send(Event::ConfirmChar(c));
    }
    s.send(Event::ConfirmSubmit);
}

fn notice(view: &ViewModel) -> &str {
    view.notice.as_deref().unwrap_or_default()
}

#[test]
fn the_dialog_names_both_generations_and_wants_the_name() {
    let mut s = started(config(), &running('b', ""));
    act_on(&mut s);
    ask(&mut s, 1);
    let confirm = s.view().confirm.expect("a dialog");
    assert_eq!(confirm.kind, ConfirmKind::RollbackTyped);
    let lines = confirm.lines.join("\n");
    for want in [
        "from: generation 58",
        "to:   generation 57",
        "25.11",
        "commit unknown",
        system('a').as_str(),
        "the fleet's code stays as it is",
    ] {
        assert!(lines.contains(want), "{want}: {lines}");
    }
    s.send(Event::ConfirmAnswer(true));
    assert!(s.actions.is_empty(), "`y` is not the name");
    type_name(&mut s, "lun");
    assert!(s.actions.is_empty());
    type_name(&mut s, "a");
    let action = s.take_action();
    assert_eq!(action.operation.kind, ActionKind::Rollback);
    assert_eq!(
        action.operation.rollback,
        Some(Chosen {
            number: 57,
            store: system('a'),
            shown: system('b'),
            profile: 58,
            profile_store: system('b'),
        })
    );
    assert_eq!(s.lock_requests.len(), 1, "under the fleet's lock");
}

#[test]
fn what_cannot_be_rolled_back_is_said_and_asks_nothing() {
    for (down, why) in [(0, "what luna runs already"), (2, "gone from the store")] {
        let mut s = started(config(), &running('b', ""));
        act_on(&mut s);
        ask(&mut s, down);
        let view = s.view();
        assert!(view.confirm.is_none(), "{down}");
        assert!(notice(&view).contains(why), "{:?}", view.notice);
        assert!(s.actions.is_empty() && s.lock_requests.is_empty());
    }
}

#[test]
fn observe_mode_and_a_mac_are_refused() {
    let mut s = started(config(), &running('b', ""));
    ask(&mut s, 1);
    assert!(s.view().confirm.is_none());
    assert!(
        notice(&s.view()).contains("act mode"),
        "{:?}",
        s.view().notice
    );

    let mut s = started(config(), &running('b', ""));
    act_on(&mut s);
    s.send(Event::Search("mac".to_owned()));
    ask(&mut s, 1);
    let view = s.view();
    assert!(view.confirm.is_none());
    assert!(
        notice(&view).contains("sudo darwin-rebuild --switch-generation 57"),
        "{:?}",
        view.notice
    );
}

#[test]
fn a_frozen_machine_is_refused() {
    let mut s = started(config(), &running('b', ""));
    act_on(&mut s);
    ask(&mut s, 1);
    s.freeze_file = Ok(["luna".to_owned()].into());
    type_name(&mut s, "luna");
    assert!(s.actions.is_empty(), "frozen by somebody else since");
}

/// `u` with a clean check, ended with `result`.
fn update(s: &mut Shell, result: ActionResult) {
    act_on(s);
    s.send(Event::UpdateSelected);
    let mut checks = s.take_preflight();
    s.resolve(&mut checks, clean_preflight());
    s.send(Event::ConfirmAnswer(true));
    let mut action = s.take_action();
    s.resolve(&mut action, ended(result));
}

const fn ended(result: ActionResult) -> ActionEnd {
    ActionEnd {
        result,
        exit_code: None,
        summary: Vec::new(),
        explanation: None,
        preview: None,
        switch_lock: None,
    }
}

#[test]
fn a_successful_update_is_watched_and_only_new_trouble_offers() {
    let mut s = started(config(), &running('b', "old.service"));
    update(&mut s, ActionResult::Succeeded);
    assert_eq!(s.watches.len(), 1);
    let watch = &s.watches[0].operation;
    assert_eq!(
        (
            watch.timeout_seconds,
            watch.poll_seconds,
            watch.only_if_deployed
        ),
        (120, 30, false)
    );
    assert_eq!(watch.baseline, Some(vec!["old.service".to_owned()]));
    assert_eq!(s.view().offers.len(), 0, "nothing is wrong yet");

    let mut watch = s.watches.remove(0);
    s.resolve(
        &mut watch,
        WatchAnswer::Failed {
            units: vec!["a.service".to_owned(), "b.service".to_owned()],
        },
    );
    let offers = s.view().offers;
    assert_eq!(
        offers[0].trouble,
        OfferTrouble::Units {
            count: 2,
            baseline_known: true,
            generation: OfferedGeneration::Looking,
            stale: true,
        }
    );
    // The generation that ran before, by its path: `b` here, made current by the update's
    // new system.
    let mut request = s.generations.pop().expect("asked once");
    let after = Generations {
        list: vec![generation(59, 'c', true), generation(58, 'b', true)],
        current: Some(system('c')),
        profile: Some(59),
        ..generations()
    };
    s.resolve(&mut request, Ok(after));
    let OfferTrouble::Units { generation, .. } = s.view().offers[0].trouble.clone() else {
        panic!("units");
    };
    assert_eq!(generation, OfferedGeneration::Number(58));
    assert!(s.actions.is_empty(), "never an automatic rollback");

    // The key asks; it does not act. The machine's probe after the update answers first.
    let mut probe = s.take_probe("luna");
    s.resolve(&mut probe, running('c', "a.service b.service"));
    s.send(Event::Rollback);
    let confirm = s.view().confirm.expect("the question");
    assert_eq!(confirm.kind, ConfirmKind::RollbackTyped);
    assert!(s.actions.is_empty());
    s.send(Event::ConfirmAnswer(false));

    s.send(Event::OfferDismiss);
    assert_eq!(s.view().offers.len(), 0);
}

#[test]
fn a_machine_that_does_not_answer_is_not_offered_the_key() {
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Failed);
    let mut watch = s.watches.remove(0);
    assert!(watch.operation.only_if_deployed);
    s.resolve(&mut watch, WatchAnswer::Unreachable);
    assert_eq!(s.view().offers[0].trouble, OfferTrouble::Unreachable);
    assert!(s.generations.is_empty());
    s.send(Event::Rollback);
    assert!(s.view().confirm.is_none());
    assert!(
        notice(&s.view()).contains("cannot be rolled back over ssh"),
        "{:?}",
        s.view().notice
    );
    s.resolve(&mut watch, WatchAnswer::Over);
    assert!(!s.view().offers[0].watching);
}

#[test]
fn all_well_leaves_nothing_and_so_does_a_failed_update_that_changed_nothing() {
    for answer in [WatchAnswer::Well, WatchAnswer::NotDeployed] {
        let mut s = started(config(), &running('b', ""));
        update(&mut s, ActionResult::Failed);
        let mut watch = s.watches.remove(0);
        s.resolve(&mut watch, answer.clone());
        if answer == WatchAnswer::Well {
            s.resolve(&mut watch, WatchAnswer::Over);
        }
        assert_eq!(s.view().offers.len(), 0, "{answer:?}");
    }
}

#[test]
fn zero_seconds_and_a_refused_update_watch_nothing() {
    let off = Config {
        watch_seconds: 0,
        ..config()
    };
    for (config, result) in [
        (off, ActionResult::Succeeded),
        (config(), ActionResult::Refused),
        (config(), ActionResult::Cancelled),
    ] {
        let mut s = started(config, &running('b', ""));
        update(&mut s, result);
        assert!(s.watches.is_empty(), "{result:?}");
    }
}

/// The list is read after the probe: an older probe saying something else is no reason to refuse,
/// a newer one that does is.
#[test]
fn only_a_probe_that_changed_since_the_dialog_refuses() {
    let mut s = started(config(), &running('f', ""));
    act_on(&mut s);
    ask(&mut s, 1);
    type_name(&mut s, "luna");
    assert_eq!(s.actions.len(), 1, "{:?}", s.view().notice);
}

/// `Refresh`, and `luna` answers `probe`.
fn refresh(s: &mut Shell, probe: ProbeOutcome) {
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(inventory(FLEET)));
    s.probes.retain(|r| r.operation.machine == "luna");
    let mut luna = s.probes.pop().expect("probed");
    s.resolve(&mut luna, probe);
    let mut eval = s.evals.pop().expect("evaluated");
    s.evals.clear();
    for name in ["luna", "mac"] {
        let pending = path('c', "nixos-system-new");
        s.eval_item(&mut eval, name, evaluated(name, &pending));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
}

fn failed(units: &[&str]) -> WatchAnswer {
    WatchAnswer::Failed {
        units: units.iter().map(|u| (*u).to_owned()).collect(),
    }
}

fn count(view: &ViewModel) -> Option<usize> {
    match view.offers.first()?.trouble {
        OfferTrouble::Units { count, .. } => Some(count),
        _ => None,
    }
}

#[test]
fn a_refresh_compares_with_what_had_failed_before_in_every_case() {
    // It did not answer, and a refresh finds it back with two new failed units.
    let mut s = started(config(), &running('b', "old.service"));
    update(&mut s, ActionResult::Succeeded);
    let mut watch = s.watches.remove(0);
    s.resolve(&mut watch, WatchAnswer::Unreachable);
    refresh(&mut s, running('c', "old.service a.service b.service"));
    assert_eq!(count(&s.view()), Some(2), "{:?}", s.view().offers);

    // All is well again: the line goes, the watch goes on, and can put it back.
    refresh(&mut s, running('c', "old.service"));
    assert_eq!(s.view().offers.len(), 0);
    s.resolve(&mut watch, failed(&["late.service"]));
    assert_eq!(count(&s.view()), Some(1), "the watch had not ended");

    // Once the watch is over, a good probe ends the offer for good.
    s.resolve(&mut watch, WatchAnswer::Over);
    refresh(&mut s, running('c', "old.service"));
    assert_eq!(s.view().offers.len(), 0);
    refresh(&mut s, running('c', "old.service a.service"));
    assert_eq!(s.view().offers.len(), 0, "nothing is left to offer");
}

#[test]
fn a_refresh_during_the_watch_does_not_end_it() {
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Succeeded);
    let mut watch = s.watches.remove(0);
    refresh(&mut s, running('c', ""));
    s.resolve(&mut watch, failed(&["late.service"]));
    assert_eq!(count(&s.view()), Some(1));
}

#[test]
fn a_new_update_takes_the_old_offer_away() {
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Succeeded);
    let mut watch = s.watches.remove(0);
    s.resolve(&mut watch, failed(&["a.service"]));
    assert_eq!(s.view().offers.len(), 1);
    let mut probe = s.take_probe("luna");
    s.resolve(&mut probe, running('c', "a.service"));
    // What the update changed is evaluated again.
    let mut eval = s.take_eval();
    let pending = path('d', "nixos-system-newer");
    s.eval_item(&mut eval, "luna", evaluated("luna", &pending));
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    s.send(Event::UpdateSelected);
    assert_eq!(s.preflights.len(), 1, "{:?}", s.view().notice);
    let mut checks = s.take_preflight();
    s.resolve(&mut checks, clean_preflight());
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.actions.len(), 1, "{:?}", s.view().notice);
    assert!(
        s.view().offers.is_empty(),
        "about the deploy before this one"
    );
}

#[test]
fn a_reboot_leaves_the_offer() {
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Succeeded);
    let mut watch = s.watches.remove(0);
    s.resolve(&mut watch, failed(&["a.service"]));
    let mut probe = s.take_probe("luna");
    s.resolve(&mut probe, running('c', "a.service"));
    s.send(Event::RebootSelected);
    type_name(&mut s, "luna");
    assert_eq!(s.lock_requests.len(), 2, "{:?}", s.view().notice);
    assert_eq!(s.take_action().operation.kind, ActionKind::Reboot);
    assert_eq!(s.view().offers.len(), 1);
}

#[test]
fn esc_takes_one_line_and_no_other_watch() {
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Succeeded);
    let mut luna = s.watches.remove(0);
    s.resolve(&mut luna, failed(&["a.service"]));
    // With nothing on screen for it, `Esc` leaves a watch alone.
    let mut quiet = started(config(), &running('b', ""));
    update(&mut quiet, ActionResult::Succeeded);
    let mut watch = quiet.watches.remove(0);
    quiet.send(Event::OfferDismiss);
    quiet.resolve(&mut watch, failed(&["late.service"]));
    assert_eq!(quiet.view().offers.len(), 1);
    s.send(Event::OfferDismiss);
    assert_eq!(s.view().offers.len(), 0);
}

#[test]
fn what_the_watch_could_not_see_is_said_as_that() {
    for (answer, want) in [
        (WatchAnswer::Unconfirmed, OfferTrouble::Unconfirmed),
        (WatchAnswer::NotLooked, OfferTrouble::NotLooked),
    ] {
        let mut s = started(config(), &running('b', ""));
        update(&mut s, ActionResult::Failed);
        let mut watch = s.watches.remove(0);
        s.resolve(&mut watch, answer);
        assert_eq!(s.view().offers[0].trouble, want);
        s.send(Event::Rollback);
        assert!(s.view().confirm.is_none(), "{want:?}");
    }
    // Not looking says nothing about what was found before.
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Succeeded);
    let mut watch = s.watches.remove(0);
    s.resolve(&mut watch, failed(&["a.service"]));
    s.resolve(&mut watch, WatchAnswer::NotLooked);
    assert_eq!(count(&s.view()), Some(1));
}

/// A failed update whose machine still runs the old system: its failed units are not the
/// update's.
#[test]
fn a_probe_of_the_old_system_after_a_failed_update_offers_nothing() {
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Failed);
    let mut probe = s.take_probe("luna");
    s.resolve(&mut probe, running('b', "a.service"));
    assert_eq!(s.view().offers.len(), 0, "{:?}", s.view().offers);
}

#[test]
fn what_ran_before_u_is_read_with_its_checks() {
    for read in [true, false] {
        let mut s = started(config(), &running('b', ""));
        act_on(&mut s);
        s.send(Event::UpdateSelected);
        let mut baseline = s.baselines.pop().expect("asked with the checks");
        // Another computer deployed `f` since the last probe.
        s.resolve(&mut baseline, read.then(|| running('f', "theirs.service")));
        let mut checks = s.take_preflight();
        s.resolve(&mut checks, clean_preflight());
        s.send(Event::ConfirmAnswer(true));
        let mut action = s.take_action();
        s.resolve(&mut action, ended(ActionResult::Succeeded));
        let mut watch = s.watches.remove(0);
        assert_eq!(
            watch.operation.baseline,
            Some(if read {
                vec!["theirs.service".to_owned()]
            } else {
                Vec::new()
            })
        );
        s.resolve(&mut watch, failed(&["a.service"]));
        let OfferTrouble::Units { stale, .. } = s.view().offers[0].trouble.clone() else {
            panic!("units");
        };
        assert_eq!(stale, !read);
        let mut request = s
            .generations
            .pop()
            .unwrap_or_else(|| panic!("asked {read}: {:?}", s.view().offers));
        let after = Generations {
            list: vec![generation(59, 'c', true), generation(57, 'f', true)],
            current: Some(system('c')),
            profile: Some(59),
            ..generations()
        };
        s.resolve(&mut request, Ok(after));
        let OfferTrouble::Units { generation, .. } = s.view().offers[0].trouble.clone() else {
            panic!("units");
        };
        assert_eq!(
            generation,
            if read {
                OfferedGeneration::Number(57)
            } else {
                OfferedGeneration::Unknown
            }
        );
    }
}

#[test]
fn a_newer_probe_that_differs_refuses() {
    for (probe, want) in [
        (
            running('f', ""),
            "runs something else than the dialog showed",
        ),
        (unreachable("no route"), "did not answer a probe made since"),
    ] {
        let mut s = started(config(), &running('b', ""));
        act_on(&mut s);
        ask(&mut s, 1);
        assert!(s.view().confirm.is_some(), "{:?}", s.view().notice);
        refresh(&mut s, probe);
        type_name(&mut s, "luna");
        assert!(s.lock_requests.is_empty() && s.actions.is_empty());
        assert!(notice(&s.view()).contains(want), "{:?}", s.view().notice);
    }
}

#[test]
fn a_busy_auspex_does_not_open_the_dialog() {
    let mut s = started(config(), &running('b', ""));
    act_on(&mut s);
    s.send(Event::History);
    let mut request = s.generations.pop().unwrap();
    s.resolve(&mut request, Ok(generations()));
    s.send(Event::HistoryCursor(1));
    s.send(Event::UpdateSelected);
    let mut checks = s.take_preflight();
    s.resolve(&mut checks, clean_preflight());
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.actions.len(), 1, "{:?}", s.view().notice);
    s.send(Event::Rollback);
    assert!(s.view().confirm.is_none());
    assert!(
        notice(&s.view()).contains("already running"),
        "{:?}",
        s.view().notice
    );
}

fn dialog(probe: &ProbeOutcome, config: Config, listed: Generations) -> (Shell, String) {
    let mut s = started(config, probe);
    act_on(&mut s);
    s.send(Event::History);
    let mut request = s.generations.pop().unwrap();
    s.resolve(&mut request, Ok(listed));
    s.send(Event::HistoryCursor(1));
    s.send(Event::Rollback);
    let view = s.view();
    let text = view.confirm.map_or_else(
        || view.notice.clone().unwrap_or_default(),
        |c| [c.lines, c.warnings].concat().join("\n"),
    );
    (s, text)
}

#[test]
fn a_kubernetes_node_is_warned_about() {
    let node = Config {
        rolling: auspex_core::RollingConfig {
            rules: [(
                "k8s".to_owned(),
                auspex_domain::roll::RollRule {
                    kubernetes: true,
                    ..Default::default()
                },
            )]
            .into(),
            ..Config::default().rolling
        },
        ..config()
    };
    let tagged = r#"{"luna": {"deploy": {"targetHost": "root@192.168.1.11"}, "tags": ["k8s"]}}"#;
    let mut s = Shell::new();
    s.start_with(node, tagged);
    let mut probe = s.take_probe("luna");
    s.resolve(&mut probe, running('b', ""));
    s.drop_cancelled();
    s.send(Event::Search("luna".to_owned()));
    act_on(&mut s);
    ask(&mut s, 1);
    let view = s.view();
    let warnings = view.confirm.map(|c| c.warnings.join("\n"));
    assert!(
        warnings
            .as_deref()
            .is_some_and(|w| w.contains("Kubernetes node")),
        "{warnings:?} {:?}",
        view.notice
    );
}

#[test]
fn the_kernel_line_compares_the_initrd_too() {
    let store = |p: String| StorePath::new(p).unwrap();
    let booted = |initrd: &str| {
        observed(
            &path('b', "nixos-system-luna"),
            &format!(
                "booted_kernel={k}\nbooted_initrd={initrd}\n",
                k = path('k', "linux")
            ),
        )
    };
    let initrd = path('i', "initrd");
    let mut listed = generations();
    listed.list[1].kernel = Some(store(path('k', "linux")));
    listed.list[1].initrd = Some(store(initrd.clone()));
    for (seen, want) in [
        (initrd, "the one it booted"),
        (path('j', "initrd"), "a reboot is needed"),
    ] {
        let (_, text) = dialog(&booted(&seen), config(), listed.clone());
        assert!(text.contains(want), "{want}: {text}");
    }
}

#[test]
fn a_profile_that_differs_from_what_runs_is_shown_and_bound() {
    // A switch to 57 failed: the profile is there, `b` runs.
    let listed = Generations {
        profile: Some(57),
        ..generations()
    };
    let (mut s, text) = dialog(&running('b', ""), config(), listed.clone());
    assert!(
        text.contains("the system profile is at generation 57"),
        "{text}"
    );
    type_name(&mut s, "luna");
    let chosen = s.take_action().operation.rollback.unwrap();
    assert_eq!((chosen.profile, chosen.profile_store), (57, system('a')));

    // What runs can be chosen then, to put the profile back.
    let mut s = started(config(), &running('b', ""));
    act_on(&mut s);
    s.send(Event::History);
    let mut request = s.generations.pop().unwrap();
    s.resolve(&mut request, Ok(listed));
    s.send(Event::Rollback);
    assert!(s.view().confirm.is_some(), "{:?}", s.view().notice);

    // Where the profile points is not known.
    for profile in [None, Some(3)] {
        let unknown = Generations {
            profile,
            ..generations()
        };
        let (s, text) = dialog(&running('b', ""), config(), unknown);
        assert!(s.view().confirm.is_none());
        assert!(text.contains("not known"), "{text}");
    }
}

/// A machine that is gone has no ssh master, so the watch cannot look; the probe after the update
/// (or `r`) has seen that it does not answer. In either order.
#[test]
fn a_dead_machine_is_said_to_be_dead_not_unlooked_at() {
    for (result, want) in [
        (ActionResult::Succeeded, OfferTrouble::Unreachable),
        (ActionResult::Failed, OfferTrouble::Unconfirmed),
    ] {
        let mut s = started(config(), &running('b', ""));
        update(&mut s, result);
        let mut watch = s.watches.remove(0);
        s.resolve(&mut watch, WatchAnswer::NotLooked);
        assert_eq!(s.view().offers[0].trouble, OfferTrouble::NotLooked);
        let mut probe = s.take_probe("luna");
        s.resolve(&mut probe, unreachable("no route"));
        assert_eq!(s.view().offers[0].trouble, want);

        let mut s = started(config(), &running('b', ""));
        update(&mut s, result);
        let mut watch = s.watches.remove(0);
        let mut probe = s.take_probe("luna");
        s.resolve(&mut probe, unreachable("no route"));
        s.resolve(&mut watch, WatchAnswer::NotLooked);
        assert_eq!(s.view().offers[0].trouble, want);
        s.resolve(&mut watch, WatchAnswer::Over);
        assert_eq!(s.view().offers[0].trouble, want);
    }
}

/// The watch saw it well after the probe that got no answer.
#[test]
fn an_older_silent_probe_does_not_outweigh_the_watch() {
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Succeeded);
    let mut watch = s.watches.remove(0);
    let mut probe = s.take_probe("luna");
    s.resolve(&mut probe, unreachable("rebooting"));
    s.resolve(&mut watch, WatchAnswer::Well);
    assert_eq!(s.view().offers.len(), 0);
    s.resolve(&mut watch, WatchAnswer::NotLooked);
    assert_eq!(s.view().offers[0].trouble, OfferTrouble::NotLooked);
}

#[test]
fn the_dialog_says_what_is_not_compared_and_when_a_deploy_may_be_on() {
    let (_, text) = dialog(&running('b', ""), config(), generations());
    assert!(
        text.contains("ssh access of that generation is not compared"),
        "{text}"
    );
    assert!(!text.contains("a deploy may be under way"), "{text}");
    // 59 is in the profile and does not run yet.
    let ahead = Generations {
        list: vec![
            generation(59, 'c', true),
            generation(58, 'b', true),
            generation(57, 'a', true),
        ],
        profile: Some(59),
        ..generations()
    };
    let mut s = started(config(), &running('b', ""));
    act_on(&mut s);
    s.send(Event::History);
    let mut request = s.generations.pop().unwrap();
    s.resolve(&mut request, Ok(ahead));
    s.send(Event::HistoryCursor(2));
    s.send(Event::Rollback);
    let lines = s.view().confirm.expect("asked").lines.join("\n");
    assert!(lines.contains("a deploy may be under way"), "{lines}");
    // Behind what runs is what a rollback that failed leaves: no deploy is suggested.
    let behind = Generations {
        profile: Some(57),
        ..generations()
    };
    let (_, text) = dialog(&running('b', ""), config(), behind);
    assert!(!text.contains("a deploy may be under way"), "{text}");
}

/// `u`, the checks, Tab and `y`: a preview of luna is asked for and runs.
fn preview(s: &mut Shell) -> crux_core::Request<auspex_core::effects::ActionRequest> {
    s.send(Event::UpdateSelected);
    let mut checks = s.take_preflight();
    s.resolve(&mut checks, clean_preflight());
    s.send(Event::PreviewAsked);
    s.send(Event::ConfirmAnswer(true));
    let action = s.take_action();
    assert_eq!(action.operation.kind, ActionKind::Preview);
    action
}

fn preview_ended(result: ActionResult, until: Option<&str>) -> ActionEnd {
    ActionEnd {
        result,
        exit_code: None,
        summary: vec!["stopped".to_owned()],
        explanation: None,
        preview: None,
        switch_lock: until.map(str::to_owned),
    }
}

#[test]
fn a_rollback_waits_for_a_preview_and_for_the_lock_it_may_leave() {
    let mut s = started(config(), &running('b', ""));
    act_on(&mut s);
    let mut action = preview(&mut s);
    let id = action.operation.id;
    s.send(Event::History);
    let mut request = s.generations.pop().unwrap();
    s.resolve(&mut request, Ok(generations()));
    s.send(Event::HistoryCursor(1));
    s.send(Event::Rollback);
    assert!(s.view().confirm.is_none());
    assert_eq!(notice(&s.view()), "a preview of luna is already running");

    s.resolve(
        &mut action,
        preview_ended(ActionResult::Cancelled, Some("12:00")),
    );
    s.send(Event::Rollback);
    assert!(s.view().confirm.is_none());
    assert!(
        notice(&s.view()).ends_with("wait until 12:00"),
        "{}",
        notice(&s.view())
    );

    s.send(Event::SwitchLockFree {
        machine: "luna".to_owned(),
        id,
    });
    s.send(Event::Rollback);
    assert_eq!(
        s.view().confirm.expect("asked").kind,
        ConfirmKind::RollbackTyped
    );
}

#[test]
fn no_preview_while_a_rollback_runs() {
    let mut s = started(config(), &running('b', ""));
    act_on(&mut s);
    // Checks asked before the rollback are dropped by its question: their answer opens no
    // dialog to press Tab in.
    s.send(Event::UpdateSelected);
    let mut checks = s.take_preflight();
    ask(&mut s, 1);
    type_name(&mut s, "luna");
    let action = s.take_action();
    assert_eq!(action.operation.kind, ActionKind::Rollback);
    s.resolve(&mut checks, clean_preflight());
    assert!(s.view().confirm.is_none());
    s.send(Event::UpdateSelected);
    assert!(
        notice(&s.view()).contains("rollback of luna is already running"),
        "{}",
        notice(&s.view())
    );
    s.send(Event::PreviewAsked);
    assert!(s.view().confirm.is_none() && s.actions.is_empty());
}

#[test]
fn the_keys_of_an_offer_reach_no_machine_the_filter_hides() {
    let mut s = started(config(), &running('b', ""));
    update(&mut s, ActionResult::Succeeded);
    let mut watch = s.watches.remove(0);
    s.resolve(
        &mut watch,
        WatchAnswer::Failed {
            units: vec!["a.service".to_owned()],
        },
    );
    s.send(Event::Filter(vec!["tag=desk".to_owned()]));
    s.send(Event::OfferDismiss);
    assert_eq!(s.view().offers.len(), 1, "not dismissed unseen");
    s.send(Event::Rollback);
    assert!(s.view().confirm.is_none());
    s.send(Event::Filter(Vec::new()));
    s.send(Event::OfferDismiss);
    assert_eq!(s.view().offers.len(), 0);
}

/// While the list is read again, and after it failed, there are no rows: nothing is hidden.
#[test]
fn with_no_rows_the_filter_hides_no_offer() {
    for failed in [false, true] {
        let mut s = started(config(), &running('b', ""));
        update(&mut s, ActionResult::Succeeded);
        let mut watch = s.watches.remove(0);
        s.resolve(
            &mut watch,
            WatchAnswer::Failed {
                units: vec!["a.service".to_owned()],
            },
        );
        s.send(Event::Filter(vec!["tag=base".to_owned()]));
        s.send(Event::Refresh);
        if failed {
            let mut list = s.take_inventory();
            s.resolve(&mut list, Err("boom".to_owned()));
        }
        assert!(!s.view().hides("luna"), "failed: {failed}");
        assert_eq!(s.view().offers.len(), 1);
        s.send(Event::OfferDismiss);
        assert_eq!(s.view().offers.len(), 0, "failed: {failed}");
    }
}
