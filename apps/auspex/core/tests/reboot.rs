//! `X`: the reboot's guards in the core. No I/O: the requests are kept and answered by hand, so
//! nothing here can reach a machine.

mod support;

use std::collections::BTreeSet;

use auspex_core::effects::{ActionEnd, ActionKind, ActionResult, EvalAnswer};
use auspex_core::{
    ActionStatus, Config, ConfirmKind, Event, FreezeConfig, RollingConfig, SavedFreezes,
};
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::roll::RollRule;
use support::{Shell, THREE, eval_failed, evaluated, inventory, observed, path, unreachable};

fn config() -> Config {
    Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        rolling: RollingConfig {
            rules: [(
                "taghmata".to_owned(),
                RollRule {
                    kubernetes: true,
                    ..RollRule::default()
                },
            )]
            .into(),
            ready_timeout_seconds: 420,
            poll_interval_seconds: 7,
            ..RollingConfig::default()
        },
        ..Config::default()
    }
}

/// The booted and current kernel and initrd are one, so no reboot is needed.
fn current(kernel_changed: bool) -> ProbeOutcome {
    let booted = path('a', "linux");
    let now = path(if kernel_changed { 'b' } else { 'a' }, "linux");
    observed(
        &path('a', "nixos-system-x"),
        &format!(
            "booted_kernel={booted}\ncurrent_kernel={now}\nbooted_initrd={booted}\n\
             current_initrd={booted}\n"
        ),
    )
}

/// The fleet of `json`, each machine evaluated (or not) and probed with `probe`; the first row is
/// selected.
fn settled_with(config: Config, json: &str, evaluates: bool, probe: &ProbeOutcome) -> Shell {
    let mut s = Shell::new();
    s.start_with(config, json);
    let names: Vec<String> = inventory(json).into_iter().map(|m| m.name).collect();
    let mut eval = s.take_eval();
    for m in &names {
        let outcome = if evaluates {
            evaluated(m, &path('b', "nixos-system-new"))
        } else {
            eval_failed(m, &["error: broken"])
        };
        s.eval_item(&mut eval, m, outcome);
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    while !s.probes.is_empty() {
        let mut r = s.probes.remove(0);
        s.resolve(&mut r, probe.clone());
    }
    s
}

fn settled() -> Shell {
    let mut s = settled_with(config(), THREE, true, &current(true));
    act_on(&mut s);
    s
}

fn act_on(s: &mut Shell) {
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
}

fn type_name(s: &mut Shell, name: &str) {
    for c in name.chars() {
        s.send(Event::ConfirmChar(c));
    }
}

/// `X`, the name, Enter.
fn reboot(s: &mut Shell, name: &str) {
    s.send(Event::RebootSelected);
    type_name(s, name);
    s.send(Event::ConfirmSubmit);
}

fn notice(s: &Shell) -> String {
    s.view().notice.unwrap_or_default()
}

fn nothing_asked(s: &Shell) {
    assert!(s.actions.is_empty(), "no action");
    assert!(s.lock_requests.is_empty(), "no lock");
}

/// `X` refuses with `why` in the status bar and asks nothing.
fn refused(s: &mut Shell, why: &str) {
    s.send(Event::RebootSelected);
    assert!(notice(s).contains(why), "{:?} lacks {why:?}", notice(s));
    assert!(s.view().confirm.is_none(), "no question");
    nothing_asked(s);
}

/// The dialog opens as a refusal: no typed name, and typing and Enter do nothing.
fn refused_in_the_dialog(s: &mut Shell, why: &str) {
    s.send(Event::RebootSelected);
    let c = s.view().confirm.expect("a dialog");
    assert_eq!(c.kind, ConfirmKind::Refused);
    assert!(c.typed.is_none());
    assert!(
        c.refusals.iter().any(|r| r.contains(why)),
        "{:?} lacks {why:?}",
        c.refusals
    );
    type_name(s, "luna");
    s.send(Event::ConfirmSubmit);
    s.send(Event::ConfirmAnswer(true));
    nothing_asked(s);
}

#[test]
fn the_typed_name_reboots_the_selected_machine_under_the_fleets_lock() {
    let mut s = settled();
    s.send(Event::RebootSelected);
    let c = s.view().confirm.expect("a question");
    assert_eq!(c.kind, ConfirmKind::RebootTyped);
    assert_eq!(c.typed.as_ref().unwrap().expected, "luna");
    assert!(c.question.contains("Type luna"), "{}", c.question);
    nothing_asked(&s);
    type_name(&mut s, "luna");
    nothing_asked(&s);
    s.send(Event::ConfirmSubmit);
    let mut action = s.take_action();
    let op = &action.operation;
    assert_eq!(op.kind, ActionKind::Reboot);
    assert_eq!(op.machine, "luna");
    assert_eq!(op.target.as_deref(), Some("root@192.168.1.11"));
    assert_eq!((op.wait_seconds, op.poll_seconds), (420, 7));
    assert_eq!(s.lock_requests[0].what, "reboot luna");
    assert!(s.unlocks.is_empty(), "held while it runs");
    s.resolve(
        &mut action,
        ActionEnd {
            result: ActionResult::Succeeded,
            exit_code: None,
            summary: Vec::new(),
            explanation: None,
            preview: None,
            switch_lock: None,
        },
    );
    assert_eq!(s.unlocks, [s.lock_requests[0].id]);
}

#[test]
fn every_end_lets_the_lock_go_and_probes_the_machine_again() {
    for result in [
        ActionResult::Succeeded,
        ActionResult::Failed,
        ActionResult::TimedOut,
        ActionResult::Cancelled,
        ActionResult::Refused,
    ] {
        let mut s = settled();
        reboot(&mut s, "luna");
        let mut action = s.take_action();
        assert!(s.probes.is_empty());
        s.resolve(
            &mut action,
            ActionEnd {
                result,
                exit_code: None,
                summary: Vec::new(),
                explanation: None,
                preview: None,
                switch_lock: None,
            },
        );
        assert_eq!(s.unlocks, [s.lock_requests[0].id], "{result:?}");
        assert_eq!(s.take_probe("luna").operation.machine, "luna", "{result:?}");
    }
}

#[test]
fn observe_mode_and_a_headless_core_reboot_nothing() {
    let mut s = settled_with(config(), THREE, true, &current(true));
    refused(&mut s, "act mode is off");
    let mut headless = settled_with(
        Config {
            allow_act: false,
            ..config()
        },
        THREE,
        true,
        &current(true),
    );
    act_on(&mut headless);
    refused(&mut headless, "act mode is off");
    // Turned off with the dialog open: the question goes with it.
    act_on(&mut s);
    s.send(Event::RebootSelected);
    s.send(Event::ToggleAct);
    type_name(&mut s, "luna");
    s.send(Event::ConfirmSubmit);
    nothing_asked(&s);
}

#[test]
fn y_never_confirms_and_any_other_answer_cancels() {
    let mut s = settled();
    s.send(Event::RebootSelected);
    s.send(Event::ConfirmAnswer(true));
    assert!(s.view().confirm.is_some(), "y leaves it open");
    nothing_asked(&s);
    s.send(Event::ConfirmAnswer(false));
    assert!(s.view().confirm.is_none());
    // Even after the name is typed, only Enter confirms.
    s.send(Event::RebootSelected);
    type_name(&mut s, "luna");
    s.send(Event::ConfirmAnswer(true));
    nothing_asked(&s);
}

#[test]
fn a_wrong_name_reboots_nothing() {
    let mut s = settled();
    for wrong in ["", "lun", "lunaa", "Luna", "sol"] {
        s.send(Event::RebootSelected);
        type_name(&mut s, wrong);
        s.send(Event::ConfirmSubmit);
        let typed = s.view().confirm.expect("still open").typed.unwrap();
        assert!(typed.mismatch, "{wrong:?}");
        nothing_asked(&s);
        s.send(Event::ConfirmAnswer(false));
    }
}

#[test]
fn a_public_machine_and_a_broken_evaluation_are_rebooted_the_same_way() {
    let public = Config {
        access_check: false,
        public_machines: BTreeSet::from(["luna".to_owned()]),
        ..config()
    };
    let mut s = settled_with(public, THREE, false, &current(true));
    act_on(&mut s);
    reboot(&mut s, "luna");
    assert_eq!(s.take_action().operation.machine, "luna");
}

#[test]
fn a_frozen_machine_and_unknown_freezes_are_refused() {
    for (saved, declared, why) in [
        (
            SavedFreezes::Known(BTreeSet::from(["luna".to_owned()])),
            BTreeSet::new(),
            "luna is frozen",
        ),
        (
            SavedFreezes::default(),
            BTreeSet::from(["luna".to_owned()]),
            "frozen in config.toml",
        ),
        (
            SavedFreezes::Unknown("bad file".to_owned()),
            BTreeSet::new(),
            "which machines are frozen is unknown (bad file); not rebooting luna",
        ),
    ] {
        let config = Config {
            freeze: FreezeConfig { declared, saved },
            ..config()
        };
        let mut s = settled_with(config, THREE, true, &current(true));
        act_on(&mut s);
        refused(&mut s, why);
    }
}

#[test]
fn a_mac_and_a_machine_without_a_usable_target_are_refused() {
    let mut s = settled_with(
        config(),
        r#"{"mac": {"deploy": {"targetHost": "root@192.168.1.9"}, "machineClass": "darwin"}}"#,
        true,
        &current(true),
    );
    act_on(&mut s);
    refused(&mut s, "mac is a Mac");
    let mut s = settled_with(
        config(),
        r#"{"bad": {"deploy": {"targetHost": "root@-oProxyCommand"}}}"#,
        true,
        &current(true),
    );
    act_on(&mut s);
    refused(&mut s, "no usable ssh target");
}

#[test]
fn a_malformed_or_unknown_name_is_refused() {
    let mut s = Shell::new();
    s.send(Event::Start(config()));
    let mut list = s.take_inventory();
    let mut bad = inventory(THREE).remove(0);
    bad.name = "-h".to_owned();
    s.resolve(&mut list, Ok(vec![bad]));
    act_on(&mut s);
    refused(&mut s, "not a plain machine name");

    // Unknown: gone from the inventory while the dialog was open.
    let mut s = settled();
    s.send(Event::RebootSelected);
    type_name(&mut s, "luna");
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    s.resolve(
        &mut list,
        Ok(inventory(
            r#"{"sol": {"deploy": {"targetHost": "root@192.168.1.12"}}}"#,
        )),
    );
    s.send(Event::ConfirmSubmit);
    assert!(
        notice(&s).contains("not in the inventory"),
        "{}",
        notice(&s)
    );
    nothing_asked(&s);
}

/// The wildcard-DNS trap: the name would reboot whatever answers at that address.
#[test]
fn a_shared_or_unresolved_address_is_refused() {
    let mut s = settled_with(
        config(),
        r#"{"luna": {"deploy": {"targetHost": "root@192.168.1.11"}},
            "sol": {"deploy": {"targetHost": "admin@192.168.1.11"}}}"#,
        true,
        &current(true),
    );
    act_on(&mut s);
    refused_in_the_dialog(&mut s, "a reboot could land on the wrong machine");

    let named = r#"{"luna": {"deploy": {"targetHost": "root@luna.example.org"}}}"#;
    let mut s = settled_with(config(), named, true, &current(true));
    act_on(&mut s);
    refused_in_the_dialog(&mut s, "still resolving addresses");
}

#[test]
fn a_reboot_is_refused_while_something_else_runs() {
    let mut s = settled();
    reboot(&mut s, "luna");
    let _running = s.take_action();
    s.send(Event::MoveDown(1));
    refused_while(&mut s, "a reboot of luna is already running");
    s.send(Event::UpdateSelected);
    assert!(notice(&s).contains("a reboot of luna is already running"));
    s.send(Event::UpdateAll);
    assert!(notice(&s).contains("a reboot of luna is already running"));

    // An update holding the lock, and one waiting for it.
    let mut s = settled();
    s.hold_lock = true;
    reboot(&mut s, "luna");
    s.send(Event::RebootSelected);
    assert!(notice(&s).contains("starting"), "{}", notice(&s));
    assert_eq!(s.lock_requests.len(), 1);
}

fn refused_while(s: &mut Shell, why: &str) {
    let locks = s.lock_requests.len();
    s.send(Event::RebootSelected);
    assert!(notice(s).contains(why), "{}", notice(s));
    assert!(s.view().confirm.is_none());
    assert!(s.actions.is_empty());
    assert_eq!(s.lock_requests.len(), locks);
}

#[test]
fn the_freeze_file_is_read_again_and_a_freeze_in_it_stops_the_reboot() {
    let mut s = settled();
    s.freeze_file = Ok(BTreeSet::from(["luna".to_owned()]));
    reboot(&mut s, "luna");
    assert!(notice(&s).contains("luna is frozen"), "{}", notice(&s));
    nothing_asked(&s);

    let mut s = settled();
    s.freeze_file = Err("unreadable".to_owned());
    reboot(&mut s, "luna");
    assert!(notice(&s).contains("not rebooting luna"), "{}", notice(&s));
    nothing_asked(&s);
}

#[test]
fn a_lock_held_elsewhere_stops_the_reboot() {
    let mut s = settled();
    s.lock_answer = Err("another auspex is updating this fleet".to_owned());
    reboot(&mut s, "luna");
    assert_eq!(
        notice(&s),
        "not rebooting: another auspex is updating this fleet"
    );
    assert!(s.actions.is_empty());
}

#[test]
fn what_changes_while_the_lock_is_taken_stops_the_reboot_and_lets_it_go() {
    // Act mode turned off.
    let mut s = settled();
    s.hold_lock = true;
    reboot(&mut s, "luna");
    s.send(Event::ToggleAct);
    let mut lock = s.held_locks.remove(0);
    s.resolve(&mut lock, Ok(()));
    assert!(s.actions.is_empty());
    assert_eq!(s.unlocks, [lock.operation.id]);

    // The machine frozen with `f`.
    let mut s = settled();
    s.hold_lock = true;
    reboot(&mut s, "luna");
    s.send(Event::ToggleFreeze);
    let mut lock = s.held_locks.remove(0);
    s.resolve(&mut lock, Ok(()));
    assert!(s.actions.is_empty(), "{}", notice(&s));
    assert_eq!(s.unlocks, [lock.operation.id]);
}

#[test]
fn an_address_that_became_shared_while_the_dialog_was_open_stops_the_reboot() {
    let mut s = settled();
    s.send(Event::RebootSelected);
    type_name(&mut s, "luna");
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    s.resolve(
        &mut list,
        Ok(inventory(
            r#"{"luna": {"deploy": {"targetHost": "root@192.168.1.11"}},
                "sol": {"deploy": {"targetHost": "root@192.168.1.11"}}}"#,
        )),
    );
    s.send(Event::ConfirmSubmit);
    assert!(
        notice(&s).contains("not rebooting luna: ") && notice(&s).contains("wrong machine"),
        "{}",
        notice(&s)
    );
    nothing_asked(&s);
}

#[test]
fn the_warnings_say_node_not_needed_and_unreachable() {
    let tagged =
        r#"{"luna": {"deploy": {"targetHost": "root@192.168.1.11"}, "tags": ["taghmata"]}}"#;
    let warnings = |json: &str, probe: &ProbeOutcome| {
        let mut s = settled_with(config(), json, true, probe);
        act_on(&mut s);
        s.send(Event::RebootSelected);
        s.view().confirm.expect("a dialog").warnings.join("\n")
    };
    let node = warnings(tagged, &current(false));
    assert!(node.contains("is a Kubernetes node: nothing is cordoned or drained"));
    assert!(node.contains("does not need a reboot"), "{node}");
    assert_eq!(warnings(THREE, &current(true)), "");
    assert!(warnings(THREE, &unreachable("no route")).contains("did not answer the last probe"));
    // Unknown is not "not needed".
    assert_eq!(warnings(THREE, &observed(&path('a', "x"), "")), "");
}

#[test]
fn new_warnings_at_enter_are_asked_about_again() {
    let mut s = settled();
    s.send(Event::RebootSelected);
    type_name(&mut s, "luna");
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(inventory(THREE)));
    let mut luna = s.take_probe("luna");
    s.resolve(&mut luna, unreachable("no route"));
    s.send(Event::ConfirmSubmit);
    nothing_asked(&s);
    let c = s.view().confirm.expect("asked again");
    assert_eq!(c.typed.unwrap().text, "", "the name is typed anew");
    assert!(notice(&s).contains("asking again"));
}

#[test]
fn quitting_during_a_reboot_says_it_goes_ahead() {
    let mut s = settled();
    reboot(&mut s, "luna");
    let mut action = s.take_action();
    s.send(Event::Quit);
    let q = s.view().confirm.expect("asks").question;
    assert!(q.starts_with("a reboot of luna is running"), "{q}");
    assert!(q.contains("goes ahead"), "{q}");
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.cancels.last(), Some(&action.operation.id));
    assert!(!s.view().quit);
    assert_eq!(s.view().action.unwrap().status, ActionStatus::Stopping);
    s.resolve(
        &mut action,
        ActionEnd {
            result: ActionResult::Cancelled,
            exit_code: None,
            summary: Vec::new(),
            explanation: None,
            preview: None,
            switch_lock: None,
        },
    );
    assert!(s.view().quit);
}

/// The address half of the check under the lock. A refresh is refused while the lock is awaited,
/// so only a new start can change the addresses then.
#[test]
fn an_address_shared_while_the_lock_is_awaited_stops_the_reboot() {
    let mut s = settled();
    s.hold_lock = true;
    reboot(&mut s, "luna");
    s.send(Event::Refresh);
    assert!(
        notice(&s).contains("a reboot is starting"),
        "{}",
        notice(&s)
    );
    s.start_with(
        config(),
        r#"{"luna": {"deploy": {"targetHost": "root@192.168.1.11"}},
            "sol": {"deploy": {"targetHost": "root@192.168.1.11"}}}"#,
    );
    let mut lock = s.held_locks.remove(0);
    s.resolve(&mut lock, Ok(()));
    assert!(s.actions.is_empty());
    assert_eq!(s.unlocks, [lock.operation.id]);
    assert!(notice(&s).contains("wrong machine"), "{}", notice(&s));
}

#[test]
fn drain_and_etcd_groups_are_nodes_too() {
    let tagged = r#"{"luna": {"deploy": {"targetHost": "root@192.168.1.11"}, "tags": ["g"]}}"#;
    for rule in [
        RollRule {
            drain: true,
            ..RollRule::default()
        },
        RollRule {
            etcd: true,
            ..RollRule::default()
        },
    ] {
        let mut config = config();
        config.rolling.rules = [("g".to_owned(), rule)].into();
        let mut s = settled_with(config, tagged, true, &current(true));
        act_on(&mut s);
        s.send(Event::RebootSelected);
        let c = s.view().confirm.expect("a dialog");
        assert!(c.warnings.join("\n").contains("Kubernetes node"), "{c:?}");
    }
}

#[test]
fn the_dialog_and_the_next_key_speak_of_a_reboot() {
    let mut s = settled();
    s.send(Event::RebootSelected);
    let q = s.view().confirm.expect("asks").question;
    assert!(q.contains("Nothing is cordoned or drained"), "{q}");
    s.send(Event::ConfirmAnswer(false));
    s.hold_lock = true;
    reboot(&mut s, "luna");
    s.send(Event::UpdateSelected);
    assert!(
        notice(&s).contains("a reboot is starting"),
        "{}",
        notice(&s)
    );
}
