//! `U`, decided by the core alone: a hand-driven shell, no process, no clock.
//!
//! The fleet is the one the feature was written for, in miniature: `luna`, `mars`, `sol` and
//! `terra` are the cluster (rolling tag `taghmata`, Kubernetes), `alfrost` and `cerberus` are
//! machines of no rolling tag. Every test names the rule it pins; the report lists how each was
//! broken to see it fail.

mod support;

use std::collections::{BTreeMap, BTreeSet};

use auspex_core::effects::{
    ActionEnd, ActionRequest, ActionResult, AwaitRequest, EndResult, EvalAnswer, KubeOp, KubeReply,
    KubeRequest, LogOp, PreflightAnswer, PreflightRequest,
};
use auspex_core::{
    AlertmanagerConfig, Config, ConfirmKind, Event, FreezeConfig, Mode, OfferTrouble, Phase,
    RollState, RollStatus, RollingConfig, SavedFreezes, WatchAnswer,
};
use auspex_domain::notify::{Counts, Message};
use auspex_domain::preflight::{Edits, TreeState};
use auspex_domain::roll::{ClusterId, EtcdPod, Node, RollRule};
use auspex_domain::status::Badge;
use crux_core::Request;
use support::{Shell, clean_preflight, evaluated, inventory, observed, path, unreachable};

const FLEET: &str = r#"{
  "alfrost":  {"deploy": {"targetHost": "root@192.168.1.1"}},
  "cerberus": {"deploy": {"targetHost": "root@192.168.1.2"}},
  "luna":     {"tags": ["taghmata", "skitarii"], "deploy": {"targetHost": "root@192.168.1.11"}},
  "mars":     {"tags": ["taghmata"],             "deploy": {"targetHost": "root@192.168.1.12"}},
  "sol":      {"tags": ["taghmata", "skitarii"], "deploy": {"targetHost": "root@192.168.1.13"}},
  "terra":    {"tags": ["taghmata", "skitarii"], "deploy": {"targetHost": "root@192.168.1.14"}}
}"#;

const ALL: [&str; 6] = ["alfrost", "cerberus", "luna", "mars", "sol", "terra"];
const CLUSTER: [&str; 4] = ["luna", "mars", "sol", "terra"];

fn old(m: &str) -> String {
    path('a', &format!("nixos-system-{m}-old"))
}

fn new(m: &str) -> String {
    path('b', &format!("nixos-system-{m}-new"))
}

fn config_with(rule: RollRule, parallel: usize) -> Config {
    Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        rolling: RollingConfig {
            rules: [("taghmata".to_owned(), rule)].into(),
            parallel,
            ..RollingConfig::default()
        },
        ..Config::default()
    }
}

fn k8s() -> RollRule {
    RollRule {
        kubernetes: true,
        ..RollRule::default()
    }
}

const fn draining() -> RollRule {
    RollRule {
        kubernetes: true,
        drain: true,
        drain_timeout_seconds: 600,
        etcd: false,
    }
}

/// The six machines, scanned to the end, each running `old` and evaluating to `new`, in act mode.
fn settled(config: Config) -> Shell {
    settled_with(config, |_| String::new())
}

/// [`settled`], with `extra(machine)` more probe lines for each machine.
fn settled_with(config: Config, extra: impl Fn(&str) -> String) -> Shell {
    let mut s = Shell::new();
    s.start_with(config, FLEET);
    let mut eval = s.take_eval();
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ALL {
        s.probe(m, observed(&old(m), &extra(m)));
    }
    assert_eq!(s.view().refresh.phase, Phase::Settled);
    assert_eq!(s.row("luna").status, Badge::UpdatePending);
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.view().mode, Mode::Act);
    s
}

fn node(name: &str, ready: bool, cordoned: bool) -> Node {
    Node {
        name: name.to_owned(),
        ready,
        cordoned,
        heartbeat: None,
        condition: None,
        lease: None,
        etcd: false,
    }
}

fn cluster() -> ClusterId {
    ClusterId {
        context: "rke2".to_owned(),
        server: "https://10.0.0.1:6443".to_owned(),
        kubeconfig: "/k/config".to_owned(),
    }
}

fn healthy_cluster() -> Vec<Node> {
    CLUSTER.iter().map(|n| node(n, true, false)).collect()
}

/// The one Kubernetes request outstanding, taken.
fn take_kube(s: &mut Shell) -> Request<KubeRequest> {
    assert_eq!(
        s.kubes.len(),
        1,
        "one call to the cluster outstanding, got {:?}",
        s.kubes.iter().map(|k| &k.operation.op).collect::<Vec<_>>()
    );
    s.kubes.remove(0)
}

/// The plan asks which cluster this is, then for its nodes: answers both.
fn answer_nodes(s: &mut Shell, nodes: Vec<Node>) {
    let mut k = take_kube(s);
    assert_eq!(k.operation.op, KubeOp::Context);
    assert_eq!(
        k.operation.context, None,
        "the question that names the context has none"
    );
    s.resolve(&mut k, Ok(KubeReply::Cluster(cluster())));
    let mut k = take_kube(s);
    assert_eq!(k.operation.op, KubeOp::Nodes);
    assert_eq!(k.operation.context.as_deref(), Some("rke2"));
    s.resolve(&mut k, Ok(KubeReply::Nodes(nodes)));
}

fn take_preflight(s: &mut Shell, machine: &str) -> Request<PreflightRequest> {
    let i = s
        .preflights
        .iter()
        .position(|r| r.operation.machine == machine)
        .unwrap_or_else(|| panic!("no checks asked for {machine}"));
    s.preflights.remove(i)
}

fn take_action(s: &mut Shell, machine: &str) -> Request<ActionRequest> {
    let i = s
        .actions
        .iter()
        .position(|r| r.operation.machine == machine)
        .unwrap_or_else(|| panic!("no update of {machine} requested"));
    s.actions.remove(i)
}

fn take_await(s: &mut Shell, machine: &str) -> Request<AwaitRequest> {
    let i = s
        .awaits
        .iter()
        .position(|r| r.operation.machine == machine)
        .unwrap_or_else(|| panic!("no wait for {machine}"));
    s.awaits.remove(i)
}

fn preflights(s: &Shell) -> BTreeSet<String> {
    s.preflights
        .iter()
        .map(|r| r.operation.machine.clone())
        .collect()
}

fn actions(s: &Shell) -> BTreeSet<String> {
    s.actions
        .iter()
        .map(|r| r.operation.machine.clone())
        .collect()
}

fn state(s: &Shell, machine: &str) -> RollState {
    s.view()
        .roll
        .expect("a roll")
        .machines
        .into_iter()
        .find(|m| m.name == machine)
        .unwrap_or_else(|| panic!("{machine} is not in the roll"))
        .state
}

fn ended(result: ActionResult) -> ActionEnd {
    ActionEnd {
        result,
        exit_code: match result {
            ActionResult::Succeeded => Some(0),
            ActionResult::Failed => Some(1),
            _ => None,
        },
        summary: vec!["the last line".to_owned()],
        explanation: None,
        preview: None,
        switch_lock: None,
    }
}

/// `U`, the cluster's answer when it is asked for, and `y`.
fn start(s: &mut Shell, nodes: Vec<Node>) {
    s.send(Event::UpdateAll);
    if !s.kubes.is_empty() {
        answer_nodes(s, nodes);
    }
    let q = s.view().confirm.expect("the plan is asked about");
    assert_eq!(q.kind, ConfirmKind::UpdateAll, "{q:?}");
    s.send(Event::ConfirmAnswer(true));
    assert!(s.view().roll.is_some());
}

/// Answers the checks of `machine` cleanly, then its baseline probe, then (a machine of the cluster)
/// the read of the cluster that comes before it goes out of service.
fn pass_checks(s: &mut Shell, machine: &str) {
    let mut p = take_preflight(s, machine);
    s.resolve(&mut p, clean_preflight());
    s.probe(machine, observed(&old(machine), ""));
    if CLUSTER.contains(&machine)
        && let Some(i) = s.kubes.iter().position(|k| k.operation.op == KubeOp::Nodes)
    {
        let mut k = s.kubes.remove(i);
        s.resolve(&mut k, Ok(KubeReply::Nodes(healthy_cluster())));
    }
}

/// A whole machine, start to finish, with nothing special: checks, update, healthy.
fn finish_machine(s: &mut Shell, machine: &str) {
    pass_checks(s, machine);
    let mut a = take_action(s, machine);
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(s, machine);
    s.resolve(&mut w, Ok(()));
}

fn notice(s: &Shell) -> String {
    s.view().notice.expect("a notice")
}

fn log_lines(s: &Shell) -> Vec<String> {
    s.logs
        .iter()
        .filter_map(|l| match &l.op {
            LogOp::Line { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// The question
// ---------------------------------------------------------------------------------------

/// One question for the whole plan, with the order, what runs in parallel and what is skipped;
/// and nothing is requested before the `y`.
#[test]
fn the_plan_is_one_question_listing_the_order_the_parallelism_and_what_is_skipped() {
    let mut s = settled(Config {
        freeze: FreezeConfig {
            declared: ["cerberus".to_owned()].into(),
            saved: SavedFreezes::default(),
        },
        access_check: false,
        public_machines: ["alfrost".to_owned()].into(),
        ..config_with(draining(), 2)
    });
    s.send(Event::UpdateAll);
    let checking = s.view().confirm.expect("the cluster is being read first");
    assert_eq!(checking.kind, ConfirmKind::CheckingCluster);
    answer_nodes(&mut s, healthy_cluster());
    let q = s.view().confirm.expect("the plan");
    assert_eq!(q.kind, ConfirmKind::UpdateAll);
    assert_eq!(
        q.lines,
        [
            "update 4 machines:",
            "cluster: context rke2 (https://10.0.0.1:6443); every kubectl call is pinned to it",
            "fleet repository: HEAD 1a2b3c4d5e6f",
            "rolling taghmata (one at a time; each node must be Ready before the next; drains \
             and uncordons luna (600s), mars (600s), sol (600s), terra (600s)): \
             luna → mars → sol → terra",
            "at most 1 machine updating at once over the whole run (parallel = 2)",
            "skipped alfrost: marked public: its name has to be typed, so update it with u",
            "skipped cerberus: frozen",
            "each machine is checked at its turn: a refusal skips it, the first failure stops \
             the whole run (only an update already begun finishes), and a fleet repository that is not as it was at the y (a new warning, another commit, other uncommitted changes) refuses it",
        ]
    );
    assert_eq!(q.question, "update 4 machines as listed above? y/N");
    assert!(s.preflights.is_empty() && s.actions.is_empty() && s.kubes.is_empty());
    assert!(s.view().roll.is_none(), "nothing has started");
    // Anything but y is no.
    s.send(Event::ConfirmAnswer(false));
    assert!(s.view().roll.is_none() && s.preflights.is_empty());
}

#[test]
fn free_machines_are_listed_with_their_parallel_limit() {
    let mut s = settled(config_with(k8s(), 2));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    assert_eq!(
        lines[3],
        "rolling taghmata (one at a time; each node must be Ready before the next): \
         luna → mars → sol → terra"
    );
    assert_eq!(lines[4], "no rolling tag: alfrost, cerberus");
    assert_eq!(
        lines[5],
        "at most 2 machines updating at once over the whole run (parallel = 2), never two of one \
         rolling group or of the cluster's groups"
    );
}

// ---------------------------------------------------------------------------------------
// Order and parallelism
// ---------------------------------------------------------------------------------------

/// Machines sharing a rolling tag never update at the same time, whatever order the answers
/// arrive in; with two at once over the run, a group runs beside one free machine.
#[test]
fn a_rolling_group_is_one_machine_at_a_time_in_name_order_beside_the_free_ones() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    // luna (the group's first) and alfrost (the first free one): two in all.
    assert_eq!(
        preflights(&s),
        ["alfrost".to_owned(), "luna".to_owned()].into()
    );

    // Whatever else happens, mars waits for luna's whole turn.
    pass_checks(&mut s, "alfrost");
    pass_checks(&mut s, "luna");
    assert_eq!(
        actions(&s),
        ["alfrost".to_owned(), "luna".to_owned()].into()
    );
    let mut luna = take_action(&mut s, "luna");
    assert!(s.preflights.is_empty(), "mars waits");
    s.resolve(&mut luna, ended(ActionResult::Succeeded));
    assert!(s.preflights.is_empty(), "mars waits for luna to be healthy");
    assert_eq!(state(&s, "luna"), RollState::Waiting);
    let wait = take_await(&mut s, "luna");
    assert_eq!(wait.operation.node.as_deref(), Some("luna"), "its node too");
    assert_eq!(wait.operation.expect.as_str(), new("luna"));
    let mut wait = wait;
    s.resolve(&mut wait, Ok(()));
    assert_eq!(state(&s, "luna"), RollState::Done);
    assert_eq!(preflights(&s), ["mars".to_owned()].into(), "now mars");

    // Two at once over the run: cerberus starts when alfrost is over, not before.
    assert!(!preflights(&s).contains("cerberus"));
    let mut alfrost = take_action(&mut s, "alfrost");
    s.resolve(&mut alfrost, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "alfrost");
    assert_eq!(
        w.operation.node, None,
        "a free machine has no node to wait for"
    );
    s.resolve(&mut w, Ok(()));
    assert_eq!(
        preflights(&s),
        ["cerberus".to_owned(), "mars".to_owned()].into()
    );
}

/// The invariant itself, checked after every step of a whole roll with arbitrary completion
/// order: at no moment are two machines of the cluster between "checks asked" and "ended".
#[test]
fn never_two_machines_of_one_rolling_tag_at_once_through_a_whole_roll() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    let busy = |s: &Shell| {
        CLUSTER
            .iter()
            .filter(|m| {
                !matches!(
                    state(s, m),
                    RollState::Queued
                        | RollState::Done
                        | RollState::Refused(_)
                        | RollState::Failed(_)
                        | RollState::Skipped(_)
                        | RollState::Cancelled
                )
            })
            .count()
    };
    let mut turns = 0;
    while s
        .view()
        .roll
        .as_ref()
        .is_some_and(|r| r.status == RollStatus::Running)
    {
        assert!(
            busy(&s) <= 1,
            "two cluster machines at once: {:?}",
            s.view().roll
        );
        // Always advance the one that is furthest on, in whatever kind of request it waits.
        if let Some(m) = s.awaits.first().map(|r| r.operation.machine.clone()) {
            let mut w = take_await(&mut s, &m);
            s.resolve(&mut w, Ok(()));
        } else if let Some(m) = s.actions.first().map(|r| r.operation.machine.clone()) {
            let mut a = take_action(&mut s, &m);
            s.resolve(&mut a, ended(ActionResult::Succeeded));
        } else if let Some(m) = s.preflights.first().map(|r| r.operation.machine.clone()) {
            pass_checks(&mut s, &m);
        } else {
            panic!("stuck: {:?}", s.view().roll);
        }
        turns += 1;
        assert!(turns < 100);
    }
    let roll = s.view().roll.unwrap();
    assert_eq!(roll.status, RollStatus::Ended);
    assert!(
        roll.machines.iter().all(|m| m.state == RollState::Done),
        "{roll:?}"
    );
    assert_eq!(roll.finished(), 6);
}

// ---------------------------------------------------------------------------------------
// Kubernetes
// ---------------------------------------------------------------------------------------

/// Any `NotReady` or cordoned node of the cluster refuses the roll of the cluster's machines;
/// the free machines are still offered.
#[test]
fn a_cluster_with_a_notready_or_cordoned_node_is_not_rolled_and_says_why() {
    for (bad, expect) in [
        (node("sol", false, false), "node sol is NotReady"),
        (node("sol", true, true), "node sol is cordoned"),
    ] {
        let mut s = settled(config_with(k8s(), 2));
        s.send(Event::UpdateAll);
        let mut nodes = healthy_cluster();
        nodes.retain(|n| n.name != "sol");
        nodes.push(bad);
        answer_nodes(&mut s, nodes);
        let q = s
            .view()
            .confirm
            .expect("the free machines are still asked about");
        assert_eq!(q.lines[0], "update 2 machines:");
        assert!(
            q.lines.iter().any(|l| l.contains("alfrost, cerberus")),
            "{:?}",
            q.lines
        );
        for m in CLUSTER {
            let line = q
                .lines
                .iter()
                .find(|l| l.starts_with(&format!("skipped {m}:")))
                .unwrap_or_else(|| panic!("{m} is listed as skipped: {:?}", q.lines));
            assert!(
                line.contains("not rolled with taghmata") && line.contains(expect),
                "{line}"
            );
        }
        s.send(Event::ConfirmAnswer(true));
        // None of the cluster is ever touched.
        assert_eq!(
            preflights(&s),
            ["alfrost".to_owned(), "cerberus".to_owned()].into()
        );
    }
}

#[test]
fn a_cluster_that_cannot_be_read_or_has_no_such_node_is_not_rolled() {
    // kubectl failed.
    let mut s = settled(config_with(k8s(), 2));
    s.send(Event::UpdateAll);
    let mut k = take_kube(&mut s);
    s.resolve(&mut k, Err("Unable to connect to the server".to_owned()));
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.iter().any(|l| l.starts_with("skipped luna:")
            && l.contains("cannot read the cluster: Unable to connect")),
        "{lines:?}"
    );

    // A machine that is no node of the cluster: waiting for it could never end.
    let mut s = settled(config_with(k8s(), 2));
    s.send(Event::UpdateAll);
    answer_nodes(
        &mut s,
        vec![node("luna", true, false), node("mars", true, false)],
    );
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.iter().any(
            |l| l.starts_with("skipped sol:") && l.contains("sol is not a node of the cluster")
        ),
        "{lines:?}"
    );
}

/// No kubeconfig could be chosen: the Kubernetes group is refused without asking anything.
#[test]
fn no_usable_kubeconfig_refuses_the_kubernetes_group_and_asks_nothing() {
    let mut config = config_with(k8s(), 2);
    config.rolling.kubernetes_unavailable = Some("KUBECONFIG names two files".to_owned());
    let mut s = settled(config);
    s.send(Event::UpdateAll);
    assert!(s.kubes.is_empty(), "the cluster is not asked");
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.iter().any(|l| l.starts_with("skipped luna:")
            && l.contains("kubernetes is not usable here: KUBECONFIG names two files")),
        "{lines:?}"
    );
    assert_eq!(lines[0], "update 2 machines:");
}

/// A rolling tag without `kubernetes` never reads the cluster.
#[test]
fn a_rolling_group_without_kubernetes_never_asks_the_cluster_and_waits_for_no_node() {
    let mut s = settled(config_with(RollRule::default(), 2));
    s.send(Event::UpdateAll);
    assert!(s.kubes.is_empty());
    s.send(Event::ConfirmAnswer(true));
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    assert_eq!(take_await(&mut s, "luna").operation.node, None);
}

/// Drain is opt-in: with `drain = false` no cordon, drain or uncordon is ever asked for.
#[test]
fn without_drain_the_node_is_never_cordoned_or_drained() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    for m in CLUSTER {
        finish_machine(&mut s, m);
        assert!(s.kubes.is_empty(), "{m}: nothing was asked of the cluster");
    }
}

/// With `drain = true`: the checks, then the drain, then the update, then the wait, then the
/// uncordon, and the next machine only after the uncordon.
#[test]
fn with_drain_a_machine_is_drained_before_and_uncordoned_after_and_the_next_waits_for_both() {
    let mut s = settled(config_with(draining(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    assert!(
        s.actions.iter().all(|a| a.operation.machine != "luna"),
        "drain first"
    );
    let mut drain = take_kube(&mut s);
    assert_eq!(
        drain.operation.op,
        KubeOp::Drain {
            node: "luna".to_owned(),
            timeout_seconds: 600
        }
    );
    assert_eq!(state(&s, "luna"), RollState::Draining);
    s.resolve(&mut drain, Ok(KubeReply::Done));
    let mut a = take_action(&mut s, "luna");
    assert_eq!(state(&s, "luna"), RollState::Updating);
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "luna");
    assert!(s.kubes.is_empty(), "not uncordoned before it is healthy");
    s.resolve(&mut w, Ok(()));
    let mut un = take_kube(&mut s);
    assert_eq!(
        un.operation.op,
        KubeOp::Uncordon {
            node: "luna".to_owned()
        }
    );
    assert_eq!(state(&s, "luna"), RollState::Uncordoning);
    assert!(
        !preflights(&s).contains("mars"),
        "mars waits for the uncordon"
    );
    s.resolve(&mut un, Ok(KubeReply::Done));
    assert_eq!(state(&s, "luna"), RollState::Done);
    assert!(preflights(&s).contains("mars"));
}

/// A failed or timed-out drain stops the roll of the group and leaves the node uncordoned again;
/// the machine is never updated, and the other machines carry on.
#[test]
fn a_failed_drain_stops_the_run_uncordons_and_never_updates_the_machine() {
    let mut s = settled(config_with(draining(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    s.resolve(
        &mut drain,
        Err("kubectl drain did not finish within 600s and was stopped".to_owned()),
    );
    // The node is given back before the machine ends.
    let mut un = take_kube(&mut s);
    assert_eq!(
        un.operation.op,
        KubeOp::Uncordon {
            node: "luna".to_owned()
        }
    );
    assert_eq!(state(&s, "luna"), RollState::Uncordoning);
    s.resolve(&mut un, Ok(KubeReply::Done));
    match state(&s, "luna") {
        RollState::Failed(why) => assert!(
            why.starts_with("drain failed: kubectl drain did not finish"),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
    for m in ["mars", "sol", "terra"] {
        assert!(matches!(state(&s, m), RollState::Skipped(_)), "{m}");
    }
    assert!(
        s.actions.iter().all(|a| a.operation.machine != "luna"),
        "never updated"
    );
    assert!(
        !preflights(&s).contains("mars"),
        "the rest of the group never starts"
    );
    // The free machine still in its checks is not updated either.
    assert!(matches!(state(&s, "alfrost"), RollState::Skipped(_)));
    assert!(matches!(state(&s, "cerberus"), RollState::Skipped(_)));
    assert_eq!(s.view().roll.unwrap().status, RollStatus::Ended);
}

#[test]
fn an_uncordon_that_fails_is_a_failure_that_says_to_do_it_by_hand() {
    let mut s = settled(config_with(draining(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    s.resolve(&mut drain, Err("evicting pod web-1 failed".to_owned()));
    let mut un = take_kube(&mut s);
    s.resolve(&mut un, Err("connection refused".to_owned()));
    match state(&s, "luna") {
        RollState::Failed(why) => {
            assert!(
                why.contains("drain failed: evicting pod web-1 failed"),
                "{why}"
            );
            assert!(
                why.contains("uncordon it by hand (kubectl --kubeconfig /k/config --context rke2 uncordon luna)"),
                "{why}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// After a failed update or a machine that never became healthy the node **stays cordoned**: the
/// machine may be broken, and workloads must not return to it unasked. It is said everywhere an
/// operator looks, with the command that gives it back.
#[test]
fn a_drained_node_stays_cordoned_after_a_failed_update_and_after_a_failed_wait_and_says_so() {
    for failing in ["update", "wait"] {
        let mut s = settled(config_with(draining(), 2));
        start(&mut s, healthy_cluster());
        pass_checks(&mut s, "luna");
        let mut drain = take_kube(&mut s);
        s.resolve(&mut drain, Ok(KubeReply::Done));
        let mut a = take_action(&mut s, "luna");
        if failing == "update" {
            s.resolve(&mut a, ended(ActionResult::Failed));
        } else {
            s.resolve(&mut a, ended(ActionResult::Succeeded));
            let mut w = take_await(&mut s, "luna");
            s.resolve(&mut w, Err("systemd is degraded".to_owned()));
        }
        assert!(s.kubes.is_empty(), "{failing}: no uncordon is asked for");
        let by_hand = "kubectl --kubeconfig /k/config --context rke2 uncordon luna";
        match state(&s, "luna") {
            RollState::Failed(why) => assert!(
                why.contains("node luna is left cordoned") && why.contains(by_hand),
                "{failing}: {why}"
            ),
            other => panic!("{failing}: {other:?}"),
        }
        assert!(
            matches!(state(&s, "mars"), RollState::Skipped(_)),
            "{failing}"
        );
        assert_eq!(s.view().roll.unwrap().left_cordoned, ["luna"], "{failing}");
        assert!(
            log_lines(&s)
                .iter()
                .any(|l| l.starts_with("luna: failed:") && l.contains(by_hand)),
            "{failing}: the roll's own run says it"
        );
        // The row of the action log is closed with the same words (the shell writes it from this).
        let end = s.logs.iter().find_map(|l| match &l.op {
            LogOp::End { text, result } if text.starts_with("failed:") => Some((text, *result)),
            _ => None,
        });
        let (text, result) = end.expect("luna's run is closed");
        assert!(
            text.contains(by_hand) && text.ends_with("[node drained first]"),
            "{text}"
        );
        assert_eq!(result, EndResult::Failed);
        // Everything else of the roll ends, and the notice at the end names the node.
        assert!(
            matches!(state(&s, "alfrost"), RollState::Skipped(_)),
            "{failing}"
        );
        assert!(notice(&s).contains("LEFT CORDONED: luna"), "{}", notice(&s));
    }
}

// ---------------------------------------------------------------------------------------
// Failures and refusals
// ---------------------------------------------------------------------------------------

/// A failed update stops the whole run: the machine already in its turn finishes it, nothing else
/// starts, and each one not started says who failed.
#[test]
fn a_failure_stops_the_whole_run_and_those_in_their_turn_finish() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "alfrost");
    let mut other = take_action(&mut s, "alfrost");
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Failed));
    match state(&s, "luna") {
        RollState::Failed(why) => {
            assert!(why.starts_with("failed, exit 1: the last line"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    for m in ["mars", "sol", "terra", "cerberus"] {
        match state(&s, m) {
            RollState::Skipped(why) => {
                assert!(
                    why.starts_with("not started: luna failed (failed, exit 1"),
                    "{why}"
                );
            }
            other => panic!("{m}: {other:?}"),
        }
    }
    assert!(s.preflights.is_empty());
    assert!(s.awaits.is_empty());
    // The failed machine is refreshed, as for `u`.
    assert!(s.probes.iter().any(|p| p.operation.machine == "luna"));
    // The one whose update had begun finishes.
    s.resolve(&mut other, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "alfrost");
    s.resolve(&mut w, Ok(()));
    assert!(s.preflights.is_empty() && s.actions.is_empty());
    assert_eq!(s.view().roll.unwrap().status, RollStatus::Ended);
    assert_eq!(
        notice(&s),
        "update all over: 1 done, 0 refused, 1 failed, 4 skipped, 0 cancelled; stopped by the \
         failure of luna"
    );
}

/// A machine that does not become healthy stops the run, with the reason.
#[test]
fn a_machine_that_never_becomes_healthy_stops_the_run() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "luna");
    s.resolve(&mut w, Err("node luna is NotReady".to_owned()));
    match state(&s, "luna") {
        RollState::Failed(why) => {
            assert_eq!(why, "not healthy after the update: node luna is NotReady");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(state(&s, "mars"), RollState::Skipped(_)));
}

/// The checks refuse one machine: it is skipped and the roll goes on with the next of its group.
#[test]
fn a_refusal_by_the_checks_skips_that_machine_and_the_roll_goes_on() {
    // mars has 100 KB free on /nix/store, and the closure is 2 GiB.
    let mut s = settled_with(config_with(k8s(), 2), |m| {
        if m == "mars" {
            "store_disk_kb=1000 900 100\n".to_owned()
        } else {
            String::new()
        }
    });
    start(&mut s, healthy_cluster());
    finish_machine(&mut s, "luna");
    let mut p = take_preflight(&mut s, "mars");
    s.resolve(&mut p, clean_preflight());
    match state(&s, "mars") {
        RollState::Refused(why) => assert!(why.contains("/nix/store has"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(
        s.actions.iter().all(|a| a.operation.machine != "mars"),
        "never touched"
    );
    // sol is next, not skipped.
    assert!(preflights(&s).contains("sol"));
    assert_eq!(state(&s, "sol"), RollState::Checking);
    assert!(
        log_lines(&s)
            .iter()
            .any(|l| l.starts_with("mars: refused: ")),
        "{:?}",
        log_lines(&s)
    );
    finish_machine(&mut s, "sol");
    finish_machine(&mut s, "terra");
    assert_eq!(state(&s, "terra"), RollState::Done);
}

/// A warning about the size of a closure or a disk that is not known belongs to one machine and
/// cannot be in the plan: it is written into the machine's part of the log and does not stop it.
#[test]
fn a_warning_of_the_checks_about_the_machine_is_logged_and_does_not_stop_it() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    let mut p = take_preflight(&mut s, "luna");
    let mut answer = clean_preflight();
    answer.closure = Err("nix could not size it".to_owned());
    s.resolve(&mut p, answer);
    s.probe("luna", observed(&old("luna"), ""));
    let a = {
        let mut k = s.kubes.remove(0);
        s.resolve(&mut k, Ok(KubeReply::Nodes(healthy_cluster())));
        take_action(&mut s, "luna")
    };
    assert!(
        log_lines(&s)
            .iter()
            .any(|l| l.starts_with("warning: the size of the pending closure")),
        "{:?}",
        log_lines(&s)
    );
    assert!(
        a.operation.log.is_some(),
        "the update writes into luna's run"
    );
}

/// The fleet repository's warnings are run once, before the question, and shown in the plan; the
/// machines are then held to them: a warning that was not in the plan refuses the machine.
#[test]
fn the_plans_warnings_about_the_fleet_repository_are_shown_and_a_new_one_refuses_the_machine() {
    let mut s = settled(config_with(k8s(), 2));
    s.tree_answer = Err("not a git repository".to_owned());
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("warning: could not check the fleet repository")),
        "{lines:?}"
    );
    s.send(Event::ConfirmAnswer(true));
    // The same warning at luna's turn is the one that was confirmed: it goes on.
    let mut p = take_preflight(&mut s, "luna");
    let mut same = clean_preflight();
    same.tree = Err("not a git repository".to_owned());
    s.resolve(&mut p, same);
    assert_eq!(state(&s, "luna"), RollState::Checking);
    assert!(
        s.probes.iter().any(|p| p.operation.machine == "luna"),
        "its baseline is next"
    );
    // A different one at alfrost's turn (the tree is dirty now) is news.
    let mut p = take_preflight(&mut s, "alfrost");
    let mut dirty = clean_preflight();
    dirty.tree = Err("a different failure".to_owned());
    s.resolve(&mut p, dirty);
    match state(&s, "alfrost") {
        RollState::Refused(why) => {
            assert!(why.contains("not as the confirmed plan found it"), "{why}");
        }
        other => panic!("{other:?}"),
    }
}

/// A tree that was clean when the plan was confirmed and is dirty at a machine's turn: that machine
/// is refused, and the roll goes on.
#[test]
fn a_tree_edited_after_the_y_refuses_the_machine_it_reaches() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    let mut p = take_preflight(&mut s, "luna");
    let mut dirty = clean_preflight();
    dirty.tree = Ok(auspex_domain::preflight::TreeState {
        changed_files: 3,
        upstream: auspex_domain::preflight::Upstream::None,
        head: Some(support::HEAD_A.to_owned()),
        edits: auspex_domain::preflight::Edits::Digest(support::DIGEST_A.to_owned()),
    });
    s.resolve(&mut p, dirty);
    match state(&s, "luna") {
        RollState::Refused(why) => assert!(
            why.contains("uncommitted changes to 3 tracked files"),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
    assert!(
        s.actions.iter().all(|a| a.operation.machine != "luna"),
        "never updated"
    );
    assert!(preflights(&s).contains("mars"), "the group goes on");
}

// ---------------------------------------------------------------------------------------
// The fleet repository's commit and changes (AUS-42)
// ---------------------------------------------------------------------------------------

/// The fleet repository on `head` with `changed` tracked files changed, fingerprinted as
/// `edits`, and an upstream it is level with: so the warnings say the same whatever `head` and
/// the digest are.
fn tree_at(head: &str, changed: usize, edits: Edits) -> TreeState {
    TreeState {
        changed_files: changed,
        upstream: auspex_domain::preflight::Upstream::Tracking {
            name: "origin/main".to_owned(),
            ahead: 0,
            behind: 0,
        },
        head: Some(head.to_owned()),
        edits,
    }
}

fn digest(d: &str) -> Edits {
    Edits::Digest(d.to_owned())
}

/// The answer of a machine's checks when the repository is `tree`.
fn checks_of(tree: TreeState) -> PreflightAnswer {
    let mut answer = clean_preflight();
    answer.tree = Ok(tree);
    answer
}

#[test]
fn the_plan_names_the_commit_the_tree_stands_on_and_whether_it_is_dirty() {
    let mut s = settled(config_with(k8s(), 2));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.contains(&"fleet repository: HEAD 1a2b3c4d5e6f".to_owned()),
        "{lines:?}"
    );

    let mut s = settled(config_with(k8s(), 2));
    s.tree_answer = Ok(tree_at(support::HEAD_A, 2, digest(support::DIGEST_A)));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.contains(&"fleet repository: HEAD 1a2b3c4d5e6f, dirty (9f8e7d6c)".to_owned()),
        "{lines:?}"
    );
}

/// A pull, or a commit then pushed, after the `y`: the tree is as clean and as pushed as it was,
/// so no warning changed, and only the commit tells.
#[test]
fn a_head_that_moved_after_the_y_refuses_the_machines_it_reaches() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    let moved = checks_of(tree_at(support::HEAD_B, 0, Edits::None));
    let mut p = take_preflight(&mut s, "luna");
    s.resolve(&mut p, moved.clone());
    match state(&s, "luna") {
        RollState::Refused(why) => {
            assert!(why.contains("1a2b3c4d5e6f"), "the commit it was: {why}");
            assert!(why.contains("ffeeddccbbaa"), "the commit it is: {why}");
        }
        other => panic!("{other:?}"),
    }
    assert!(actions(&s).is_empty(), "nothing was updated");
    // The next machine of the group is held to the same plan, and refused the same way: the tree
    // is still not the one that was confirmed, so no machine of the roll is updated.
    let mut p = take_preflight(&mut s, "mars");
    s.resolve(&mut p, moved);
    assert!(matches!(state(&s, "mars"), RollState::Refused(_)));
    assert!(actions(&s).is_empty(), "nothing was updated");
}

/// The same files saved again: the same count, the same warning text; only the digest differs.
#[test]
fn a_dirty_file_edited_again_after_the_y_refuses_the_machine() {
    let mut s = settled(config_with(k8s(), 2));
    s.tree_answer = Ok(tree_at(support::HEAD_A, 2, digest(support::DIGEST_A)));
    start(&mut s, healthy_cluster());
    let mut p = take_preflight(&mut s, "luna");
    s.resolve(
        &mut p,
        checks_of(tree_at(support::HEAD_A, 2, digest(support::DIGEST_B))),
    );
    match state(&s, "luna") {
        RollState::Refused(why) => {
            assert!(why.contains("uncommitted changes changed"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert!(actions(&s).is_empty(), "nothing was updated");
}

/// The control of the two above: the same commit and the same digest go on.
#[test]
fn the_same_commit_and_the_same_changes_at_a_machines_turn_go_on() {
    let mut s = settled(config_with(k8s(), 2));
    s.tree_answer = Ok(tree_at(support::HEAD_A, 2, digest(support::DIGEST_A)));
    start(&mut s, healthy_cluster());
    let mut p = take_preflight(&mut s, "luna");
    s.resolve(
        &mut p,
        checks_of(tree_at(support::HEAD_A, 2, digest(support::DIGEST_A))),
    );
    assert_eq!(state(&s, "luna"), RollState::Checking);
    assert!(
        s.probes.iter().any(|p| p.operation.machine == "luna"),
        "its baseline is next"
    );
}

#[test]
fn changes_that_could_not_be_fingerprinted_are_said_in_the_plan_and_compared_by_commit_only() {
    let mut s = settled(config_with(k8s(), 2));
    let unknown = |why: &str| tree_at(support::HEAD_A, 1, Edits::Unavailable(why.to_owned()));
    s.tree_answer = Ok(unknown("git timed out after 2s"));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.iter().any(|l| l.starts_with("warning: ")
            && l.contains("could not be fingerprinted")
            && l.contains("compares the commit only")),
        "{lines:?}"
    );
    assert!(
        lines.contains(
            &"fleet repository: HEAD 1a2b3c4d5e6f, dirty (changes not fingerprinted)".to_owned()
        ),
        "{lines:?}"
    );
    s.send(Event::ConfirmAnswer(true));
    // At the turn the reason differs (it is a timing), which is not news: the commit is the same,
    // so the machine goes on, and its log says that only the commit was compared.
    let mut p = take_preflight(&mut s, "luna");
    s.resolve(&mut p, checks_of(unknown("git timed out after 3s")));
    assert_eq!(state(&s, "luna"), RollState::Checking);
    assert!(
        log_lines(&s)
            .iter()
            .any(|l| l.starts_with("warning: ") && l.contains("only the commit was compared")),
        "{:?}",
        log_lines(&s)
    );
    // A moved commit is still refused.
    let mut p = take_preflight(&mut s, "alfrost");
    s.resolve(
        &mut p,
        checks_of(tree_at(
            support::HEAD_B,
            1,
            Edits::Unavailable("x".to_owned()),
        )),
    );
    assert!(matches!(state(&s, "alfrost"), RollState::Refused(_)));
}

/// The shell's own last look at the freeze file refuses: a refusal, not a failure.
#[test]
fn a_refusal_by_the_shell_is_a_skip_not_a_failure() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    let mut refused = ended(ActionResult::Refused);
    refused.summary = vec!["luna is frozen; not updating it".to_owned()];
    s.resolve(&mut a, refused);
    assert_eq!(
        state(&s, "luna"),
        RollState::Refused("luna is frozen; not updating it".to_owned())
    );
    assert!(preflights(&s).contains("mars"), "the group goes on");
}

// ---------------------------------------------------------------------------------------
// Freezes
// ---------------------------------------------------------------------------------------

#[test]
fn frozen_machines_are_skipped_whichever_way_they_are_frozen() {
    let mut s = settled(Config {
        freeze: FreezeConfig {
            declared: ["sol".to_owned()].into(),
            saved: SavedFreezes::Known(["mars".to_owned()].into()),
        },
        ..config_with(k8s(), 2)
    });
    // A third way: frozen with f in this run.
    s.send(Event::Search("alfrost".to_owned()));
    s.send(Event::ToggleFreeze);
    s.freezes.clear();
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    for m in ["alfrost", "mars", "sol"] {
        assert!(
            lines.contains(&format!("skipped {m}: frozen")),
            "{m}: {lines:?}"
        );
    }
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(
        preflights(&s),
        ["cerberus".to_owned(), "luna".to_owned()].into()
    );
    finish_machine(&mut s, "luna");
    // mars and sol are not in the roll at all: terra is next.
    assert_eq!(
        preflights(&s),
        ["cerberus".to_owned(), "terra".to_owned()].into()
    );
}

/// While it is unknown which machines are frozen, `U` updates nothing: "the rest" would include
/// the one the operator froze.
#[test]
fn unknown_freezes_refuse_the_whole_u() {
    let mut s = settled(Config {
        freeze: FreezeConfig {
            declared: BTreeSet::new(),
            saved: SavedFreezes::Unknown("corrupt state file".to_owned()),
        },
        ..config_with(k8s(), 2)
    });
    s.send(Event::UpdateAll);
    assert_eq!(
        notice(&s),
        "which machines are frozen is unknown (corrupt state file); not updating anything"
    );
    assert!(s.view().confirm.is_none());
    assert!(s.kubes.is_empty() && s.preflights.is_empty() && s.actions.is_empty());
}

/// A freeze made while the roll runs holds at the machine's turn.
#[test]
fn a_freeze_made_during_the_roll_holds_at_that_machines_turn() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    s.send(Event::Search("terra".to_owned()));
    s.send(Event::ToggleFreeze);
    s.freezes.clear();
    for m in ["luna", "mars", "sol"] {
        finish_machine(&mut s, m);
    }
    match state(&s, "terra") {
        RollState::Refused(why) => assert!(why.contains("terra is frozen"), "{why}"),
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------------------
// Guards
// ---------------------------------------------------------------------------------------

#[test]
fn u_needs_act_mode_and_a_loaded_fleet() {
    let mut s = Shell::new();
    s.start_with(config_with(k8s(), 2), FLEET);
    s.send(Event::UpdateAll);
    // Not scanned yet: nothing is known to be pending, and a scan is running.
    assert!(s.view().confirm.is_none());
    let mut s = settled(config_with(k8s(), 2));
    s.send(Event::ToggleAct);
    assert_eq!(s.view().mode, Mode::Observe);
    s.send(Event::UpdateAll);
    assert_eq!(notice(&s), "act mode is off (A)");
    assert!(s.view().confirm.is_none() && s.kubes.is_empty());
}

#[test]
fn u_with_nothing_pending_says_so() {
    let mut s = Shell::new();
    s.start_with(config_with(k8s(), 2), FLEET);
    let mut eval = s.take_eval();
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &old(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ALL {
        s.probe(m, observed(&old(m), ""));
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::UpdateAll);
    assert_eq!(notice(&s), "no machine has an update that U can start");
    assert!(s.view().confirm.is_none());
}

/// While a roll runs, nothing else changes the world under it.
#[test]
fn while_a_roll_runs_u_b_r_and_a_say_so_and_do_nothing() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    let before = (s.inventory.len(), s.preflights.len());
    s.send(Event::UpdateAll);
    assert_eq!(notice(&s), "an update of all machines is already running");
    s.send(Event::UpdateSelected);
    assert_eq!(notice(&s), "an update of all machines is running");
    s.send(Event::BuildSelected);
    assert_eq!(notice(&s), "an update of all machines is running");
    s.send(Event::Refresh);
    assert!(notice(&s).starts_with("an update of all machines is running: refresh"));
    assert_eq!(s.inventory.len(), before.0, "no refresh began");
    s.send(Event::ToggleAct);
    assert!(notice(&s).contains("act mode stays on"));
    assert_eq!(s.view().mode, Mode::Act);
    assert!(s.view().confirm.is_none());
}

// ---------------------------------------------------------------------------------------
// The log
// ---------------------------------------------------------------------------------------

#[test]
fn the_log_has_the_plan_first_a_line_per_machine_and_a_run_for_each_machine() {
    let mut s = settled(config_with(RollRule::default(), 1));
    start(&mut s, Vec::new());
    // The roll's own run opens a new group of runs, and the plan is its first lines.
    let first = &s.logs[0];
    assert!(
        matches!(&first.op, LogOp::Begin { title, group: true } if title == "update all"),
        "{first:?}"
    );
    let plan: Vec<&str> = s
        .logs
        .iter()
        .take(4)
        .filter_map(|l| match &l.op {
            LogOp::Line { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(plan[0], "update 6 machines:");
    // Each machine's run is begun at its turn, as part of the group, and the update writes
    // into it.
    pass_checks(&mut s, "luna");
    let run = s
        .logs
        .iter()
        .find_map(|l| match &l.op {
            LogOp::Begin {
                title,
                group: false,
            } if title == "update luna" => Some(l.run),
            _ => None,
        })
        .expect("luna has a run");
    assert_eq!(take_action(&mut s, "luna").operation.log, Some(run));
    for m in ALL {
        if m != "luna" {
            // The others are driven in whatever order they come.
            while !s.preflights.is_empty() || !s.actions.is_empty() || !s.awaits.is_empty() {
                if let Some(p) = s.preflights.first().map(|r| r.operation.machine.clone()) {
                    pass_checks(&mut s, &p);
                } else if let Some(a) = s.actions.first().map(|r| r.operation.machine.clone()) {
                    let mut a = take_action(&mut s, &a);
                    s.resolve(&mut a, ended(ActionResult::Succeeded));
                } else if let Some(w) = s.awaits.first().map(|r| r.operation.machine.clone()) {
                    let mut w = take_await(&mut s, &w);
                    s.resolve(&mut w, Ok(()));
                }
            }
            break;
        }
    }
    assert_eq!(
        s.view().roll.unwrap().status,
        RollStatus::Running,
        "luna's update is still out"
    );
}

// ---------------------------------------------------------------------------------------
// Quitting
// ---------------------------------------------------------------------------------------

/// `q` asks; on `y` nothing new starts, the running updates are cancelled, and quit comes only when
/// every machine has ended. A node whose update was under way stays cordoned (it is named); one
/// drained and not yet updated is given back (the next test).
#[test]
fn quitting_asks_cancels_the_updates_never_starts_the_next_and_names_the_cordon() {
    let mut s = settled(config_with(draining(), 2));
    start(&mut s, healthy_cluster());
    // luna: drained and updating. alfrost: updating. cerberus: queued behind alfrost.
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    s.resolve(&mut drain, Ok(KubeReply::Done));
    pass_checks(&mut s, "alfrost");
    let luna_id = s
        .actions
        .iter()
        .find(|a| a.operation.machine == "luna")
        .unwrap()
        .operation
        .id;
    let alfrost_id = s
        .actions
        .iter()
        .find(|a| a.operation.machine == "alfrost")
        .unwrap()
        .operation
        .id;

    s.send(Event::Quit);
    let q = s.view().confirm.expect("quit asks");
    assert_eq!(q.kind, ConfirmKind::Quit);
    assert!(
        q.question
            .starts_with("an update of all machines is running (0 of 6 over; now: alfrost, luna)"),
        "{}",
        q.question
    );
    assert!(q.question.ends_with("y/N"));
    assert!(!s.view().quit);
    assert!(
        s.cancels.is_empty(),
        "nothing is cancelled before the answer"
    );

    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.view().roll.as_ref().unwrap().status, RollStatus::Stopping);
    assert!(s.cancels.contains(&luna_id) && s.cancels.contains(&alfrost_id));
    assert!(!s.view().quit, "quit waits for the processes");
    assert!(
        matches!(state(&s, "cerberus"), RollState::Skipped(_)),
        "never starts"
    );
    assert!(matches!(state(&s, "mars"), RollState::Skipped(_)));

    // The shell answers a cancelled action once its process group is gone.
    let mut a = take_action(&mut s, "alfrost");
    s.resolve(&mut a, ended(ActionResult::Cancelled));
    assert_eq!(state(&s, "alfrost"), RollState::Cancelled);
    assert!(!s.view().quit, "luna is still stopping");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Cancelled));
    // luna's update was under way when it was stopped: it may be half done, so its node stays
    // cordoned, and the operator is told with the command.
    assert!(s.kubes.is_empty(), "no uncordon is asked for");
    match state(&s, "luna") {
        RollState::Failed(why) => assert!(
            why.starts_with("cancelled; node luna is left cordoned")
                && why.contains("kubectl --kubeconfig /k/config --context rke2 uncordon luna"),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(s.view().roll.as_ref().unwrap().left_cordoned, ["luna"]);
    assert!(s.view().quit, "now every machine has ended");
    assert_eq!(s.view().roll.unwrap().status, RollStatus::Ended);
    // Nothing was started on the way out.
    assert!(s.preflights.is_empty() && s.actions.is_empty() && s.awaits.is_empty());
}

/// A quit in the middle of a drain: kubectl is cancelled, and only when its answer says it is
/// gone is the node uncordoned (the drain cordoned it).
#[test]
fn quitting_during_a_drain_uncordons_after_the_drain_is_gone() {
    let mut s = settled(config_with(draining(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    let drain_id = drain.operation.id;
    pass_checks(&mut s, "alfrost");
    let mut a = take_action(&mut s, "alfrost");
    s.send(Event::Quit);
    s.send(Event::ConfirmAnswer(true));
    assert!(s.cancels.contains(&drain_id));
    assert!(
        s.kubes.is_empty(),
        "no uncordon while the drain may still be running"
    );
    s.resolve(&mut a, ended(ActionResult::Cancelled));
    assert!(!s.view().quit);
    s.resolve(&mut drain, Ok(KubeReply::Cancelled));
    let mut un = take_kube(&mut s);
    assert_eq!(
        un.operation.op,
        KubeOp::Uncordon {
            node: "luna".to_owned()
        }
    );
    assert!(s.actions.is_empty(), "luna is never updated");
    s.resolve(&mut un, Ok(KubeReply::Done));
    assert!(s.view().quit);
}

/// A quit while a machine is being checked or waited for ends it at once (those requests are
/// dropped by the shell, so nothing is left to wait for). A machine that was updated and is being
/// waited for keeps its cordon: nobody knows it is well.
#[test]
fn quitting_while_waiting_for_health_keeps_the_cordon_and_quits() {
    let mut s = settled(config_with(draining(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    s.resolve(&mut drain, Ok(KubeReply::Done));
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let wait_id = s.awaits[0].operation.id;
    // alfrost is only being checked.
    let check_id = s
        .preflights
        .iter()
        .find(|p| p.operation.machine == "alfrost")
        .unwrap()
        .operation
        .id;
    s.send(Event::Quit);
    s.send(Event::ConfirmAnswer(true));
    assert!(s.cancels.contains(&wait_id) && s.cancels.contains(&check_id));
    assert!(s.kubes.is_empty(), "no uncordon is asked for");
    assert_eq!(s.view().roll.as_ref().unwrap().left_cordoned, ["luna"]);
    assert!(s.view().quit);
}

/// A second quit while it is stopping forces.
#[test]
fn a_second_quit_forces() {
    let mut s = settled(config_with(k8s(), 1));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    s.send(Event::Quit);
    s.send(Event::ConfirmAnswer(true));
    assert!(!s.view().quit, "luna's update has not been answered");
    s.send(Event::Quit);
    assert!(s.view().quit);
}

/// A termination signal stops without asking.
#[test]
fn a_termination_signal_stops_the_roll_without_a_question() {
    let mut s = settled(config_with(k8s(), 1));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let luna = s.actions[0].operation.id;
    s.send(Event::Terminate);
    assert!(s.cancels.contains(&luna));
    assert!(s.view().confirm.is_none());
    assert!(!s.view().quit, "luna's update has not been answered");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Cancelled));
    assert!(s.view().quit, "the last machine has ended");
}

/// Answering no to the quit question changes nothing.
#[test]
fn saying_no_to_quit_leaves_the_roll_running() {
    let mut s = settled(config_with(k8s(), 1));
    start(&mut s, healthy_cluster());
    s.send(Event::Quit);
    s.send(Event::ConfirmAnswer(false));
    assert!(s.cancels.is_empty() && !s.view().quit);
    assert_eq!(s.view().roll.unwrap().status, RollStatus::Running);
}

/// A quit while the plan is still being asked about cancels the cluster look.
#[test]
fn quitting_while_the_cluster_is_being_read_cancels_that() {
    let mut s = settled(config_with(k8s(), 1));
    s.send(Event::UpdateAll);
    let id = s.kubes[0].operation.id;
    s.send(Event::Quit);
    assert!(s.cancels.contains(&id));
    assert!(s.view().quit);
}

// ---------------------------------------------------------------------------------------
// Review round 1
// ---------------------------------------------------------------------------------------

/// A whole machine of a draining group: checks, baseline, the read of the cluster, the drain, the
/// update, the wait, the uncordon.
fn finish_drained(s: &mut Shell, machine: &str) {
    pass_checks(s, machine);
    let mut drain = take_kube(s);
    s.resolve(&mut drain, Ok(KubeReply::Done));
    let mut a = take_action(s, machine);
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(s, machine);
    s.resolve(&mut w, Ok(()));
    let mut un = take_kube(s);
    s.resolve(&mut un, Ok(KubeReply::Done));
}

/// F3. The cluster is read again before every machine that uses it, not only for the plan: mars
/// has gone `NotReady` (it was not in the roll, it had nothing pending) and someone cordoned sol.
/// The next machine is not drained, the group stops, and a node auspex did not cordon is never
/// uncordoned by it.
#[test]
fn a_cluster_that_got_sick_during_the_roll_stops_the_run_before_the_next_drain() {
    let mut s = settled(config_with(draining(), 2));
    start(&mut s, healthy_cluster());
    finish_drained(&mut s, "luna");
    // mars's turn: checks, baseline, and then the read, which now says the cluster is short.
    let mut p = take_preflight(&mut s, "mars");
    s.resolve(&mut p, clean_preflight());
    s.probe("mars", observed(&old("mars"), ""));
    let mut read = take_kube(&mut s);
    assert_eq!(read.operation.op, KubeOp::Nodes);
    assert_eq!(read.operation.context.as_deref(), Some("rke2"));
    let sick = vec![
        node("luna", true, false),
        node("mars", true, false),
        node("sol", true, true),
        node("terra", false, false),
    ];
    s.resolve(&mut read, Ok(KubeReply::Nodes(sick)));
    match state(&s, "mars") {
        RollState::Failed(why) => assert_eq!(
            why,
            "the cluster is not healthy: node sol is cordoned; node terra is NotReady"
        ),
        other => panic!("{other:?}"),
    }
    assert!(matches!(state(&s, "sol"), RollState::Skipped(_)));
    assert!(matches!(state(&s, "terra"), RollState::Skipped(_)));
    assert!(
        s.kubes.is_empty(),
        "nothing is drained, and sol's cordon is not auspex's to lift"
    );
    assert!(s.actions.iter().all(|a| a.operation.machine != "mars"));
    assert_eq!(s.view().roll.unwrap().left_cordoned.len(), 0);
}

/// F3. A cluster that cannot be read before a machine stops the group too: not knowing is not
/// permission.
#[test]
fn a_cluster_that_cannot_be_read_before_a_machine_stops_the_run() {
    let mut s = settled(config_with(draining(), 2));
    start(&mut s, healthy_cluster());
    pass_checks_without_read(&mut s, "luna");
    let mut read = take_kube(&mut s);
    s.resolve(&mut read, Err("Unable to connect to the server".to_owned()));
    match state(&s, "luna") {
        RollState::Failed(why) => assert!(
            why.starts_with("the cluster could not be read before it: Unable to connect"),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
    assert!(matches!(state(&s, "mars"), RollState::Skipped(_)));
    assert!(s.kubes.is_empty());
}

/// Checks and baseline, leaving the read of the cluster outstanding.
fn pass_checks_without_read(s: &mut Shell, machine: &str) {
    let mut p = take_preflight(s, machine);
    s.resolve(&mut p, clean_preflight());
    s.probe(machine, observed(&old(machine), ""));
}

/// F8. Every call after the plan names the context the plan showed: the reads, the drain, the
/// uncordon and the wait.
#[test]
fn every_call_after_the_plan_is_pinned_to_the_context_the_plan_showed() {
    let mut s = settled(config_with(draining(), 2));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines[1].starts_with("cluster: context rke2 (https://10.0.0.1:6443)"),
        "{lines:?}"
    );
    s.send(Event::ConfirmAnswer(true));
    pass_checks_without_read(&mut s, "luna");
    let mut contexts = Vec::new();
    let mut read = take_kube(&mut s);
    contexts.push(read.operation.context.clone());
    s.resolve(&mut read, Ok(KubeReply::Nodes(healthy_cluster())));
    let mut drain = take_kube(&mut s);
    contexts.push(drain.operation.context.clone());
    s.resolve(&mut drain, Ok(KubeReply::Done));
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "luna");
    contexts.push(w.operation.context.clone());
    s.resolve(&mut w, Ok(()));
    let un = take_kube(&mut s);
    contexts.push(un.operation.context);
    assert!(
        contexts.iter().all(|c| c.as_deref() == Some("rke2")),
        "{contexts:?}"
    );
}

/// F6. The units that were failed when the machine's turn began are its baseline, handed to the
/// wait: a unit that was already failed is not the update's failure. A machine that does not
/// answer a probe at its turn is refused: its health afterwards could not be told from before.
#[test]
fn the_failed_units_at_the_turn_are_the_baseline_and_a_silent_machine_is_refused() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    let mut checks = take_preflight(&mut s, "luna");
    s.resolve(&mut checks, clean_preflight());
    s.probe(
        "luna",
        support::observed_failed_unit(&old("luna"), "old.service"),
    );
    let mut read = take_kube(&mut s);
    s.resolve(&mut read, Ok(KubeReply::Nodes(healthy_cluster())));
    let mut update = take_action(&mut s, "luna");
    s.resolve(&mut update, ended(ActionResult::Succeeded));
    let wait = take_await(&mut s, "luna");
    assert_eq!(wait.operation.baseline, ["old.service"]);
    assert!(
        log_lines(&s)
            .iter()
            .any(|l| l.contains("already failed before the update: old.service")),
        "{:?}",
        log_lines(&s)
    );
    // mars: the probe at its turn gets no answer.
    drop(wait);
    let mut checks = take_preflight(&mut s, "alfrost");
    s.resolve(&mut checks, clean_preflight());
    s.probe("alfrost", support::unreachable("no route to host"));
    match state(&s, "alfrost") {
        RollState::Refused(why) => assert_eq!(
            why,
            "it does not answer a probe at its turn: no route to host"
        ),
        other => panic!("{other:?}"),
    }
}

/// F4. The `y` takes the fleet's lock before anything starts, and a refusal (another auspex holds
/// it) starts nothing and says so.
#[test]
fn the_y_takes_the_fleets_lock_and_a_refusal_starts_nothing() {
    let mut s = settled(config_with(k8s(), 2));
    s.lock_answer =
        Err("another auspex is updating this fleet (/fleet): pid 9: update all".to_owned());
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.lock_requests.len(), 1);
    assert_eq!(s.lock_requests[0].what, "update all");
    assert_eq!(
        notice(&s),
        "not updating: another auspex is updating this fleet (/fleet): pid 9: update all"
    );
    assert!(s.view().roll.is_none());
    assert!(s.preflights.is_empty() && s.kubes.is_empty() && s.actions.is_empty());
    // Nothing is held by this one, so nothing is let go either.
    assert_eq!(s.unlocks.len(), 0);
    // And the keys work again: it can be asked again.
    s.lock_answer = Ok(());
    s.send(Event::UpdateAll);
    assert!(s.view().confirm.is_some());
}

/// F4. The lock is held for the whole roll and let go when it is over.
#[test]
fn the_lock_is_held_for_the_whole_roll_and_let_go_when_it_ends() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    let lock = s.lock_requests[0].id;
    for m in CLUSTER {
        finish_machine(&mut s, m);
        assert!(s.unlocks.is_empty(), "{m}: still held");
    }
    finish_machine(&mut s, "alfrost");
    finish_machine(&mut s, "cerberus");
    assert_eq!(s.view().roll.unwrap().status, RollStatus::Ended);
    assert_eq!(s.unlocks, [lock]);
}

/// F4. A quit while the lock is being taken starts nothing and lets it go.
#[test]
fn a_roll_stopped_before_it_started_lets_the_lock_go() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    let lock = s.lock_requests[0].id;
    s.send(Event::Quit);
    s.send(Event::ConfirmAnswer(true));
    // luna's checks and alfrost's are dropped, the rest skipped: all over at once.
    assert!(s.view().quit);
    assert_eq!(s.unlocks, [lock]);
}

/// F5. The repository is looked at before the question, and the question waits for it; any key
/// cancels the look.
#[test]
fn the_plan_waits_for_the_look_at_the_repository_and_a_key_cancels_it() {
    let mut s = settled(config_with(RollRule::default(), 2));
    s.hold_tree = true;
    s.send(Event::UpdateAll);
    assert_eq!(s.view().confirm.unwrap().kind, ConfirmKind::CheckingCluster);
    assert_eq!(s.trees.len(), 1);
    let id = s.trees[0].operation.id;
    s.send(Event::ConfirmAnswer(true));
    assert!(
        s.view().confirm.is_none(),
        "a y is not a yes to a question nobody has seen"
    );
    assert!(s.cancels.contains(&id));
    // The late answer is nobody\'s.
    let mut late = s.trees.remove(0);
    s.resolve(&mut late, clean_preflight().tree);
    assert!(s.view().confirm.is_none());
}

/// F11. Two groups that both use the cluster share it: never a machine of each at once. The plan
/// says what runs at once.
#[test]
fn groups_that_use_the_cluster_share_it_and_the_plan_says_what_runs_at_once() {
    let fleet = r#"{
      "alfrost": {"deploy": {"targetHost": "root@192.168.1.1"}},
      "luna":    {"tags": ["a"], "deploy": {"targetHost": "root@192.168.1.11"}},
      "mars":    {"tags": ["a"], "deploy": {"targetHost": "root@192.168.1.12"}},
      "sol":     {"tags": ["b"], "deploy": {"targetHost": "root@192.168.1.13"}},
      "terra":   {"tags": ["b"], "deploy": {"targetHost": "root@192.168.1.14"}}
    }"#;
    let mut config = config_with(k8s(), 3);
    config.rolling.rules = [("a".to_owned(), k8s()), ("b".to_owned(), k8s())].into();
    let mut s = Shell::new();
    s.start_with(config, fleet);
    let mut eval = s.take_eval();
    let names = ["alfrost", "luna", "mars", "sol", "terra"];
    for m in names {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in names {
        s.probe(m, observed(&old(m), ""));
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.contains(
            &"at most 2 machines updating at once over the whole run (parallel = 3), never two of \
              one rolling group or of the cluster's groups"
                .to_owned()
        ),
        "{lines:?}"
    );
    s.send(Event::ConfirmAnswer(true));
    let busy = |s: &Shell| {
        ["luna", "mars", "sol", "terra"]
            .iter()
            .filter(|m| {
                !matches!(
                    state(s, m),
                    RollState::Queued
                        | RollState::Done
                        | RollState::Refused(_)
                        | RollState::Failed(_)
                        | RollState::Skipped(_)
                        | RollState::Cancelled
                )
            })
            .count()
    };
    let mut turns = 0;
    while s
        .view()
        .roll
        .as_ref()
        .is_some_and(|r| r.status == RollStatus::Running)
    {
        assert!(
            busy(&s) <= 1,
            "two machines of the cluster at once: {:?}",
            s.view().roll
        );
        if let Some(m) = s.awaits.first().map(|r| r.operation.machine.clone()) {
            let mut w = take_await(&mut s, &m);
            s.resolve(&mut w, Ok(()));
        } else if let Some(m) = s.actions.first().map(|r| r.operation.machine.clone()) {
            let mut a = take_action(&mut s, &m);
            s.resolve(&mut a, ended(ActionResult::Succeeded));
        } else if let Some(m) = s.preflights.first().map(|r| r.operation.machine.clone()) {
            pass_checks(&mut s, &m);
        } else {
            panic!("stuck: {:?}", s.view().roll);
        }
        turns += 1;
        assert!(turns < 100);
    }
    let roll = s.view().roll.unwrap();
    assert!(
        roll.machines.iter().all(|m| m.state == RollState::Done),
        "{roll:?}"
    );
}

/// M06. `U` is refused while a refresh is running (the list may be about to change).
#[test]
fn u_is_refused_while_a_refresh_is_running() {
    let mut s = settled(config_with(k8s(), 2));
    s.send(Event::Refresh);
    s.send(Event::UpdateAll);
    assert_eq!(
        notice(&s),
        "a refresh is running; ask again when it has finished"
    );
    assert!(s.view().confirm.is_none() && s.kubes.is_empty());
}

/// M19. An uncordon that was cancelled did not uncordon: the machine is failed and says the node
/// may still be cordoned, with the command.
#[test]
fn a_cancelled_uncordon_is_not_an_uncordon() {
    let mut s = settled(config_with(draining(), 1));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    s.send(Event::Quit);
    s.send(Event::ConfirmAnswer(true));
    s.resolve(&mut drain, Ok(KubeReply::Cancelled));
    let mut un = take_kube(&mut s);
    s.resolve(&mut un, Ok(KubeReply::Cancelled));
    match state(&s, "luna") {
        RollState::Failed(why) => assert!(
            why.contains(
                "may still be cordoned: could not uncordon it (the request was cancelled)"
            ) && why.contains("kubectl --kubeconfig /k/config --context rke2 uncordon luna"),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(s.view().roll.unwrap().left_cordoned, ["luna"]);
}

/// M06 (the other half). The list is in but the evaluation is still running: what is pending is
/// not settled, so `U` waits too.
#[test]
fn u_is_refused_while_the_evaluation_is_still_running() {
    let mut s = Shell::new();
    s.start_with(config_with(k8s(), 2), FLEET);
    // The list has loaded (the evaluator is out), and nothing has answered yet.
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::UpdateAll);
    assert_eq!(
        notice(&s),
        "a refresh is running; ask again when it has finished"
    );
    assert!(s.view().confirm.is_none() && s.kubes.is_empty());
}

/// Round 2. A refresh between the `y` and the lock's answer would clear every row, and the roll
/// would then begin to find every machine "not evaluated" and refuse them all: `r` is refused from
/// the `y`, not only from the moment the roll exists.
#[test]
fn a_refresh_between_the_y_and_the_lock_is_refused() {
    let mut s = settled(config_with(k8s(), 2));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    s.hold_lock = true;
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.held_locks.len(), 1, "the lock is being taken");
    assert!(s.view().roll.is_none());
    s.send(Event::Refresh);
    assert!(
        notice(&s).starts_with("an update of all machines is running: refresh"),
        "{}",
        notice(&s)
    );
    assert_eq!(s.inventory.len(), 0, "no refresh began");
    // The lock arrives and the roll starts on the rows it was planned on.
    let mut lock = s.held_locks.remove(0);
    s.hold_lock = false;
    s.resolve(&mut lock, Ok(()));
    assert_eq!(state(&s, "luna"), RollState::Checking);
    assert!(preflights(&s).contains("luna"));
}

/// Round 3. From the `y` to the lock's answer nothing else may be asked for: `b` (which `r` was
/// already refused beside) would start a build beside the roll, and a `u` would open a question
/// that can only be refused.
#[test]
fn a_build_or_an_update_between_the_y_and_the_lock_is_refused() {
    let mut s = settled(config_with(k8s(), 2));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    s.hold_lock = true;
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.held_locks.len(), 1, "the lock is being taken");
    for event in [Event::BuildSelected, Event::UpdateSelected] {
        s.send(event);
        assert_eq!(notice(&s), "an update is starting: ask again in a moment");
    }
    assert!(s.actions.is_empty() && s.preflights.is_empty());
    assert!(s.view().confirm.is_none());
    let mut lock = s.held_locks.remove(0);
    s.hold_lock = false;
    s.resolve(&mut lock, Ok(()));
    assert_eq!(state(&s, "luna"), RollState::Checking);
}

/// The by-hand command is meant to be pasted into a shell: a kubeconfig path with a space and a
/// single quote, and a context with a space, are quoted (POSIX single quotes), in the roll's note
/// and so in the Log run line and the action-log row.
#[test]
fn the_by_hand_command_quotes_a_kubeconfig_and_a_context_that_need_it() {
    let mut s = settled(config_with(draining(), 2));
    s.send(Event::UpdateAll);
    let mut k = take_kube(&mut s);
    assert_eq!(k.operation.op, KubeOp::Context);
    s.resolve(
        &mut k,
        Ok(KubeReply::Cluster(ClusterId {
            context: "my ctx".to_owned(),
            server: "https://10.0.0.1:6443".to_owned(),
            kubeconfig: "/my dir/it's/config".to_owned(),
        })),
    );
    let mut k = take_kube(&mut s);
    s.resolve(&mut k, Ok(KubeReply::Nodes(healthy_cluster())));
    s.send(Event::ConfirmAnswer(true));
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    s.resolve(&mut drain, Ok(KubeReply::Done));
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Failed));
    let by_hand = r"kubectl --kubeconfig '/my dir/it'\''s/config' --context 'my ctx' uncordon luna";
    match state(&s, "luna") {
        RollState::Failed(why) => assert!(why.contains(by_hand), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(log_lines(&s).iter().any(|l| l.contains(by_hand)));
    assert!(
        s.logs
            .iter()
            .any(|l| matches!(&l.op, LogOp::End { text, .. } if text.contains(by_hand)))
    );
}

// ---------------------------------------------------------------------------------------
// etcd
// ---------------------------------------------------------------------------------------

fn etcd_rule() -> RollRule {
    RollRule {
        kubernetes: true,
        etcd: true,
        ..RollRule::default()
    }
}

/// The cluster's four nodes, all labelled etcd members, all Ready.
fn etcd_cluster() -> Vec<Node> {
    CLUSTER
        .iter()
        .map(|n| Node {
            etcd: true,
            ..node(n, true, false)
        })
        .collect()
}

fn pods(ready: &[(&str, bool)]) -> Vec<EtcdPod> {
    ready
        .iter()
        .map(|(n, r)| EtcdPod {
            node: (*n).to_owned(),
            ready: *r,
        })
        .collect()
}

fn all_ready() -> Vec<EtcdPod> {
    pods(&[
        ("luna", true),
        ("mars", true),
        ("sol", true),
        ("terra", true),
    ])
}

/// `U` for an etcd group: the context, the nodes, then the etcd pods, answered; returns the dialog.
fn plan_with_etcd(s: &mut Shell, nodes: Vec<Node>, etcd: Result<KubeReply, String>) -> Vec<String> {
    s.send(Event::UpdateAll);
    let mut k = take_kube(s);
    assert_eq!(k.operation.op, KubeOp::Context);
    s.resolve(&mut k, Ok(KubeReply::Cluster(cluster())));
    let mut k = take_kube(s);
    assert_eq!(k.operation.op, KubeOp::Nodes);
    s.resolve(&mut k, Ok(KubeReply::Nodes(nodes)));
    let mut k = take_kube(s);
    assert_eq!(k.operation.op, KubeOp::EtcdPods);
    assert_eq!(k.operation.context.as_deref(), Some("rke2"));
    s.resolve(&mut k, etcd);
    s.view().confirm.expect("the plan is asked about").lines
}

/// A machine's turn up to the point where its etcd is read, which is answered with `etcd`.
fn etcd_turn(s: &mut Shell, machine: &str, nodes: Vec<Node>, etcd: Result<KubeReply, String>) {
    pass_checks_without_read(s, machine);
    let mut read = take_kube(s);
    assert_eq!(read.operation.op, KubeOp::Nodes);
    s.resolve(&mut read, Ok(KubeReply::Nodes(nodes)));
    let mut read = take_kube(s);
    assert_eq!(read.operation.op, KubeOp::EtcdPods);
    assert_eq!(read.operation.context.as_deref(), Some("rke2"));
    s.resolve(&mut read, etcd);
}

#[test]
fn an_etcd_group_with_every_member_ready_is_planned_and_says_what_it_checks() {
    let mut s = settled(config_with(etcd_rule(), 2));
    let lines = plan_with_etcd(&mut s, etcd_cluster(), Ok(KubeReply::EtcdPods(all_ready())));
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("rolling taghmata (") && l.contains("every etcd member")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("skipped luna")),
        "{lines:?}"
    );
}

#[test]
fn an_etcd_that_is_unhealthy_unreadable_or_unlabelled_refuses_the_group_in_the_plan() {
    for (nodes, etcd, expect) in [
        (
            etcd_cluster(),
            Ok(KubeReply::EtcdPods(pods(&[
                ("luna", true),
                ("mars", false),
                ("sol", true),
                ("terra", true),
            ]))),
            "etcd on mars is not ready",
        ),
        (
            etcd_cluster(),
            Err("Unable to connect to the server".to_owned()),
            "cannot read etcd: Unable to connect",
        ),
        (
            healthy_cluster(),
            Ok(KubeReply::EtcdPods(all_ready())),
            "cannot tell which nodes are etcd members",
        ),
    ] {
        let mut s = settled(config_with(etcd_rule(), 2));
        let lines = plan_with_etcd(&mut s, nodes, etcd);
        let line = lines
            .iter()
            .find(|l| l.starts_with("skipped luna:"))
            .unwrap_or_else(|| panic!("luna is skipped: {lines:?}"));
        assert!(line.contains(expect), "{line}");
        s.send(Event::ConfirmAnswer(true));
        assert!(!preflights(&s).contains("luna"));
    }
}

#[test]
fn a_group_without_etcd_never_asks_for_the_pods() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, etcd_cluster());
    pass_checks(&mut s, "luna");
    assert!(s.kubes.is_empty(), "no pod list is asked for");
}

#[test]
fn a_member_whose_etcd_is_not_ready_at_its_turn_stops_the_run_before_it_goes_out() {
    let mut s = settled(config_with(etcd_rule(), 2));
    plan_with_etcd(&mut s, etcd_cluster(), Ok(KubeReply::EtcdPods(all_ready())));
    s.send(Event::ConfirmAnswer(true));
    // luna: all ready, so it is updated.
    etcd_turn(
        &mut s,
        "luna",
        etcd_cluster(),
        Ok(KubeReply::EtcdPods(all_ready())),
    );
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "luna");
    assert!(w.operation.etcd, "the wait asks for the member's etcd too");
    s.resolve(&mut w, Ok(()));
    // mars's turn: sol's etcd is down.
    etcd_turn(
        &mut s,
        "mars",
        etcd_cluster(),
        Ok(KubeReply::EtcdPods(pods(&[
            ("luna", true),
            ("mars", true),
            ("sol", false),
            ("terra", true),
        ]))),
    );
    match state(&s, "mars") {
        RollState::Failed(why) => assert_eq!(why, "etcd is not healthy: etcd on sol is not ready"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(state(&s, "sol"), RollState::Skipped(_)));
    assert!(matches!(state(&s, "terra"), RollState::Skipped(_)));
    assert!(s.actions.iter().all(|a| a.operation.machine != "mars"));
    assert!(s.kubes.is_empty(), "nothing is drained or cordoned");
}

#[test]
fn an_etcd_that_cannot_be_read_at_a_machines_turn_stops_the_run() {
    for etcd in [
        Err("Unable to connect to the server".to_owned()),
        Ok(KubeReply::Done),
        Ok(KubeReply::EtcdPods(Vec::new())),
    ] {
        let mut s = settled(config_with(etcd_rule(), 2));
        plan_with_etcd(&mut s, etcd_cluster(), Ok(KubeReply::EtcdPods(all_ready())));
        s.send(Event::ConfirmAnswer(true));
        etcd_turn(&mut s, "luna", etcd_cluster(), etcd);
        match state(&s, "luna") {
            RollState::Failed(why) => assert!(why.contains("etcd"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(state(&s, "mars"), RollState::Skipped(_)));
        assert!(s.actions.iter().all(|a| a.operation.machine != "luna"));
    }
}

#[test]
fn the_wait_asks_for_etcd_only_when_the_group_does() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    assert!(!take_await(&mut s, "luna").operation.etcd);
}
/// `update.poll_interval` and `update.ready_timeout` reach the wait: the request carries both.
#[test]
fn the_wait_is_asked_to_poll_at_the_configured_interval() {
    let mut config = config_with(k8s(), 2);
    config.rolling.poll_interval_seconds = 7;
    config.rolling.ready_timeout_seconds = 321;
    let mut s = settled(config);
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let w = take_await(&mut s, "luna");
    assert_eq!(w.operation.poll_seconds, 7);
    assert_eq!(w.operation.timeout_seconds, 321);
}

/// A machine that is a node of the cluster but has no rolling group, or only a group whose rule does
/// not use the cluster, updates beside the cluster's group, which is what the group is for: the plan
/// warns, naming it (and the group, when it has one). A free machine that is no node of the cluster
/// (alfrost) is no business of the cluster's and gets no warning.
#[test]
fn a_node_of_the_cluster_that_rolls_with_no_group_is_warned_about_in_the_plan() {
    let fleet = r#"{
      "alfrost": {"deploy": {"targetHost": "root@192.168.1.1"}},
      "luna":    {"tags": ["a"], "deploy": {"targetHost": "root@192.168.1.11"}},
      "mars":    {"tags": ["a"], "deploy": {"targetHost": "root@192.168.1.12"}},
      "sol":     {"tags": ["b"], "deploy": {"targetHost": "root@192.168.1.13"}},
      "terra":   {"deploy": {"targetHost": "root@192.168.1.14"}}
    }"#;
    let mut config = config_with(k8s(), 2);
    // `b` rolls one at a time but does not use the cluster.
    config.rolling.rules = [
        ("a".to_owned(), k8s()),
        ("b".to_owned(), RollRule::default()),
    ]
    .into();
    let mut s = Shell::new();
    s.start_with(config, fleet);
    let mut eval = s.take_eval();
    let names = ["alfrost", "luna", "mars", "sol", "terra"];
    for m in names {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in names {
        s.probe(m, observed(&old(m), ""));
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::UpdateAll);
    answer_nodes(&mut s, healthy_cluster());
    let lines = s.view().confirm.unwrap().lines;
    let warnings: Vec<&String> = lines.iter().filter(|l| l.starts_with("warning:")).collect();
    assert_eq!(warnings.len(), 2, "{lines:?}");
    assert!(
        warnings[0].starts_with("warning: sol is a node of the cluster but rolls in group b")
            && warnings[0].contains("does not use the cluster")
            && warnings[0].contains("in parallel with the cluster's group"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].starts_with("warning: terra is a node of the cluster but rolls with no group")
            && warnings[1].contains("in parallel with the cluster's group"),
        "{warnings:?}"
    );
    // The warning is the plan's alone: it does not stop a machine at its turn, and the
    // roll goes ahead on the `y`.
    s.send(Event::ConfirmAnswer(true));
    assert!(
        s.view().roll.is_some(),
        "the roll started: {:?}",
        s.view().notice
    );
}

/// The plan fingerprinted the changes and a machine's turn cannot: they are not known to be the
/// ones confirmed, so the machine is refused (and the sentence says they could not be checked).
#[test]
fn a_turn_that_cannot_fingerprint_the_changes_the_plan_could_refuses_the_machine() {
    let mut s = settled(config_with(k8s(), 2));
    s.tree_answer = Ok(tree_at(support::HEAD_A, 1, digest(support::DIGEST_A)));
    start(&mut s, healthy_cluster());
    let mut p = take_preflight(&mut s, "luna");
    s.resolve(
        &mut p,
        checks_of(tree_at(
            support::HEAD_A,
            1,
            Edits::Unavailable("timed out".to_owned()),
        )),
    );
    match state(&s, "luna") {
        RollState::Refused(why) => assert!(why.contains("could not be checked"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(actions(&s).is_empty(), "nothing was updated");
}

// ---------------------------------------------------------------------------------------
// The one notification of an update of all
// ---------------------------------------------------------------------------------------

fn told(s: &Shell) -> Vec<Message> {
    s.notifications.iter().map(|n| n.message.clone()).collect()
}

#[test]
fn a_whole_roll_is_told_once_with_its_counts() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "alfrost");
    let mut other = take_action(&mut s, "alfrost");
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::TimedOut));
    assert!(told(&s).is_empty(), "nothing per machine");
    s.resolve(&mut other, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "alfrost");
    s.resolve(&mut w, Ok(()));
    let counts = Counts {
        done: 1,
        failed: 1,
        skipped: 4,
        ..Counts::default()
    };
    assert_eq!(told(&s), [Message::Rollout(counts, Vec::new())]);
    assert!(s.notifications[0].since.is_some(), "timed from its start");
}

#[test]
fn a_roll_the_operator_stopped_is_not_told() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    finish_machine(&mut s, "alfrost");
    s.send(Event::Quit);
    s.send(Event::ConfirmAnswer(true));
    while !s.preflights.is_empty() {
        s.preflights.remove(0);
    }
    assert!(s.view().quit, "the roll is over");
    assert!(told(&s).is_empty(), "{:?}", told(&s));
}

#[test]
fn a_machine_of_a_roll_is_not_reported_lost_by_the_refresh_it_started_in() {
    let mut s = Shell::new();
    let config = Config {
        alertmanager: Some(AlertmanagerConfig::default()),
        ..config_with(k8s(), 2)
    };
    s.start_with(config, FLEET);
    let mut eval = s.take_eval();
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ALL {
        s.probe(m, observed(&old(m), ""));
    }
    let mut alerts = s.take_alerts();
    s.resolve(&mut alerts, Ok(Vec::new()));
    assert!(s.view().refresh.settled, "seen up once");
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));

    // A new refresh, everything answered but the alerts: not settled when `U` is pressed.
    s.send(Event::Refresh);
    s.drop_cancelled();
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(inventory(FLEET)));
    let mut eval = s.take_eval();
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ALL {
        s.probe(m, observed(&old(m), ""));
    }
    assert!(!s.view().refresh.settled);
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Failed));
    s.probe("luna", unreachable("no route to host"));
    // The failed update evaluates the machine again.
    let mut eval = s.take_eval();
    s.eval_item(&mut eval, "luna", evaluated("luna", &new("luna")));
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    let mut alerts = s.take_alerts();
    s.resolve(&mut alerts, Ok(Vec::new()));
    assert!(s.view().refresh.settled);
    let unreachable_message = |m: &Message| matches!(m, Message::Unreachable { .. });
    assert!(!told(&s).iter().any(unreachable_message), "{:?}", told(&s));
}

// ---------------------------------------------------------------------------------------
// What a turn made (`H`)
// ---------------------------------------------------------------------------------------

/// A turn's update is written down like `u`'s: only when the machine then shows the system the
/// turn was to deploy, after a failure too.
#[test]
fn a_turn_records_what_the_machine_runs_next_when_it_is_what_was_to_be_deployed() {
    for (result, runs_new, recorded) in [
        (ActionResult::Succeeded, true, 1),
        (ActionResult::Succeeded, false, 0),
        (ActionResult::Failed, true, 1),
        (ActionResult::Cancelled, true, 0),
    ] {
        let mut s = settled(config_with(k8s(), 2));
        start(&mut s, healthy_cluster());
        pass_checks(&mut s, "alfrost");
        let mut a = take_action(&mut s, "alfrost");
        s.resolve(&mut a, ended(result));
        let runs = if runs_new {
            new("alfrost")
        } else {
            old("alfrost")
        };
        s.probe("alfrost", observed(&runs, ""));
        assert_eq!(s.made.len(), recorded, "{result:?} {runs_new}");
    }
}

/// The vars tab runs `clan`, and so does a roll: one gives way to the other.
#[test]
fn a_roll_takes_clan_from_the_vars_tab() {
    let mut s = settled(config_with(k8s(), 1));
    s.send(Event::Vars);
    let id = s.vars.pop().expect("asked").operation.id;
    start(&mut s, healthy_cluster());
    assert!(s.cancels.contains(&id));
    let state = s.view().vars.map(|v| v.state);
    assert_eq!(state, Some(auspex_core::VarsState::Busy));
    s.send(Event::Vars);
    assert!(s.vars.is_empty());
}

/// A machine the roll skipped goes down while the roll runs: nothing sees it then (a refresh is
/// refused, and it gets no turn), and the next refresh tells it.
#[test]
fn a_skipped_machine_that_goes_down_during_a_roll_is_reported_lost_at_the_next_refresh() {
    let mut s = settled(config_with(k8s(), 2));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Failed));
    assert!(matches!(state(&s, "mars"), RollState::Skipped(_)));
    assert_eq!(s.view().roll.expect("a roll").status, RollStatus::Ended);
    s.notifications.clear();

    s.send(Event::Refresh);
    s.drop_cancelled();
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(inventory(FLEET)));
    let mut eval = s.take_eval();
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ALL {
        let outcome = if m == "mars" {
            unreachable("no route to host")
        } else {
            observed(&old(m), "")
        };
        s.probe(m, outcome);
    }
    assert!(s.view().refresh.settled);
    assert_eq!(
        told(&s),
        [Message::Unreachable {
            machines: vec!["mars".to_owned()]
        }]
    );
}

/// The watch of a turn that failed its wait starts after the probe that followed the update has
/// landed: with no connection to look over, that probe is what is known.
#[test]
fn a_machine_dead_after_its_turn_is_said_to_be_dead() {
    let mut s = settled(Config {
        watch_seconds: 120,
        ..config_with(k8s(), 2)
    });
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    s.probe("luna", unreachable("no route"));
    let mut w = take_await(&mut s, "luna");
    s.resolve(&mut w, Err("it does not answer".to_owned()));
    let mut watch = s.watches.remove(0);
    s.resolve(&mut watch, WatchAnswer::NotLooked);
    assert_eq!(s.view().offers[0].trouble, OfferTrouble::Unreachable);
}

// ---------------------------------------------------------------------------------------
// One at a time over the run, the first failure stops it, `k8s-master`, `:update` (AUS-59)
// ---------------------------------------------------------------------------------------

/// Two rolling groups (`a`: luna, mars; `b`: sol, terra), two free machines; `web` is on one of
/// each group.
const TWO: &str = r#"{
  "alfrost":  {"deploy": {"targetHost": "root@192.168.1.1"}},
  "cerberus": {"deploy": {"targetHost": "root@192.168.1.2"}},
  "luna":     {"tags": ["a", "web"], "deploy": {"targetHost": "root@192.168.1.11"}},
  "mars":     {"tags": ["a"],        "deploy": {"targetHost": "root@192.168.1.12"}},
  "sol":      {"tags": ["b", "web"], "deploy": {"targetHost": "root@192.168.1.13"}},
  "terra":    {"tags": ["b"],        "deploy": {"targetHost": "root@192.168.1.14"}}
}"#;

fn scanned(config: Config, fleet: &str, names: &[&str]) -> Shell {
    let mut s = Shell::new();
    s.start_with(config, fleet);
    let mut eval = s.take_eval();
    for m in names {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in names {
        s.probe(m, observed(&old(m), ""));
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.view().mode, Mode::Act);
    s
}

/// [`TWO`], group `a` under `rule`, group `b` under the default one.
fn two_config(rule: RollRule, parallel: usize) -> Config {
    let mut config = config_with(rule, parallel);
    config.rolling.rules = [
        ("a".to_owned(), rule),
        ("b".to_owned(), RollRule::default()),
    ]
    .into();
    config
}

fn two(rule: RollRule, parallel: usize) -> Shell {
    scanned(two_config(rule, parallel), TWO, &ALL)
}

/// The machines whose turn it is.
fn in_turn(s: &Shell) -> Vec<String> {
    s.view()
        .roll
        .expect("a roll")
        .machines
        .into_iter()
        .filter(|m| !m.state.ended() && m.state != RollState::Queued)
        .map(|m| m.name)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Moves every outstanding request on, successfully, until the run ends; returns the order in
/// which turns began and the most machines that were ever in their turn.
fn drive(s: &mut Shell) -> (Vec<String>, usize) {
    let mut began: Vec<String> = Vec::new();
    let mut most = 0;
    for _ in 0..500 {
        if s.view().roll.is_some_and(|r| r.status == RollStatus::Ended) {
            return (began, most);
        }
        for m in in_turn(s) {
            if !began.contains(&m) {
                began.push(m);
            }
        }
        most = most.max(in_turn(s).len());
        if let Some(m) = s.awaits.first().map(|r| r.operation.machine.clone()) {
            let mut w = take_await(s, &m);
            s.resolve(&mut w, Ok(()));
        } else if let Some(m) = s.actions.first().map(|r| r.operation.machine.clone()) {
            let mut a = take_action(s, &m);
            s.resolve(&mut a, ended(ActionResult::Succeeded));
        } else if let Some(m) = s.preflights.first().map(|r| r.operation.machine.clone()) {
            let mut p = take_preflight(s, &m);
            s.resolve(&mut p, clean_preflight());
            s.probe(&m, observed(&old(&m), ""));
        } else if !s.kubes.is_empty() {
            let mut k = s.kubes.remove(0);
            let answer = match k.operation.op {
                KubeOp::Nodes => KubeReply::Nodes(healthy_cluster()),
                _ => KubeReply::Done,
            };
            s.resolve(&mut k, Ok(answer));
        } else {
            panic!("stuck: {:?}", s.view().roll);
        }
    }
    panic!("never ends");
}

/// With nothing configured for it the number is one, over groups and free machines alike, and a
/// turn lasts until the machine is healthy.
#[test]
fn the_default_is_one_machine_at_a_time_over_the_whole_run() {
    let mut config = two_config(RollRule::default(), 1);
    config.rolling.parallel = RollingConfig::default().parallel;
    let mut s = scanned(config, TWO, &ALL);
    start(&mut s, Vec::new());
    assert_eq!(preflights(&s), ["luna".to_owned()].into());
    pass_checks(&mut s, "luna");
    assert!(s.preflights.is_empty());
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    assert!(s.preflights.is_empty(), "not before luna is healthy");
    let mut w = take_await(&mut s, "luna");
    s.resolve(&mut w, Ok(()));
    assert_eq!(preflights(&s), ["mars".to_owned()].into());
    let (began, most) = drive(&mut s);
    assert_eq!(most, 1);
    assert_eq!(began, ["mars", "sol", "terra", "alfrost", "cerberus"]);
}

#[test]
fn a_turn_ends_only_when_the_node_is_uncordoned() {
    let mut s = settled(config_with(draining(), 1));
    start(&mut s, healthy_cluster());
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    s.resolve(&mut drain, Ok(KubeReply::Done));
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "luna");
    s.resolve(&mut w, Ok(()));
    let mut uncordon = take_kube(&mut s);
    assert_eq!(
        uncordon.operation.op,
        KubeOp::Uncordon {
            node: "luna".to_owned()
        }
    );
    assert!(s.preflights.is_empty(), "nobody starts before the uncordon");
    s.resolve(&mut uncordon, Ok(KubeReply::Done));
    assert_eq!(preflights(&s), ["mars".to_owned()].into());
}

#[test]
fn two_at_once_is_two_over_groups_and_free_machines_together() {
    let mut s = two(RollRule::default(), 2);
    start(&mut s, Vec::new());
    assert_eq!(
        in_turn(&s),
        ["luna", "sol"],
        "one of each group; the free ones wait"
    );
    finish_machine(&mut s, "sol");
    assert_eq!(in_turn(&s), ["luna", "terra"]);
    finish_machine(&mut s, "terra");
    assert_eq!(in_turn(&s), ["alfrost", "luna"], "b is done: a free one");
    finish_machine(&mut s, "luna");
    assert_eq!(in_turn(&s), ["alfrost", "mars"]);
    let (_, most) = drive(&mut s);
    assert_eq!(most, 2);
}

#[test]
fn sixteen_at_once_still_keeps_one_machine_per_group() {
    let mut s = two(RollRule::default(), 16);
    start(&mut s, Vec::new());
    assert_eq!(in_turn(&s), ["alfrost", "cerberus", "luna", "sol"]);
    let (_, most) = drive(&mut s);
    assert_eq!(most, 4);
}

#[test]
fn sixteen_is_sixteen_and_not_one_more() {
    let names: Vec<String> = (0..18).map(|i| format!("m{i:02}")).collect();
    let fleet = format!(
        "{{{}}}",
        names
            .iter()
            .enumerate()
            .map(|(i, n)| format!(r#""{n}": {{"deploy": {{"targetHost": "root@10.0.0.{i}"}}}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut s = scanned(config_with(k8s(), 16), &fleet, &names);
    start(&mut s, Vec::new());
    assert_eq!(s.preflights.len(), 16);
    finish_machine(&mut s, "m00");
    assert_eq!(s.preflights.len(), 16, "one ended, one began");
    assert_eq!(in_turn(&s).len(), 16);
}

/// A machine with no rolling tag is waited for too: nothing starts before it is healthy, and one
/// that does not come back stops the run.
#[test]
fn a_machine_with_no_rolling_tag_is_healthy_before_the_next_starts() {
    let mut config = config_with(RollRule::default(), 1);
    config.rolling.rules.clear();
    let mut s = scanned(config, TWO, &ALL);
    start(&mut s, Vec::new());
    assert_eq!(preflights(&s), ["alfrost".to_owned()].into());
    pass_checks(&mut s, "alfrost");
    let mut a = take_action(&mut s, "alfrost");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    assert!(s.preflights.is_empty(), "clan ending is not health");
    let mut w = take_await(&mut s, "alfrost");
    assert_eq!(w.operation.expect.as_str(), new("alfrost"));
    s.resolve(&mut w, Err("it does not answer".to_owned()));
    assert!(s.preflights.is_empty());
    assert!(matches!(state(&s, "cerberus"), RollState::Skipped(_)));
    assert_eq!(s.view().roll.unwrap().status, RollStatus::Ended);
}

#[derive(Debug, Clone, Copy)]
enum Break {
    ClusterUnreadable,
    ClusterSick,
    Etcd,
    Drain,
    Update,
    TimedOut,
    Cancelled,
    Wait,
    Uncordon,
}

/// luna, sol and alfrost in their turn (sol and alfrost updating), then luna fails at `step`.
fn fail_luna(step: Break) -> Shell {
    let rule = match step {
        Break::Etcd => etcd_rule(),
        Break::Drain | Break::Uncordon => draining(),
        _ => k8s(),
    };
    let mut s = two(rule, 3);
    if matches!(step, Break::Etcd) {
        plan_with_etcd(&mut s, etcd_cluster(), Ok(KubeReply::EtcdPods(all_ready())));
        s.send(Event::ConfirmAnswer(true));
    } else {
        start(&mut s, healthy_cluster());
    }
    assert_eq!(in_turn(&s), ["alfrost", "luna", "sol"]);
    for m in ["sol", "alfrost"] {
        let mut p = take_preflight(&mut s, m);
        s.resolve(&mut p, clean_preflight());
        s.probe(m, observed(&old(m), ""));
    }
    let mut p = take_preflight(&mut s, "luna");
    s.resolve(&mut p, clean_preflight());
    s.probe("luna", observed(&old("luna"), ""));
    let mut read = take_kube(&mut s);
    match step {
        Break::ClusterUnreadable => s.resolve(&mut read, Err("no answer".to_owned())),
        Break::ClusterSick => {
            let mut nodes = healthy_cluster();
            nodes[1].ready = false;
            s.resolve(&mut read, Ok(KubeReply::Nodes(nodes)));
        }
        Break::Etcd => {
            s.resolve(&mut read, Ok(KubeReply::Nodes(etcd_cluster())));
            let mut pods = take_kube(&mut s);
            s.resolve(&mut pods, Err("no pods".to_owned()));
        }
        Break::Drain => {
            s.resolve(&mut read, Ok(KubeReply::Nodes(healthy_cluster())));
            let mut drain = take_kube(&mut s);
            s.resolve(&mut drain, Err("a pod would not go".to_owned()));
        }
        Break::Update | Break::TimedOut | Break::Cancelled => {
            s.resolve(&mut read, Ok(KubeReply::Nodes(healthy_cluster())));
            let mut a = take_action(&mut s, "luna");
            s.resolve(
                &mut a,
                ended(match step {
                    Break::TimedOut => ActionResult::TimedOut,
                    Break::Cancelled => ActionResult::Cancelled,
                    _ => ActionResult::Failed,
                }),
            );
        }
        Break::Wait | Break::Uncordon => {
            s.resolve(&mut read, Ok(KubeReply::Nodes(healthy_cluster())));
            if matches!(step, Break::Uncordon) {
                let mut drain = take_kube(&mut s);
                s.resolve(&mut drain, Ok(KubeReply::Done));
            }
            let mut a = take_action(&mut s, "luna");
            s.resolve(&mut a, ended(ActionResult::Succeeded));
            let mut w = take_await(&mut s, "luna");
            if matches!(step, Break::Wait) {
                s.resolve(&mut w, Err("not Ready".to_owned()));
            } else {
                s.resolve(&mut w, Ok(()));
                let mut uncordon = take_kube(&mut s);
                s.resolve(&mut uncordon, Err("no".to_owned()));
            }
        }
    }
    s
}

#[test]
fn whatever_step_fails_the_run_stops_and_the_others_in_their_turn_finish() {
    for step in [
        Break::ClusterUnreadable,
        Break::ClusterSick,
        Break::Etcd,
        Break::Drain,
        Break::Update,
        Break::TimedOut,
        Break::Cancelled,
        Break::Wait,
        Break::Uncordon,
    ] {
        let mut s = fail_luna(step);
        // A drained node is being given back: nothing starts meanwhile either.
        if matches!(step, Break::Drain) {
            for m in ["mars", "terra", "cerberus"] {
                assert!(
                    matches!(state(&s, m), RollState::Skipped(_)),
                    "{step:?} {m}"
                );
            }
            let mut uncordon = take_kube(&mut s);
            s.resolve(&mut uncordon, Ok(KubeReply::Done));
        }
        assert_eq!(in_turn(&s), ["alfrost", "sol"], "{step:?}");
        for m in ["sol", "alfrost"] {
            let mut a = take_action(&mut s, m);
            s.resolve(&mut a, ended(ActionResult::Succeeded));
            let mut w = take_await(&mut s, m);
            s.resolve(&mut w, Ok(()));
            assert_eq!(state(&s, m), RollState::Done, "{step:?}");
        }
        assert!(s.preflights.is_empty(), "{step:?}");
        for m in ["mars", "terra", "cerberus"] {
            match state(&s, m) {
                RollState::Skipped(why) => assert!(
                    why.starts_with("not started: luna failed (")
                        || (matches!(step, Break::Cancelled)
                            && why == "not started: the update of luna was cancelled"),
                    "{step:?}: {why}"
                ),
                other => panic!("{step:?} {m}: {other:?}"),
            }
        }
        assert_eq!(s.view().roll.unwrap().status, RollStatus::Ended, "{step:?}");
    }
}

/// A second failure, among those finishing, does not rename the reason or start anything.
#[test]
fn the_first_failure_is_the_one_named() {
    let mut s = fail_luna(Break::Update);
    let mut a = take_action(&mut s, "sol");
    s.resolve(&mut a, ended(ActionResult::Failed));
    match state(&s, "terra") {
        RollState::Skipped(why) => assert!(why.starts_with("not started: luna failed"), "{why}"),
        other => panic!("{other:?}"),
    }
    let mut a = take_action(&mut s, "alfrost");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "alfrost");
    s.resolve(&mut w, Ok(()));
    assert!(
        notice(&s).ends_with("stopped by the failure of luna"),
        "{}",
        notice(&s)
    );
}

#[test]
fn a_refusal_skips_only_that_machine() {
    let mut s = two(RollRule::default(), 1);
    start(&mut s, Vec::new());
    let mut p = take_preflight(&mut s, "luna");
    s.resolve(&mut p, clean_preflight());
    s.probe("luna", unreachable("ssh: no route"));
    assert!(matches!(state(&s, "luna"), RollState::Refused(_)));
    assert_eq!(preflights(&s), ["mars".to_owned()].into());
}

#[test]
fn a_quit_or_a_signal_in_between_keeps_its_own_reason_and_starts_nothing() {
    for signal in [false, true] {
        let mut s = two(RollRule::default(), 2);
        start(&mut s, Vec::new());
        pass_checks(&mut s, "luna");
        if signal {
            s.send(Event::Terminate);
        } else {
            s.send(Event::Quit);
            s.send(Event::ConfirmAnswer(true));
        }
        for m in ["mars", "terra", "alfrost", "cerberus"] {
            assert_eq!(
                state(&s, m),
                RollState::Skipped("the operator quit before its turn".to_owned()),
                "{signal} {m}"
            );
        }
        // A second one forces.
        s.send(Event::Terminate);
        assert!(s.view().quit);
    }
}

/// A failure first, then the operator quits: those not started keep the failure's reason.
#[test]
fn a_quit_after_a_failure_starts_nothing() {
    let mut s = fail_luna(Break::Update);
    s.send(Event::Quit);
    s.send(Event::ConfirmAnswer(true));
    assert!(s.preflights.is_empty() && s.awaits.is_empty());
    match state(&s, "mars") {
        RollState::Skipped(why) => assert!(why.starts_with("not started: luna failed"), "{why}"),
        other => panic!("{other:?}"),
    }
}

/// Three control-plane machines and a free one: `cerberus`, `luna`, `mars` are `k8s-master`.
const MASTERS: &str = r#"{
  "alfrost":  {"deploy": {"targetHost": "root@192.168.1.1"}},
  "cerberus": {"tags": ["k8s-master", "x"], "deploy": {"targetHost": "root@192.168.1.2"}},
  "luna":     {"tags": ["k8s-master"],      "deploy": {"targetHost": "root@192.168.1.11"}},
  "mars":     {"tags": ["k8s-master"],      "deploy": {"targetHost": "root@192.168.1.12"}}
}"#;

#[test]
fn two_k8s_masters_never_update_together_with_or_without_rolling_config() {
    for rules in [
        Vec::new(),
        vec![("x".to_owned(), RollRule::default())],
        vec![("k8s-master".to_owned(), RollRule::default())],
    ] {
        let mut config = config_with(RollRule::default(), 16);
        config.rolling.rules = rules.clone().into_iter().collect();
        let mut s = scanned(config, MASTERS, &["alfrost", "cerberus", "luna", "mars"]);
        start(&mut s, Vec::new());
        assert_eq!(in_turn(&s), ["alfrost", "cerberus"], "{rules:?}");
        finish_machine(&mut s, "cerberus");
        assert_eq!(in_turn(&s), ["alfrost", "luna"], "{rules:?}");
        finish_machine(&mut s, "luna");
        assert_eq!(in_turn(&s), ["alfrost", "mars"], "{rules:?}");
    }
}

/// `[rolling.k8s-master]` gives the rule other settings.
#[test]
fn the_rolling_entry_of_k8s_master_replaces_its_settings() {
    let mut config = config_with(k8s(), 1);
    config.rolling.rules = [("k8s-master".to_owned(), k8s())].into();
    let mut s = scanned(config, MASTERS, &["alfrost", "cerberus", "luna", "mars"]);
    s.send(Event::UpdateAll);
    assert_eq!(take_kube(&mut s).operation.op, KubeOp::Context);
}

fn command(s: &mut Shell, words: &str) {
    s.send(Event::UpdateCommand(
        words.split_whitespace().map(str::to_owned).collect(),
    ));
}

fn asked_nothing(s: &Shell) {
    assert!(s.view().confirm.is_none());
    assert!(s.view().roll.is_none());
    assert!(s.preflights.is_empty() && s.actions.is_empty() && s.kubes.is_empty());
    assert!(s.trees.is_empty() && s.lock_requests.is_empty());
}

#[test]
fn update_refuses_what_it_does_not_understand() {
    let mut s = two(RollRule::default(), 1);
    for (words, why) in [
        ("", "usage: :update tag=<tag>"),
        ("web", "not a word of :update: web."),
        ("tag=web all", "not a word of :update: all."),
        ("tag=", "not a filter: tag="),
        ("tag=web tag=web", "tag=web is given twice"),
        ("parallel=2 parallel=2", "parallel= is given twice"),
        ("parallel=0", "not a number of machines: parallel=0 (1..16)"),
        ("parallel=17", "not a number of machines: parallel=17"),
        ("parallel=+2", "not a number of machines: parallel=+2"),
        ("parallel=", "not a number of machines: parallel="),
        ("parallel=two", "not a number of machines: parallel=two"),
        ("tag=nope", "no tag nope; tags: a, b, web"),
        ("tag=web tag=nope", "no tag nope; tags: a, b, web"),
    ] {
        command(&mut s, words);
        assert!(notice(&s).starts_with(why), "{words}: {}", notice(&s));
        asked_nothing(&s);
    }
    s.send(Event::ToggleAct);
    command(&mut s, "tag=web");
    assert_eq!(notice(&s), "act mode is off (A)");
    asked_nothing(&s);
}

#[test]
fn update_of_one_tag_asks_about_its_machines_and_says_what_is_left_out() {
    let mut config = two_config(RollRule::default(), 1);
    config.access_check = false;
    config.freeze = FreezeConfig {
        declared: ["sol".to_owned(), "mars".to_owned()].into(),
        saved: SavedFreezes::default(),
    };
    let mut s = scanned(config, TWO, &ALL);
    // A filter on the list does not change what is updated.
    s.send(Event::Filter(vec!["tag=b".to_owned()]));
    command(&mut s, "tag=web parallel=3");
    let q = s.view().confirm.expect("the plan");
    assert_eq!(
        q.question,
        "update 1 machine tagged web, at most 1 at a time, as listed above? y/N"
    );
    assert_eq!(
        q.lines,
        [
            "filter on: 1 hidden machine is in this plan",
            "update 1 machine tagged web:",
            "fleet repository: HEAD 1a2b3c4d5e6f",
            "rolling a (one at a time): luna",
            "at most 1 machine updating at once over the whole run (parallel = 3)",
            "skipped sol: frozen",
            "not in this run: 4 machines with an update pending, not tagged web",
            "each machine is checked at its turn: a refusal skips it, the first failure stops \
             the whole run (only an update already begun finishes), and a fleet repository that is not as it was at the y (a new warning, \
             another commit, other uncommitted changes) refuses it",
        ]
    );
    assert!(
        s.preflights.is_empty() && s.lock_requests.is_empty(),
        "nothing before the y"
    );
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.lock_requests.len(), 1);
    assert_eq!(s.lock_requests[0].what, "update tag=web");
    assert_eq!(preflights(&s), ["luna".to_owned()].into());
    assert_eq!(s.view().roll.as_ref().unwrap().what, "update tag=web");
    s.send(Event::Quit);
    assert!(
        s.view()
            .confirm
            .unwrap()
            .question
            .starts_with("update tag=web is running (0 of 1 over; now: luna)")
    );
}

/// Several tags: every one of them, as `:filter` reads them.
#[test]
fn several_tags_take_the_machines_that_have_all_of_them() {
    let mut s = two(RollRule::default(), 1);
    command(&mut s, "tag=web tag=b");
    s.send(Event::ConfirmAnswer(true));
    let (began, _) = drive(&mut s);
    assert_eq!(began, ["sol"]);
}

/// The number is the run's only; with no tag it is `U` with that number.
#[test]
fn the_number_holds_for_that_run_only() {
    let mut s = two(RollRule::default(), 1);
    command(&mut s, "parallel=16");
    assert_eq!(
        s.view().confirm.unwrap().question,
        "update 6 machines as listed above? y/N"
    );
    s.send(Event::ConfirmAnswer(false));
    s.send(Event::UpdateAll);
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(in_turn(&s), ["luna"]);
}

/// The cluster check reads every node, so a machine outside the run that is out of service is
/// still seen: in the plan, and again at a machine's turn.
#[test]
fn a_node_outside_the_run_that_is_out_of_service_is_still_seen() {
    let mut s = two(k8s(), 1);
    let mut sick = healthy_cluster();
    sick[1].cordoned = true; // mars, not tagged web
    command(&mut s, "tag=web");
    answer_nodes(&mut s, sick.clone());
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("skipped luna: not rolled with a:") && l.contains("mars")),
        "{lines:?}"
    );
    s.send(Event::ConfirmAnswer(false));

    command(&mut s, "tag=web");
    answer_nodes(&mut s, healthy_cluster());
    s.send(Event::ConfirmAnswer(true));
    let mut p = take_preflight(&mut s, "luna");
    s.resolve(&mut p, clean_preflight());
    s.probe("luna", observed(&old("luna"), ""));
    let mut read = take_kube(&mut s);
    s.resolve(&mut read, Ok(KubeReply::Nodes(sick)));
    match state(&s, "luna") {
        RollState::Failed(why) => assert!(why.contains("mars"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(s.actions.is_empty() && s.preflights.is_empty());
}

// ---------------------------------------------------------------------------------------
// After the review: nothing starts after a failure, the built-in tags, the fleet's groups
// ---------------------------------------------------------------------------------------

/// Where the other machine is when something goes wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    Checks,
    Baseline,
    Nodes,
    Etcd,
    Drain,
    Update,
    Wait,
    Uncordon,
}

const STEPS: [At; 8] = [
    At::Checks,
    At::Baseline,
    At::Nodes,
    At::Etcd,
    At::Drain,
    At::Update,
    At::Wait,
    At::Uncordon,
];

/// Two at once: luna (group `a`, no cluster) is updating, and sol (group `b`, drain and etcd) is
/// at `step`.
fn sol_at(step: At) -> Shell {
    let mut config = two_config(RollRule::default(), 2);
    config.rolling.rules = [
        ("a".to_owned(), RollRule::default()),
        (
            "b".to_owned(),
            RollRule {
                drain: true,
                ..etcd_rule()
            },
        ),
    ]
    .into();
    let mut s = scanned(config, TWO, &ALL);
    plan_with_etcd(&mut s, etcd_cluster(), Ok(KubeReply::EtcdPods(all_ready())));
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(in_turn(&s), ["luna", "sol"]);
    pass_checks_without_read(&mut s, "luna");
    if step == At::Checks {
        return s;
    }
    let mut p = take_preflight(&mut s, "sol");
    s.resolve(&mut p, clean_preflight());
    if step == At::Baseline {
        return s;
    }
    s.probe("sol", observed(&old("sol"), ""));
    if step == At::Nodes {
        return s;
    }
    let mut read = take_kube(&mut s);
    s.resolve(&mut read, Ok(KubeReply::Nodes(etcd_cluster())));
    if step == At::Etcd {
        return s;
    }
    let mut pods = take_kube(&mut s);
    s.resolve(&mut pods, Ok(KubeReply::EtcdPods(all_ready())));
    if step == At::Drain {
        return s;
    }
    let mut drain = take_kube(&mut s);
    s.resolve(&mut drain, Ok(KubeReply::Done));
    if step == At::Update {
        return s;
    }
    let mut a = take_action(&mut s, "sol");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    if step == At::Wait {
        return s;
    }
    let mut w = take_await(&mut s, "sol");
    s.resolve(&mut w, Ok(()));
    s
}

fn fail_update_of(s: &mut Shell, machine: &str) {
    let mut a = take_action(s, machine);
    s.resolve(&mut a, ended(ActionResult::Failed));
}

fn drains_asked(s: &Shell) -> usize {
    s.kubes
        .iter()
        .filter(|k| matches!(k.operation.op, KubeOp::Drain { .. }))
        .count()
}

/// Answers the uncordon of `sol` that is outstanding.
fn uncordon_sol(s: &mut Shell, answer: Result<KubeReply, String>) {
    let i = s
        .kubes
        .iter()
        .position(|k| {
            k.operation.op
                == KubeOp::Uncordon {
                    node: "sol".to_owned(),
                }
        })
        .expect("sol is given back");
    let mut k = s.kubes.remove(i);
    s.resolve(&mut k, answer);
}

/// The drain of sol was asked to stop; it answers, and the node is given back.
fn end_cancelled_drain(s: &mut Shell, answer: KubeReply, uncordon: Result<KubeReply, String>) {
    let mut drain = take_kube(s);
    assert!(s.cancels.contains(&drain.operation.id), "cancelled");
    s.resolve(&mut drain, Ok(answer));
    assert!(
        s.actions.iter().all(|a| a.operation.machine != "sol"),
        "no clan after the drain"
    );
    uncordon_sol(s, uncordon);
}

#[test]
fn a_failure_while_the_other_machine_is_at_each_step() {
    for step in STEPS {
        let mut s = sol_at(step);
        let drains = drains_asked(&s);
        let outstanding: Vec<_> = s
            .kubes
            .iter()
            .map(|k| k.operation.id)
            .chain(s.preflights.iter().map(|p| p.operation.id))
            .collect();
        fail_update_of(&mut s, "luna");
        assert_eq!(drains_asked(&s), drains, "{step:?}: no new drain");
        match step {
            At::Checks | At::Baseline | At::Nodes | At::Etcd => {
                assert!(
                    matches!(state(&s, "sol"), RollState::Skipped(ref w)
                        if w.starts_with("not started: luna failed (")),
                    "{step:?}: {:?}",
                    state(&s, "sol")
                );
                assert!(
                    outstanding.iter().all(|id| s.cancels.contains(id)),
                    "{step:?}"
                );
            }
            At::Drain => end_cancelled_drain(&mut s, KubeReply::Done, Ok(KubeReply::Done)),
            At::Update => {
                let mut a = take_action(&mut s, "sol");
                s.resolve(&mut a, ended(ActionResult::Succeeded));
                let mut w = take_await(&mut s, "sol");
                s.resolve(&mut w, Ok(()));
                uncordon_sol(&mut s, Ok(KubeReply::Done));
            }
            At::Wait => {
                let mut w = take_await(&mut s, "sol");
                s.resolve(&mut w, Ok(()));
                uncordon_sol(&mut s, Ok(KubeReply::Done));
            }
            At::Uncordon => uncordon_sol(&mut s, Ok(KubeReply::Done)),
        }
        let sol = state(&s, "sol");
        match step {
            At::Update | At::Wait | At::Uncordon => assert_eq!(sol, RollState::Done, "{step:?}"),
            _ => assert!(matches!(sol, RollState::Skipped(_)), "{step:?}: {sol:?}"),
        }
        s.drop_cancelled();
        assert!(s.actions.is_empty() && s.preflights.is_empty(), "{step:?}");
        assert_eq!(s.view().roll.unwrap().status, RollStatus::Ended, "{step:?}");
        assert!(s.view().roll.unwrap().left_cordoned.is_empty(), "{step:?}");
    }
}

#[test]
fn a_quit_while_the_other_machine_is_at_each_step() {
    for step in STEPS {
        let mut s = sol_at(step);
        s.send(Event::Terminate);
        match step {
            At::Checks | At::Baseline | At::Nodes | At::Etcd => {
                assert_eq!(state(&s, "sol"), RollState::Cancelled, "{step:?}");
            }
            At::Drain => end_cancelled_drain(&mut s, KubeReply::Cancelled, Ok(KubeReply::Done)),
            At::Update => {
                let mut a = take_action(&mut s, "sol");
                s.resolve(&mut a, ended(ActionResult::Cancelled));
                assert_eq!(s.view().roll.unwrap().left_cordoned, ["sol"]);
            }
            At::Wait => assert_eq!(s.view().roll.unwrap().left_cordoned, ["sol"]),
            At::Uncordon => {
                uncordon_sol(&mut s, Ok(KubeReply::Done));
                assert_eq!(state(&s, "sol"), RollState::Done);
            }
        }
        let mut a = take_action(&mut s, "luna");
        s.resolve(&mut a, ended(ActionResult::Cancelled));
        assert!(s.view().quit, "{step:?}");
        s.drop_cancelled();
        assert!(s.actions.is_empty() && s.preflights.is_empty(), "{step:?}");
    }
}

#[test]
fn a_drain_cancelled_by_a_failure_and_not_given_back_is_still_named() {
    let mut s = sol_at(At::Drain);
    fail_update_of(&mut s, "luna");
    end_cancelled_drain(&mut s, KubeReply::Cancelled, Err("no".to_owned()));
    assert_eq!(s.view().roll.unwrap().left_cordoned, ["sol"]);
    assert!(notice(&s).contains("LEFT CORDONED: sol"), "{}", notice(&s));
}

/// A quit after the failure keeps the failure's reason for the machine whose drain is stopping.
#[test]
fn a_quit_after_a_failure_keeps_the_reason_of_the_drain_that_is_stopping() {
    let mut s = sol_at(At::Drain);
    fail_update_of(&mut s, "luna");
    s.send(Event::Terminate);
    let mut drain = take_kube(&mut s);
    s.resolve(&mut drain, Ok(KubeReply::Cancelled));
    uncordon_sol(&mut s, Ok(KubeReply::Done));
    assert!(matches!(state(&s, "sol"), RollState::Skipped(_)));
}

/// A cancel nobody asked for stops the run and is not called a failure; a skipped machine's line
/// does not repeat the command that gives a node back.
#[test]
fn a_cancelled_update_is_called_cancelled_and_a_skip_is_short() {
    let mut s = sol_at(At::Update);
    let mut a = take_action(&mut s, "sol");
    s.resolve(&mut a, ended(ActionResult::Cancelled));
    let lines = log_lines(&s);
    assert!(
        lines
            .iter()
            .any(|l| l == "sol was cancelled: nothing more of this run is started"),
        "{lines:?}"
    );
    assert_eq!(
        state(&s, "mars"),
        RollState::Skipped("not started: the update of sol was cancelled".to_owned())
    );
    let mut s = fail_luna(Break::Wait);
    match state(&s, "mars") {
        RollState::Skipped(why) => assert!(!why.contains("uncordon"), "{why}"),
        other => panic!("{other:?}"),
    }
    let mut a = take_action(&mut s, "sol");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
}

/// Machines of a fleet given as `(name, tags)`.
fn fleet_of(machines: &[(&str, &[&str])]) -> String {
    let entries: Vec<String> = machines
        .iter()
        .enumerate()
        .map(|(i, (name, tags))| {
            let tags: Vec<String> = tags.iter().map(|t| format!("\"{t}\"")).collect();
            format!(
                r#""{name}": {{"tags": [{}], "deploy": {{"targetHost": "root@10.1.0.{i}"}}}}"#,
                tags.join(",")
            )
        })
        .collect();
    format!("{{{}}}", entries.join(","))
}

fn bare(machines: &[(&str, &[&str])], parallel: usize) -> Shell {
    let mut config = config_with(RollRule::default(), parallel);
    config.rolling.rules.clear();
    config.access_check = false;
    let names: Vec<&str> = machines.iter().map(|(n, _)| *n).collect();
    scanned(config, &fleet_of(machines), &names)
}

#[test]
fn the_built_in_tags_are_one_group_with_no_configuration() {
    for tags in [
        ["k8s-master", "k8s-master"],
        ["taghmata", "taghmata"],
        ["k8s-master", "taghmata"],
        ["taghmata", "k8s-master"],
    ] {
        let machines: [(&str, &[&str]); 3] = [("m1", &tags[..1]), ("m2", &tags[1..]), ("z", &[])];
        let mut s = bare(&machines, 16);
        start(&mut s, Vec::new());
        assert_eq!(in_turn(&s), ["m1", "z"], "{tags:?}");
        finish_machine(&mut s, "m1");
        assert_eq!(in_turn(&s), ["m2", "z"], "{tags:?}");
    }
}

const CHAIN: [(&str, &[&str]); 3] = [
    ("m1", &["x", "web"]),
    ("m2", &["x", "y"]),
    ("m3", &["y", "web"]),
];

/// Two machines joined through a third that is not in the run stay apart.
#[test]
fn a_machine_left_out_of_the_run_still_keeps_apart_the_two_it_joins() {
    for frozen in [false, true] {
        let mut config = config_with(RollRule::default(), 16);
        config.rolling.rules = [
            ("x".to_owned(), RollRule::default()),
            ("y".to_owned(), RollRule::default()),
        ]
        .into();
        if frozen {
            config.freeze.declared = ["m2".to_owned()].into();
        }
        let mut s = scanned(config, &fleet_of(&CHAIN), &["m1", "m2", "m3"]);
        if frozen {
            s.send(Event::UpdateAll);
        } else {
            command(&mut s, "tag=web");
        }
        let lines = s.view().confirm.unwrap().lines;
        assert!(
            lines.contains(&"rolling x+y (one at a time): m1 → m3".to_owned()),
            "{lines:?}"
        );
        s.send(Event::ConfirmAnswer(true));
        assert_eq!(in_turn(&s), ["m1"]);
    }
}

const QUORUM: [(&str, &[&str]); 4] = [
    ("m1", &["taghmata"]),
    ("m2", &["k8s-master"]),
    ("m3", &["taghmata"]),
    ("z", &[]),
];

/// [`QUORUM`], where `down` did not answer the scan, with `frozen` frozen.
fn quorum(down: &str, frozen: &[&str]) -> Shell {
    let mut config = config_with(RollRule::default(), 1);
    config.rolling.rules.clear();
    config.access_check = false;
    config.freeze.declared = frozen.iter().map(|m| (*m).to_owned()).collect();
    let mut s = Shell::new();
    s.start_with(config, &fleet_of(&QUORUM));
    let mut eval = s.take_eval();
    for (m, _) in QUORUM {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for (m, _) in QUORUM {
        if m == down {
            s.probe(m, unreachable("no route to host"));
        } else {
            s.probe(m, observed(&old(m), ""));
        }
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s
}

#[test]
fn a_silent_machine_of_a_built_in_group_refuses_the_group_in_the_plan() {
    // In the run or not: m1 frozen and down holds the others back as much.
    for frozen in [&[][..], &["m1"][..]] {
        let mut s = quorum("m1", frozen);
        s.send(Event::UpdateAll);
        let lines = s.view().confirm.unwrap().lines;
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("skipped m2: not rolled with")
                    && l.ends_with("no answer to the last probe from m1")),
            "{lines:?}"
        );
        s.send(Event::ConfirmAnswer(true));
        let (began, _) = drive(&mut s);
        assert_eq!(began, ["z"]);
    }
}

#[test]
fn a_machine_of_a_built_in_group_silent_at_its_turn_skips_the_rest_of_the_group() {
    let mut s = quorum("", &[]);
    start(&mut s, Vec::new());
    let mut p = take_preflight(&mut s, "m1");
    s.resolve(&mut p, clean_preflight());
    s.probe("m1", unreachable("gone"));
    assert!(matches!(state(&s, "m1"), RollState::Refused(_)));
    for m in ["m2", "m3"] {
        assert_eq!(
            state(&s, m),
            RollState::Skipped("not started: m1 of its group does not answer".to_owned())
        );
    }
    assert_eq!(in_turn(&s), ["z"], "nothing was done: the others go on");
}

/// Two cluster groups, draining: the second waits for the first one's uncordon.
#[test]
fn the_cluster_is_busy_while_a_node_is_uncordoned() {
    let mut config = two_config(draining(), 4);
    config.rolling.rules = [("a".to_owned(), draining()), ("b".to_owned(), draining())].into();
    let mut s = scanned(config, TWO, &ALL);
    start(&mut s, healthy_cluster());
    assert_eq!(in_turn(&s), ["alfrost", "cerberus", "luna"]);
    pass_checks(&mut s, "luna");
    let mut drain = take_kube(&mut s);
    s.resolve(&mut drain, Ok(KubeReply::Done));
    let mut a = take_action(&mut s, "luna");
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(&mut s, "luna");
    s.resolve(&mut w, Ok(()));
    assert_eq!(state(&s, "luna"), RollState::Uncordoning);
    assert_eq!(state(&s, "sol"), RollState::Queued);
}

/// A member of a cluster group that asks for nothing itself holds the cluster as the others do.
#[test]
fn a_mixed_group_holds_the_cluster_whichever_member_is_in_its_turn() {
    for (plain, drained) in [("a1", "a2"), ("a2", "a1")] {
        let machines: [(&str, &[&str]); 3] = [
            (plain, &["k8s-master"]),
            (drained, &["k8s-master", "cp"]),
            ("w1", &["worker"]),
        ];
        let mut sorted = machines;
        sorted.sort_by_key(|(n, _)| *n);
        let mut config = config_with(draining(), 2);
        config.rolling.rules = [
            ("cp".to_owned(), draining()),
            ("worker".to_owned(), draining()),
        ]
        .into();
        let mut s = scanned(config, &fleet_of(&sorted), &["a1", "a2", "w1"]);
        s.send(Event::UpdateAll);
        answer_nodes(
            &mut s,
            ["a1", "a2", "w1"].map(|n| node(n, true, false)).to_vec(),
        );
        let lines = s.view().confirm.unwrap().lines;
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("drains and uncordons {drained} (600s)): a1 → a2"))),
            "{lines:?}"
        );
        s.send(Event::ConfirmAnswer(true));
        assert_eq!(in_turn(&s), ["a1"], "{plain}");
    }
}

#[test]
fn a_refusal_after_a_drain_whose_uncordon_fails_stops_the_run() {
    let mut s = sol_at(At::Update);
    let mut a = take_action(&mut s, "sol");
    s.resolve(&mut a, ended(ActionResult::Refused));
    uncordon_sol(&mut s, Err("no".to_owned()));
    assert!(matches!(state(&s, "sol"), RollState::Failed(_)));
    assert!(matches!(state(&s, "mars"), RollState::Skipped(_)));
}

#[test]
fn a_number_lowers_the_configured_one_too() {
    let mut s = two(RollRule::default(), 4);
    command(&mut s, "parallel=1");
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(in_turn(&s), ["luna"]);
}

#[test]
fn an_answer_of_the_wrong_kind_to_a_read_or_a_drain_stops_the_run() {
    for step in [At::Nodes, At::Drain] {
        let mut s = sol_at(step);
        let mut k = take_kube(&mut s);
        s.resolve(&mut k, Ok(KubeReply::Cluster(cluster())));
        if step == At::Drain {
            uncordon_sol(&mut s, Ok(KubeReply::Done));
        }
        assert!(matches!(state(&s, "sol"), RollState::Failed(_)), "{step:?}");
        assert!(
            matches!(state(&s, "mars"), RollState::Skipped(_)),
            "{step:?}"
        );
    }
}

#[test]
fn a_machine_that_is_up_to_date_is_not_counted_as_left_out_of_the_run() {
    let mut s = Shell::new();
    let mut config = two_config(RollRule::default(), 1);
    config.access_check = false;
    s.start_with(config, TWO);
    let mut eval = s.take_eval();
    let system = |m: &str| if m == "terra" { old(m) } else { new(m) };
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &system(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ALL {
        s.probe(m, observed(&old(m), ""));
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    command(&mut s, "tag=web");
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.contains(
            &"not in this run: 3 machines with an update pending, not tagged web".to_owned()
        ),
        "{lines:?}"
    );
}

/// While a lock is being taken there is no roll yet: `U` is not even asked about.
#[test]
fn u_is_refused_while_a_lock_is_being_taken() {
    let mut s = two(RollRule::default(), 1);
    command(&mut s, "tag=web");
    s.hold_lock = true;
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.held_locks.len(), 1, "the lock is being taken");
    s.send(Event::UpdateAll);
    assert_eq!(notice(&s), "update tag=web is already running");
    assert!(s.view().confirm.is_none());
}

#[test]
fn the_y_is_refused_when_the_fleet_was_read_again() {
    let mut s = two(RollRule::default(), 1);
    command(&mut s, "tag=web");
    s.send(Event::Refresh);
    s.send(Event::ConfirmAnswer(true));
    assert!(
        notice(&s).starts_with("the fleet was read again since the question"),
        "{}",
        notice(&s)
    );
    assert!(s.view().roll.is_none() && s.lock_requests.is_empty() && s.preflights.is_empty());
}

#[test]
fn the_access_warning_counts_the_machines_of_the_plan_only() {
    let mut config = two_config(k8s(), 1);
    config.access_check = true;
    let mut s = scanned(config, TWO, &ALL);
    s.send(Event::UpdateAll);
    let mut sick = healthy_cluster();
    sick[0].ready = false;
    answer_nodes(&mut s, sick);
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("warning: the access options of 4 of these machines")),
        "{lines:?}"
    );
}

#[test]
fn a_tagged_run_is_named_in_what_is_refused_meanwhile() {
    let mut s = two(RollRule::default(), 1);
    command(&mut s, "tag=web");
    s.send(Event::ConfirmAnswer(true));
    for event in [
        Event::UpdateAll,
        Event::UpdateSelected,
        Event::Refresh,
        Event::ToggleAct,
    ] {
        s.send(event.clone());
        assert!(
            notice(&s).starts_with("update tag=web is"),
            "{event:?}: {}",
            notice(&s)
        );
    }
}

/// xorshift, so that every run of the test is the same.
struct Dice(u64);

impl Dice {
    const fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }

    const fn one_in(&mut self, sides: u64) -> bool {
        self.roll(sides) == 0
    }
}

/// The etcd pods of a cluster whose nodes are `nodes`, all ready.
fn pods_of(nodes: &[Node]) -> KubeReply {
    let ready: Vec<(&str, bool)> = nodes.iter().map(|n| (n.name.as_str(), true)).collect();
    KubeReply::EtcdPods(pods(&ready))
}

/// Answers one outstanding request, chosen and answered by the dice. `false`: none is left.
fn answer_one(s: &mut Shell, dice: &mut Dice, nodes: &[Node]) -> bool {
    let checking = in_turn(s);
    // The baseline of a machine in its turn is its latest probe.
    let baselines: Vec<usize> = checking
        .iter()
        .filter(|m| state(s, m) == RollState::Checking)
        .filter_map(|m| s.probes.iter().rposition(|p| &p.operation.machine == m))
        .collect();
    let kinds = [
        s.preflights.len(),
        baselines.len(),
        s.kubes.len(),
        s.actions.len(),
        s.awaits.len(),
    ];
    let total: usize = kinds.iter().sum();
    if total == 0 {
        return false;
    }
    let mut pick = usize::try_from(dice.roll(total as u64)).unwrap();
    let mut kind = 0;
    while pick >= kinds[kind] {
        pick -= kinds[kind];
        kind += 1;
    }
    let bad = dice.one_in(12);
    match kind {
        0 => {
            let mut p = s.preflights.remove(pick);
            s.resolve(&mut p, clean_preflight());
        }
        1 => {
            let mut p = s.probes.remove(baselines[pick]);
            let outcome = if bad {
                unreachable("gone")
            } else {
                observed(&old(&p.operation.machine), "")
            };
            s.resolve(&mut p, outcome);
        }
        2 => {
            let mut k = s.kubes.remove(pick);
            let answer = match (&k.operation.op, bad) {
                (_, true) => Err("no".to_owned()),
                (KubeOp::Nodes, false) => Ok(KubeReply::Nodes(nodes.to_vec())),
                (KubeOp::EtcdPods, false) => Ok(pods_of(nodes)),
                _ => Ok(KubeReply::Done),
            };
            s.resolve(&mut k, answer);
        }
        3 => {
            let mut a = s.actions.remove(pick);
            let result = if bad {
                ActionResult::Failed
            } else {
                ActionResult::Succeeded
            };
            s.resolve(&mut a, ended(result));
        }
        _ => {
            let mut w = s.awaits.remove(pick);
            s.resolve(&mut w, if bad { Err("sick".to_owned()) } else { Ok(()) });
        }
    }
    true
}

// ---------------------------------------------------------------------------------------
// The second review: the checks are the fleet group's, the drain each machine's own
// ---------------------------------------------------------------------------------------

/// A scanned fleet in act mode, `down` unreachable and `current` with nothing to update.
fn scanned_with(config: Config, fleet: &str, names: &[&str], current: &[&str]) -> Shell {
    let mut s = Shell::new();
    s.start_with(config, fleet);
    let mut eval = s.take_eval();
    for m in names {
        let system = if current.contains(m) { old(m) } else { new(m) };
        s.eval_item(&mut eval, m, evaluated(m, &system));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in names {
        s.probe(m, observed(&old(m), ""));
    }
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s
}

/// Answers what the plan asks of a cluster whose nodes are `nodes`.
fn answer_plan(s: &mut Shell, nodes: &[Node]) {
    while let Some(mut k) = s.kubes.pop() {
        let answer = match k.operation.op {
            KubeOp::Context => KubeReply::Cluster(cluster()),
            KubeOp::Nodes => KubeReply::Nodes(nodes.to_vec()),
            _ => pods_of(nodes),
        };
        s.resolve(&mut k, Ok(answer));
    }
}

fn nodes_named(names: &[&str]) -> Vec<Node> {
    names
        .iter()
        .map(|n| Node {
            etcd: true,
            ..node(n, true, false)
        })
        .collect()
}

fn answer_kube(s: &mut Shell, op: &KubeOp, answer: Result<KubeReply, String>) {
    let mut k = take_kube(s);
    assert_eq!(&k.operation.op, op);
    s.resolve(&mut k, answer);
}

/// `a1`'s checks and baseline, the reads of the cluster and of etcd, its update and its wait.
fn full_turn(s: &mut Shell, machine: &str, nodes: &[Node], etcd: bool, node_of_its_own: bool) {
    pass_checks_without_read(s, machine);
    assert!(s.actions.is_empty(), "{machine}: the cluster is read first");
    answer_kube(s, &KubeOp::Nodes, Ok(KubeReply::Nodes(nodes.to_vec())));
    if etcd {
        assert!(s.actions.is_empty(), "{machine}: etcd is read first");
        answer_kube(s, &KubeOp::EtcdPods, Ok(pods_of(nodes)));
    }
    assert!(s.kubes.is_empty(), "{machine}: no drain of its own");
    let mut a = take_action(s, machine);
    s.resolve(&mut a, ended(ActionResult::Succeeded));
    let mut w = take_await(s, machine);
    assert_eq!(
        w.operation.node.as_deref(),
        node_of_its_own.then_some(machine)
    );
    assert_eq!(w.operation.etcd, etcd && node_of_its_own);
    s.resolve(&mut w, Ok(()));
}

#[test]
fn a_machine_left_out_still_has_its_group_checked_and_holding_the_cluster() {
    let checks = RollRule {
        drain: true,
        ..etcd_rule()
    };
    for left_out in ["frozen", "up to date", "without the tag"] {
        for parallel in [1, 2] {
            let machines: [(&str, &[&str]); 4] = [
                ("a1", &["k8s-master", "web"]),
                ("a2", &["k8s-master", "cp"]),
                ("w1", &["worker", "web"]),
                ("w2", &["worker"]),
            ];
            let mut config = config_with(checks, parallel);
            config.access_check = false;
            config.rolling.rules =
                [("cp".to_owned(), checks), ("worker".to_owned(), draining())].into();
            let current: &[&str] = if left_out == "up to date" {
                &["a2"]
            } else {
                &[]
            };
            if left_out == "frozen" {
                config.freeze.declared = ["a2".to_owned()].into();
            }
            let mut s = scanned_with(
                config,
                &fleet_of(&machines),
                &["a1", "a2", "w1", "w2"],
                current,
            );
            if left_out == "without the tag" {
                command(&mut s, "tag=web");
            } else {
                s.send(Event::UpdateAll);
            }
            let nodes = nodes_named(&["a1", "a2", "w1", "w2"]);
            answer_plan(&mut s, &nodes);
            let lines = s.view().confirm.unwrap().lines;
            let group = lines
                .iter()
                .find(|l| l.starts_with("rolling k8s-master ("))
                .unwrap_or_else(|| panic!("{lines:?}"));
            assert!(
                group.contains("node must be Ready") && group.contains("etcd member"),
                "{left_out}: {group}"
            );
            assert!(!group.contains("drains"), "a1 asks for no drain: {group}");
            s.send(Event::ConfirmAnswer(true));
            assert_eq!(in_turn(&s), ["a1"], "{left_out} {parallel}: w1 waits");
            full_turn(&mut s, "a1", &nodes, true, true);
            assert!(in_turn(&s).contains(&"w1".to_owned()), "{left_out}");
        }
    }
}

/// A control plane that has dropped out of the cluster refuses its group, though the checks are on
/// another tag than the built-in one. With no cluster rule nothing is asked of any cluster.
#[test]
fn a_machine_with_a_built_in_tag_has_to_be_a_node_of_its_groups_cluster() {
    for builtin in ["k8s-master", "taghmata"] {
        let (one, both) = ([builtin], [builtin, "cp"]);
        let machines: [(&str, &[&str]); 3] = [("a1", &one), ("a2", &both), ("a3", &both)];
        let names = ["a1", "a2", "a3"];
        let mut config = config_with(etcd_rule(), 1);
        config.access_check = false;
        config.rolling.rules = [("cp".to_owned(), etcd_rule())].into();
        let mut s = scanned(config.clone(), &fleet_of(&machines), &names);
        s.send(Event::UpdateAll);
        answer_plan(&mut s, &nodes_named(&["a2", "a3"]));
        assert!(s.view().confirm.is_none(), "{builtin}: nothing to update");
        assert!(
            notice(&s).contains("a1 is not a node of the cluster"),
            "{}",
            notice(&s)
        );

        config.rolling.rules.clear();
        let mut s = scanned(config, &fleet_of(&machines), &names);
        s.send(Event::UpdateAll);
        assert!(s.kubes.is_empty(), "{builtin}: no cluster rule, no cluster");
        assert!(s.view().confirm.is_some(), "{builtin}");
    }
}

#[test]
fn a_node_that_is_back_at_its_machines_turn_is_waited_for() {
    for rule in [k8s(), etcd_rule()] {
        let mut s = bridge(rule, &["n1", "n2"]);
        s.send(Event::ConfirmAnswer(true));
        let nodes = nodes_named(&["lb", "n1", "n2"]);
        full_turn(&mut s, "lb", &nodes, rule.etcd, true);
        assert_eq!(state(&s, "lb"), RollState::Done);
    }
}

#[test]
fn a_drain_only_group_says_the_cluster_is_checked_though_a_member_drains() {
    let drain_only = RollRule {
        drain: true,
        ..RollRule::default()
    };
    let s = bridge(drain_only, &["n1", "n2"]);
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.contains(
            &"rolling a+b (one at a time; the cluster is checked before each machine; drains and \
              uncordons n1 (600s), n2 (600s)): lb → n1 → n2"
                .to_owned()
        ),
        "{lines:?}"
    );
}

/// A drain is enough to make a group the cluster's, also when only a machine that is left out
/// asks for it.
#[test]
fn a_drain_only_machine_left_out_still_has_its_group_holding_the_cluster() {
    let machines: [(&str, &[&str]); 3] = [
        ("a1", &["k8s-master"]),
        ("a2", &["k8s-master", "dr"]),
        ("w1", &["worker"]),
    ];
    let drain_only = RollRule {
        drain: true,
        ..RollRule::default()
    };
    let mut config = config_with(drain_only, 2);
    config.access_check = false;
    config.rolling.rules = [
        ("dr".to_owned(), drain_only),
        ("worker".to_owned(), draining()),
    ]
    .into();
    config.freeze.declared = ["a2".to_owned()].into();
    let mut s = scanned(config, &fleet_of(&machines), &["a1", "a2", "w1"]);
    s.send(Event::UpdateAll);
    answer_plan(&mut s, &nodes_named(&["a1", "a2", "w1"]));
    let lines = s.view().confirm.unwrap().lines;
    assert!(
        lines.contains(
            &"rolling k8s-master (one at a time; the cluster is checked before each machine): a1"
                .to_owned()
        ),
        "{lines:?}"
    );
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(in_turn(&s), ["a1"]);
}

/// lb asks for nothing and is no node; n1 is in both groups; `a` is what the cluster is asked.
const BRIDGE: [(&str, &[&str]); 3] = [("lb", &["b"]), ("n1", &["a", "b"]), ("n2", &["a"])];

fn bridge(rule: RollRule, nodes: &[&str]) -> Shell {
    let mut config = config_with(rule, 1);
    config.access_check = false;
    config.rolling.rules = [
        ("a".to_owned(), rule),
        ("b".to_owned(), RollRule::default()),
    ]
    .into();
    let mut s = scanned(config, &fleet_of(&BRIDGE), &["lb", "n1", "n2"]);
    s.send(Event::UpdateAll);
    answer_plan(&mut s, &nodes_named(nodes));
    s
}

#[test]
fn a_member_that_asks_for_nothing_and_is_no_node_is_updated_without_a_node_of_its_own() {
    for rule in [k8s(), etcd_rule(), draining()] {
        let mut s = bridge(rule, &["n1", "n2"]);
        let lines = s.view().confirm.unwrap().lines;
        assert!(
            lines.contains(
                &"lb is not a node of the cluster and asks for nothing itself: no node of its own \
                  is checked or waited for; group a+b still holds the cluster"
                    .to_owned()
            ),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.starts_with("skipped")), "{lines:?}");
        s.send(Event::ConfirmAnswer(true));
        assert_eq!(in_turn(&s), ["lb"]);
        let nodes = nodes_named(&["n1", "n2"]);
        full_turn(&mut s, "lb", &nodes, rule.etcd, false);
        assert_eq!(state(&s, "lb"), RollState::Done);
        assert_eq!(in_turn(&s), ["n1"]);
    }
}

#[test]
fn the_cluster_is_still_checked_before_a_member_with_no_node() {
    let mut s = bridge(k8s(), &["n1", "n2"]);
    s.send(Event::ConfirmAnswer(true));
    pass_checks_without_read(&mut s, "lb");
    let mut nodes = nodes_named(&["n1", "n2"]);
    nodes[0].ready = false;
    answer_kube(&mut s, &KubeOp::Nodes, Ok(KubeReply::Nodes(nodes)));
    assert!(matches!(state(&s, "lb"), RollState::Failed(_)));
    assert!(s.actions.is_empty());
}

#[test]
fn a_member_that_asks_for_the_cluster_and_is_no_node_refuses_the_group() {
    let mut s = bridge(k8s(), &["n1"]);
    assert!(s.view().confirm.is_none(), "nothing to update");
    assert!(
        notice(&s).contains("n2 is not a node of the cluster") && !notice(&s).contains("lb is not"),
        "{}",
        notice(&s)
    );
    s.send(Event::ConfirmAnswer(true));
    assert!(s.view().roll.is_none());
}

#[test]
fn skipped_machines_get_the_whole_reason_and_not_the_note_on_a_cordoned_node() {
    let mut s = sol_at(At::Baseline);
    s.probe("sol", observed(&old("sol"), ""));
    let mut nodes = etcd_cluster();
    nodes[1].ready = false;
    nodes[2].cordoned = true;
    answer_kube(&mut s, &KubeOp::Nodes, Ok(KubeReply::Nodes(nodes.clone())));
    let RollState::Skipped(why) = state(&s, "mars") else {
        panic!("{:?}", state(&s, "mars"));
    };
    assert_eq!(
        why,
        format!(
            "not started: sol failed (the cluster is not healthy: node {} is NotReady; node {} \
             is cordoned)",
            nodes[1].name, nodes[2].name
        )
    );

    // A drain that fails and cannot be undone: the machine's own line has the note.
    let mut s = sol_at(At::Drain);
    answer_kube(
        &mut s,
        &KubeOp::Drain {
            node: "sol".to_owned(),
            timeout_seconds: 600,
        },
        Err("a pod would not go".to_owned()),
    );
    uncordon_sol(&mut s, Err("no".to_owned()));
    let RollState::Failed(own) = state(&s, "sol") else {
        panic!("{:?}", state(&s, "sol"));
    };
    assert!(
        own.starts_with("drain failed: a pod would not go; node sol may still be cordoned"),
        "{own}"
    );
    assert_eq!(
        state(&s, "mars"),
        RollState::Skipped("not started: sol failed (drain failed: a pod would not go)".to_owned())
    );
}

/// The update went through and the node could not be given back: that stops the run, and the
/// others are told so without the command, which is on the machine's own line.
#[test]
fn an_update_whose_uncordon_fails_stops_the_run_and_keeps_the_note_to_itself() {
    let mut s = sol_at(At::Uncordon);
    uncordon_sol(&mut s, Err("no".to_owned()));
    let RollState::Failed(own) = state(&s, "sol") else {
        panic!("{:?}", state(&s, "sol"));
    };
    assert!(
        own.starts_with("updated, but its node was not uncordoned; node sol may still be cordoned")
            && own.contains("uncordon sol"),
        "{own}"
    );
    assert_eq!(
        state(&s, "mars"),
        RollState::Skipped(
            "not started: sol failed (updated, but its node was not uncordoned)".to_owned()
        )
    );
}

#[test]
fn a_silent_built_in_group_says_why_each_machine_is_not_known_to_be_up() {
    let fleet = r#"{
      "m1": {"tags": ["taghmata"], "deploy": {"targetHost": "root@10.1.0.1"}},
      "m2": {"tags": ["taghmata"], "deploy": {"targetHost": "root@10.1.0.2"}},
      "m3": {"tags": ["taghmata"], "deploy": {"targetHost": "-oProxyCommand=x"}},
      "m4": {"tags": ["taghmata"], "deploy": {"targetHost": "root@10.1.0.4"}}
    }"#;
    let mut config = config_with(RollRule::default(), 1);
    config.access_check = false;
    let mut s = Shell::new();
    s.start_with(config, fleet);
    let mut eval = s.take_eval();
    for m in ["m1", "m2", "m3", "m4"] {
        s.eval_item(&mut eval, m, evaluated(m, &new(m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    s.probe("m1", observed(&old("m1"), ""));
    s.probe("m4", unreachable("no route to host"));
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s.send(Event::UpdateAll);
    assert!(s.view().confirm.is_none(), "nothing to update");
    assert!(
        notice(&s).contains(
            "no answer to the last probe from m4; m2 is still being probed; m3 has no usable ssh \
             target"
        ),
        "{}",
        notice(&s)
    );
}

#[test]
fn a_cancelled_drain_that_ends_in_an_error_takes_the_stops_reason() {
    for (quit, answer) in [
        (false, Err("boom".to_owned())),
        (false, Ok(KubeReply::Cluster(cluster()))),
        (true, Err("boom".to_owned())),
    ] {
        let mut s = sol_at(At::Drain);
        if quit {
            s.send(Event::Terminate);
        } else {
            fail_update_of(&mut s, "luna");
        }
        let mut drain = take_kube(&mut s);
        s.resolve(&mut drain, answer);
        uncordon_sol(&mut s, Ok(KubeReply::Done));
        if quit {
            assert_eq!(state(&s, "sol"), RollState::Cancelled);
        } else {
            let RollState::Skipped(why) = state(&s, "sol") else {
                panic!("{:?}", state(&s, "sol"));
            };
            assert!(why.starts_with("not started: luna failed ("), "{why}");
        }
        assert_eq!(s.view().roll.unwrap().left_cordoned, Vec::<String>::new());
    }
}

// ---------------------------------------------------------------------------------------
// Random fleets
// ---------------------------------------------------------------------------------------

const HOSTS: [&str; 7] = ["h0", "h1", "h2", "h3", "h4", "h5", "h6"];
const TAGS: [&str; 6] = ["k8s-master", "taghmata", "a", "b", "c", "d"];

/// A fleet made by the dice, and what the test itself works out about it.
struct Fleet {
    tags: Vec<Vec<&'static str>>,
    rules: BTreeMap<String, RollRule>,
    frozen: Vec<&'static str>,
    current: Vec<&'static str>,
    down: Vec<&'static str>,
    nodes: Vec<&'static str>,
}

impl Fleet {
    fn new(dice: &mut Dice) -> Self {
        let mut rules = BTreeMap::new();
        for tag in TAGS {
            if !dice.one_in(3) {
                let rule = RollRule {
                    kubernetes: dice.one_in(3),
                    drain: dice.one_in(4),
                    etcd: dice.one_in(5),
                    ..RollRule::default()
                };
                rules.insert(tag.to_owned(), rule);
            }
        }
        let tags = HOSTS
            .iter()
            .map(|_| TAGS.into_iter().filter(|_| dice.one_in(5)).collect())
            .collect();
        let some = |dice: &mut Dice, one_in| -> Vec<&'static str> {
            HOSTS.into_iter().filter(|_| dice.one_in(one_in)).collect()
        };
        Self {
            tags,
            rules,
            frozen: some(dice, 8),
            current: some(dice, 8),
            down: some(dice, 25),
            nodes: HOSTS.into_iter().filter(|_| !dice.one_in(8)).collect(),
        }
    }

    fn rolls(&self, tag: &str) -> bool {
        self.rules.contains_key(tag) || tag == "k8s-master" || tag == "taghmata"
    }

    fn rules_of(&self, i: usize) -> impl Iterator<Item = &RollRule> {
        self.tags[i].iter().filter_map(|t| self.rules.get(*t))
    }

    /// Which group each machine is in: the lowest index it is joined to, `None` for a free one.
    fn groups(&self) -> Vec<Option<usize>> {
        let joined = |t: &str| t == "k8s-master" || t == "taghmata";
        let together = |a: usize, b: usize| {
            self.tags[a].iter().any(|t| {
                self.rolls(t)
                    && self.tags[b]
                        .iter()
                        .any(|u| t == u || (joined(t) && joined(u)))
            })
        };
        let mut root: Vec<usize> = (0..HOSTS.len()).collect();
        for _ in HOSTS {
            for a in 0..HOSTS.len() {
                for b in 0..HOSTS.len() {
                    if together(a, b) {
                        root[a] = root[a].min(root[b]);
                    }
                }
            }
        }
        (0..HOSTS.len())
            .map(|i| {
                self.tags[i]
                    .iter()
                    .any(|t| self.rolls(t))
                    .then_some(root[i])
            })
            .collect()
    }
}

/// Random fleets, rules, numbers and runs, with machines left out, answered in random order with
/// failures and quits. The groups are worked out here, not taken from the planner.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one run, its invariants read in order"
)]
fn random_fleets_keep_the_limit_the_groups_the_checks_and_the_stop() {
    let mut dice = Dice(0x5eed_0059_2027_0102);
    let (mut runs, mut failed, mut quit, mut clans, mut checked, mut nodeless) = (0, 0, 0, 0, 0, 0);
    for run in 0..600 {
        let fleet = Fleet::new(&mut dice);
        let parallel = [1, 2, 3, 16][run % 4];
        let tagged = run % 3 == 0;
        let groups = fleet.groups();
        let any = |g: usize, f: &dyn Fn(&RollRule) -> bool| {
            (0..HOSTS.len())
                .filter(|&i| groups[i] == Some(g))
                .any(|i| fleet.rules_of(i).any(f))
        };
        let holds =
            |i: usize| groups[i].is_some_and(|g| any(g, &|r| r.kubernetes || r.etcd || r.drain));
        let waits = |i: usize| groups[i].is_some_and(|g| any(g, &|r| r.kubernetes || r.etcd));
        let etcd = |i: usize| groups[i].is_some_and(|g| any(g, &|r| r.etcd));
        let builtin = |i: usize| {
            fleet.tags[i]
                .iter()
                .any(|t| *t == "k8s-master" || *t == "taghmata")
        };
        let asks = |i: usize| {
            fleet.rules_of(i).any(|r| r.kubernetes || r.etcd || r.drain) || (builtin(i) && holds(i))
        };
        let host = |m: &str| HOSTS.iter().position(|h| *h == m).expect("a host");

        let mut config = config_with(k8s(), parallel);
        config.access_check = false;
        config.rolling.rules.clone_from(&fleet.rules);
        config.freeze.declared = fleet.frozen.iter().map(|m| (*m).to_owned()).collect();
        let tags: Vec<Vec<&str>> = fleet
            .tags
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut t = t.clone();
                if i % 2 == 0 {
                    t.push("web");
                }
                t
            })
            .collect();
        let machines: Vec<(&str, &[&str])> = HOSTS
            .iter()
            .zip(&tags)
            .map(|(h, t)| (*h, t.as_slice()))
            .collect();
        let mut s = Shell::new();
        s.start_with(config, &fleet_of(&machines));
        let mut eval = s.take_eval();
        for m in HOSTS {
            let system = if fleet.current.contains(&m) {
                old(m)
            } else {
                new(m)
            };
            s.eval_item(&mut eval, m, evaluated(m, &system));
        }
        s.resolve(&mut eval, EvalAnswer::Finished { error: None });
        for m in HOSTS {
            if fleet.down.contains(&m) {
                s.probe(m, unreachable("gone"));
            } else {
                s.probe(m, observed(&old(m), ""));
            }
        }
        s.send(Event::ToggleAct);
        s.send(Event::ConfirmAnswer(true));
        let nodes = nodes_named(&fleet.nodes);
        s.probes.clear();
        if tagged {
            command(&mut s, "tag=web");
        } else {
            s.send(Event::UpdateAll);
        }
        answer_plan(&mut s, &nodes);
        if s.view().confirm.is_none() {
            continue;
        }
        s.send(Event::ConfirmAnswer(true));
        runs += 1;
        let mut stopped = false;
        let mut drains = BTreeSet::new();
        let mut updates = BTreeSet::new();
        let (mut read, mut read_etcd) = (BTreeSet::new(), BTreeSet::new());
        for step in 0.. {
            assert!(step < 1000, "run {run} never ends");
            let roll = s.view().roll.expect("a roll");
            let turn: Vec<usize> = in_turn(&s).iter().map(|m| host(m)).collect();
            assert!(turn.len() <= parallel, "run {run}: {turn:?}");
            let mut seen = BTreeSet::new();
            for g in turn.iter().filter_map(|&i| groups[i]) {
                assert!(seen.insert(g), "run {run}: two of a group: {turn:?}");
            }
            let holding: Vec<usize> = turn.iter().copied().filter(|&i| holds(i)).collect();
            assert!(
                holding.len() <= 1,
                "run {run}: two hold the cluster: {turn:?}"
            );
            if roll.status == RollStatus::Ended {
                break;
            }
            let before = s.issued_actions.len();
            let waited = s.awaits.len();
            if dice.one_in(150) {
                quit += 1;
                s.send(Event::Terminate);
                if s.view().quit && s.view().roll.is_some_and(|r| r.status == RollStatus::Ended) {
                    break;
                }
            } else {
                // Which read is about to be answered, if one is, is seen by what is left.
                let reading =
                    |s: &Shell, op: &KubeOp| s.kubes.iter().any(|k| &k.operation.op == op);
                let (had_nodes, had_pods) =
                    (reading(&s, &KubeOp::Nodes), reading(&s, &KubeOp::EtcdPods));
                assert!(
                    answer_one(&mut s, &mut dice, &nodes),
                    "run {run} is stuck: {:?}",
                    s.view().roll
                );
                if had_nodes && !reading(&s, &KubeOp::Nodes) {
                    read.extend(holding.iter().copied());
                }
                if had_pods && !reading(&s, &KubeOp::EtcdPods) {
                    read_etcd.extend(holding.iter().copied());
                }
            }
            for a in &s.actions {
                if !updates.insert(a.operation.id) {
                    continue;
                }
                let a = &a.operation;
                let i = host(&a.machine);
                assert!(!fleet.frozen.contains(&HOSTS[i]), "run {run}: frozen");
                assert!(
                    !(builtin(i) && holds(i)) || fleet.nodes.contains(&HOSTS[i]),
                    "run {run}: clan on {}, which has dropped out of the cluster",
                    a.machine
                );
                assert!(
                    !holds(i) || read.contains(&i),
                    "run {run}: clan on {} with no node read",
                    a.machine
                );
                assert!(
                    !etcd(i) || read_etcd.contains(&i),
                    "run {run}: clan on {} with no etcd read",
                    a.machine
                );
                checked += usize::from(holds(i));
                let joined_down = (0..HOSTS.len()).any(|j| {
                    groups[j] == groups[i] && groups[i].is_some() && fleet.down.contains(&HOSTS[j])
                }) && (0..HOSTS.len()).any(|j| {
                    groups[j] == groups[i]
                        && fleet.tags[j]
                            .iter()
                            .any(|t| *t == "k8s-master" || *t == "taghmata")
                });
                assert!(!joined_down, "run {run}: {} beside a silent one", a.machine);
            }
            for w in s.awaits.iter().skip(waited) {
                let i = host(&w.operation.machine);
                let own = asks(i) || fleet.nodes.contains(&HOSTS[i]) || !holds(i);
                nodeless += usize::from(!own);
                assert_eq!(w.operation.node.is_some(), waits(i) && own, "run {run}");
                assert_eq!(w.operation.etcd, etcd(i) && own, "run {run}");
            }
            let mut new_drains = 0;
            for k in &s.kubes {
                if let KubeOp::Drain { node, .. } = &k.operation.op
                    && drains.insert(k.operation.id)
                {
                    new_drains += 1;
                    let i = host(node);
                    assert!(
                        fleet.rules_of(i).any(|r| r.drain),
                        "run {run}: {node} is drained and did not ask"
                    );
                }
            }
            let now = s
                .view()
                .roll
                .is_some_and(|r| r.status == RollStatus::Stopping)
                || log_lines(&s)
                    .iter()
                    .any(|l| l.ends_with("nothing more of this run is started"));
            if stopped {
                assert_eq!(
                    s.issued_actions.len(),
                    before,
                    "run {run}: clan after the stop"
                );
                assert_eq!(new_drains, 0, "run {run}: a drain after the stop");
            }
            if now && !stopped {
                failed += 1;
            }
            stopped = now;
        }
        clans += s.issued_actions.len();
    }
    // The dice did reach what is being checked.
    assert!(
        runs > 250 && failed > 40 && quit > 8 && clans > 400 && checked > 40 && nodeless > 2,
        "{runs} {failed} {quit} {clans} {checked} {nodeless}"
    );
}
