//! A hand-driven shell for the core's tests: it keeps every request the core makes, by
//! kind, and resolves the ones a test chooses, in the order the test chooses. No I/O, no
//! async runtime, no clock.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of the harness"
)]

use std::collections::BTreeMap;

use auspex_core::effects::{
    AccessRequest, ActionRequest, AlertsRequest, AwaitRequest, BaselineRequest, BehindRequest,
    CacheRequest, DeployedClosureRequest, DeployedNote, EvalAnswer, EvalRequest, FilesRequest,
    FleetLockRequest, ForgeHeadRequest, ForgeStatusRequest, GenerationsRequest, InputsRequest,
    InspectRequest, InventoryRequest, JournalRequest, KubeRequest, LoadFreezesRequest, LogRequest,
    NotifyRequest, PendingClosureRequest, PreflightRequest, ProbeRequest, PrometheusRequest,
    ResolveRequest, RunnersRequest, SaveFreezeRequest, ShellRequest, TimelineRequest, TreeRequest,
    VarsRequest, WatchRequest,
};
use auspex_core::{
    Auspex, Config, Core, DiffConfig, Effect, Event, FreezeConfig, PrometheusConfig, RequestId,
    ViewModel,
};
use auspex_domain::eval::{EvalFailure, EvalOutcome, EvalSuccess};
use auspex_domain::fleet::{Machine, parse_inventory};
use auspex_domain::observe::{ProbeExit, ProbeOutcome, PromSample, StorePath, parse_probe};
use auspex_domain::report::MachineReport;
use crux_core::Request;
use crux_core::capability::Operation;

/// A store path whose hash starts with `c` (one of nix's base-32 characters).
pub fn path(c: char, name: &str) -> String {
    format!("/nix/store/{c}123456789abcdfghijklmnpqrsvwxyz-{name}")
}

/// A probe that ran to its end on NixOS. `extra` is more `key=value` lines.
pub fn observed(current: &str, extra: &str) -> ProbeOutcome {
    parse_probe(
        &format!(
            "auspex_probe=1\nprobe=nixos\ncurrent_system={current}\nsystem_state=running\n\
             failed_units=[]\nuptime_seconds=100\nload=0.5 0.25 0.125\n\
             root_disk_kb=1000 400 600\n{extra}auspex_end=1\n"
        ),
        "",
        ProbeExit::Code(0),
    )
}

/// A probe of a machine with one failed unit.
pub fn observed_failed_unit(current: &str, unit: &str) -> ProbeOutcome {
    parse_probe(
        &format!(
            "auspex_probe=1\nprobe=nixos\ncurrent_system={current}\nsystem_state=degraded\n\
             failed_units=[{{\"unit\":\"{unit}\"}}]\nuptime_seconds=100\n\
             load=0.5 0.25 0.125\nroot_disk_kb=1000 400 600\nauspex_end=1\n"
        ),
        "",
        ProbeExit::Code(0),
    )
}

/// ssh failed.
pub fn unreachable(reason: &str) -> ProbeOutcome {
    ProbeOutcome::Unreachable {
        reason: reason.to_owned(),
    }
}

/// An evaluated toplevel.
pub fn evaluated(machine: &str, out: &str) -> EvalOutcome {
    EvalOutcome::Success(EvalSuccess {
        attr: machine.to_owned(),
        attr_path: vec![machine.to_owned()],
        drv_path: StorePath::new(format!("{out}.drv")).unwrap(),
        out_path: StorePath::new(out).unwrap(),
        system: Some("x86_64-linux".to_owned()),
    })
}

/// A failed evaluation.
pub fn eval_failed(machine: &str, lines: &[&str]) -> EvalOutcome {
    EvalOutcome::Error(EvalFailure {
        attr: machine.to_owned(),
        attr_path: vec![machine.to_owned()],
        error_tail: lines.iter().map(|l| (*l).to_owned()).collect(),
    })
}

/// A Prometheus sample.
pub const fn sample(uptime: u64, age_seconds: u64) -> PromSample {
    PromSample {
        uptime_seconds: Some(uptime),
        root_disk: None,
        load: None,
        memory: None,
        age_seconds,
    }
}

/// Machines from inventory JSON.
pub fn inventory(json: &str) -> Vec<Machine> {
    parse_inventory(json).unwrap()
}

/// Three IP-literal machines.
pub const THREE: &str = r#"{
  "terra": {"deploy": {"targetHost": "root@192.168.1.10"}},
  "luna":  {"deploy": {"targetHost": "root@192.168.1.11"}},
  "sol":   {"deploy": {"targetHost": "root@192.168.1.12"}}
}"#;

/// A configuration with Prometheus (max age 60 s) and a binary cache.
pub fn full_config() -> Config {
    Config {
        flake: "/fleet".to_owned(),
        target_overrides: BTreeMap::new(),
        prometheus: Some(PrometheusConfig {
            instances: BTreeMap::new(),
            max_age_seconds: 60,
        }),
        alertmanager: None,
        forge: None,
        runners: None,
        binary_cache: true,
        diff: None,
        allow_act: false,
        local_system: String::new(),
        access_check: false,
        public_machines: std::collections::BTreeSet::new(),
        preflight_timeout_seconds: 90,
        watch_seconds: 0,
        freeze: FreezeConfig::default(),
        rolling: auspex_core::RollingConfig::default(),
        files: None,
    }
}

/// [`full_config`] with the package preview on, `timeouts.diff` being 90 s.
pub fn diff_config() -> Config {
    Config {
        diff: Some(DiffConfig {
            timeout_seconds: 90,
        }),
        ..full_config()
    }
}

/// A configuration with neither Prometheus nor a cache.
pub fn bare_config() -> Config {
    Config {
        flake: "/fleet".to_owned(),
        ..Config::default()
    }
}

/// Every request the core has made and the test has not resolved yet, by kind.
pub struct Shell {
    pub core: Core<Auspex>,
    pub inventory: Vec<Request<InventoryRequest>>,
    pub probes: Vec<Request<ProbeRequest>>,
    pub evals: Vec<Request<EvalRequest>>,
    pub prometheus: Vec<Request<PrometheusRequest>>,
    pub alerts: Vec<Request<AlertsRequest>>,
    /// The CI badge's reads of `HEAD`, and its questions to the forge.
    pub forge_heads: Vec<Request<ForgeHeadRequest>>,
    pub forge_statuses: Vec<Request<ForgeStatusRequest>>,
    /// The counts of commits behind, which the test answers as the shell would.
    pub behinds: Vec<Request<BehindRequest>>,
    /// The counts of commits touching a machine's files.
    pub files: Vec<Request<FilesRequest>>,
    /// The runners view's questions to the forges, one per `[[runners.forge]]` entry.
    pub runner_requests: Vec<Request<RunnersRequest>>,
    pub caches: Vec<Request<CacheRequest>>,
    pub resolves: Vec<Request<ResolveRequest>>,
    pub journals: Vec<Request<JournalRequest>>,
    pub unit_journals: Vec<Request<auspex_core::UnitJournalRequest>>,
    pub inputs: Vec<Request<InputsRequest>>,
    pub watches: Vec<Request<WatchRequest>>,
    pub baselines: Vec<Request<BaselineRequest>>,
    /// The id of every action request, in order.
    pub issued_actions: Vec<RequestId>,
    pub timelines: Vec<Request<TimelineRequest>>,
    pub generations: Vec<Request<GenerationsRequest>>,
    pub made: Vec<DeployedNote>,
    /// The vars tab's reads, which the test answers as the shell would.
    pub vars: Vec<Request<VarsRequest>>,
    /// The config inspector's requests.
    pub inspects: Vec<Request<InspectRequest>>,
    pub deployed: Vec<Request<DeployedClosureRequest>>,
    pub pending_closures: Vec<Request<PendingClosureRequest>>,
    /// Update and build requests, which the test answers as the shell would.
    pub actions: Vec<Request<ActionRequest>>,
    /// The checks before an update, which the test answers as the shell would.
    pub preflights: Vec<Request<PreflightRequest>>,
    /// The option diffs asked for.
    pub accesses: Vec<Request<AccessRequest>>,
    /// `s` requests: the terminal lent to ssh, until the test answers.
    pub shells: Vec<Request<ShellRequest>>,
    /// Freeze and unfreeze saves, which the test answers as the shell would.
    pub freezes: Vec<Request<SaveFreezeRequest>>,
    /// What the freeze state file says, as the shell would read it for a [`LoadFreezesRequest`]:
    /// answered at once from this (so a test that does not care sees its update go through), or
    /// held in `loads` when `hold_freeze_loads` is set.
    pub freeze_file: Result<std::collections::BTreeSet<String>, String>,
    pub hold_freeze_loads: bool,
    /// The re-reads of the freeze file the core asked for and the test holds.
    pub loads: Vec<Request<LoadFreezesRequest>>,
    /// Calls to the cluster, which the test answers as the shell would.
    pub kubes: Vec<Request<KubeRequest>>,
    /// Waits for an updated machine to be healthy.
    pub awaits: Vec<Request<AwaitRequest>>,
    /// Every word for the Log tab, in order.
    pub logs: Vec<LogRequest>,
    /// Every fleet-lock request the core made, and every unlock, in order.
    pub lock_requests: Vec<FleetLockRequest>,
    pub unlocks: Vec<RequestId>,
    /// What the shell says to a lock request: `Ok` (the default) or why not.
    pub lock_answer: Result<(), String>,
    /// What the shell finds in the fleet repository for a plan, answered at once unless held.
    pub tree_answer: Result<auspex_domain::preflight::TreeState, String>,
    pub hold_tree: bool,
    pub trees: Vec<Request<TreeRequest>>,
    /// Hold the fleet-lock requests instead of answering them at once.
    pub hold_lock: bool,
    pub held_locks: Vec<Request<FleetLockRequest>>,
    /// Everything the core has asked to be told to the operator, in order.
    pub notifications: Vec<NotifyRequest>,
    /// Every cancel the core has emitted, in order.
    pub cancels: Vec<RequestId>,
    /// Every request id the core has issued, in order.
    pub issued: Vec<RequestId>,
}

impl Default for Shell {
    fn default() -> Self {
        Self::new()
    }
}

impl Shell {
    pub fn new() -> Self {
        Self {
            core: Core::new(),
            inventory: Vec::new(),
            probes: Vec::new(),
            evals: Vec::new(),
            prometheus: Vec::new(),
            alerts: Vec::new(),
            forge_heads: Vec::new(),
            forge_statuses: Vec::new(),
            behinds: Vec::new(),
            files: Vec::new(),
            runner_requests: Vec::new(),
            caches: Vec::new(),
            resolves: Vec::new(),
            journals: Vec::new(),
            unit_journals: Vec::new(),
            inputs: Vec::new(),
            watches: Vec::new(),
            baselines: Vec::new(),
            issued_actions: Vec::new(),
            timelines: Vec::new(),
            generations: Vec::new(),
            made: Vec::new(),
            vars: Vec::new(),
            inspects: Vec::new(),
            deployed: Vec::new(),
            pending_closures: Vec::new(),
            actions: Vec::new(),
            preflights: Vec::new(),
            accesses: Vec::new(),
            shells: Vec::new(),
            freezes: Vec::new(),
            freeze_file: Ok(std::collections::BTreeSet::new()),
            hold_freeze_loads: false,
            loads: Vec::new(),
            kubes: Vec::new(),
            awaits: Vec::new(),
            logs: Vec::new(),
            lock_requests: Vec::new(),
            unlocks: Vec::new(),
            lock_answer: Ok(()),
            tree_answer: clean_preflight().tree,
            hold_tree: false,
            trees: Vec::new(),
            hold_lock: false,
            held_locks: Vec::new(),
            notifications: Vec::new(),
            cancels: Vec::new(),
            issued: Vec::new(),
        }
    }

    pub fn view(&self) -> ViewModel {
        self.core.view()
    }

    /// Sends an event and keeps what it asked for.
    pub fn send(&mut self, event: Event) {
        let effects = self.core.process_event(event);
        self.absorb(effects);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per effect of the core: the harness keeps every kind of request"
    )]
    fn absorb(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Render(_) => {}
                Effect::Inspect(r) => {
                    self.issued.push(r.operation.id);
                    self.inspects.push(r);
                }
                Effect::Inventory(r) => {
                    self.issued.push(r.operation.id);
                    self.inventory.push(r);
                }
                Effect::Probe(r) => {
                    self.issued.push(r.operation.id);
                    self.probes.push(r);
                }
                Effect::Evaluate(r) => {
                    self.issued.push(r.operation.id);
                    self.evals.push(r);
                }
                Effect::Alerts(r) => {
                    self.issued.push(r.operation.id);
                    self.alerts.push(r);
                }
                Effect::Prometheus(r) => {
                    self.issued.push(r.operation.id);
                    self.prometheus.push(r);
                }
                Effect::ForgeHead(r) => {
                    self.issued.push(r.operation.id);
                    self.forge_heads.push(r);
                }
                Effect::ForgeStatus(r) => {
                    self.issued.push(r.operation.id);
                    self.forge_statuses.push(r);
                }
                Effect::Behind(r) => {
                    self.issued.push(r.operation.id);
                    self.behinds.push(r);
                }
                Effect::Files(r) => {
                    self.issued.push(r.operation.id);
                    self.files.push(r);
                }
                Effect::Runners(r) => {
                    self.issued.push(r.operation.id);
                    self.runner_requests.push(r);
                }
                Effect::CacheLookup(r) => {
                    self.issued.push(r.operation.id);
                    self.caches.push(r);
                }
                Effect::ResolveAddresses(r) => {
                    self.issued.push(r.operation.id);
                    self.resolves.push(r);
                }
                Effect::Inputs(r) => {
                    self.issued.push(r.operation.id);
                    self.inputs.push(r);
                }
                Effect::UnitJournal(r) => {
                    self.issued.push(r.operation.id);
                    self.unit_journals.push(r);
                }
                Effect::Journal(r) => {
                    self.issued.push(r.operation.id);
                    self.journals.push(r);
                }
                Effect::Timeline(r) => {
                    self.issued.push(r.operation.id);
                    self.timelines.push(r);
                }
                Effect::Baseline(r) => {
                    self.issued.push(r.operation.id);
                    self.baselines.push(r);
                }
                Effect::Watch(r) => {
                    self.issued.push(r.operation.id);
                    self.watches.push(r);
                }
                Effect::Generations(r) => {
                    self.issued.push(r.operation.id);
                    self.generations.push(r);
                }
                Effect::Deployed(r) => self.made.push(r.operation),
                Effect::Vars(r) => {
                    self.issued.push(r.operation.id);
                    self.vars.push(r);
                }
                Effect::DeployedClosure(r) => {
                    self.issued.push(r.operation.id);
                    self.deployed.push(r);
                }
                Effect::PendingClosure(r) => {
                    self.issued.push(r.operation.id);
                    self.pending_closures.push(r);
                }
                Effect::Preflight(r) => {
                    self.issued.push(r.operation.id);
                    self.preflights.push(r);
                }
                Effect::Access(r) => {
                    self.issued.push(r.operation.id);
                    self.accesses.push(r);
                }
                Effect::RunAction(r) => {
                    self.issued.push(r.operation.id);
                    self.issued_actions.push(r.operation.id);
                    self.actions.push(r);
                }
                Effect::LoadFreezes(mut r) => {
                    self.issued.push(r.operation.id);
                    if self.hold_freeze_loads {
                        self.loads.push(r);
                    } else {
                        let answer = self.freeze_file.clone();
                        let more = self
                            .core
                            .resolve(&mut r, answer)
                            .expect("the request resolves");
                        self.absorb(more);
                    }
                }
                Effect::SaveFreeze(r) => {
                    self.issued.push(r.operation.id);
                    self.freezes.push(r);
                }
                Effect::OpenShell(r) => {
                    self.issued.push(r.operation.id);
                    self.shells.push(r);
                }
                Effect::Kube(r) => {
                    self.issued.push(r.operation.id);
                    self.kubes.push(r);
                }
                Effect::Await(r) => {
                    self.issued.push(r.operation.id);
                    self.awaits.push(r);
                }
                Effect::Log(r) => self.logs.push(r.operation),
                Effect::FleetLock(mut r) => {
                    self.issued.push(r.operation.id);
                    self.lock_requests.push(r.operation.clone());
                    if self.hold_lock {
                        self.held_locks.push(r);
                    } else {
                        let answer = self.lock_answer.clone();
                        let more = self
                            .core
                            .resolve(&mut r, answer)
                            .expect("the request resolves");
                        self.absorb(more);
                    }
                }
                Effect::FleetUnlock(r) => self.unlocks.push(r.operation.id),
                Effect::Tree(mut r) => {
                    self.issued.push(r.operation.id);
                    if self.hold_tree {
                        self.trees.push(r);
                    } else {
                        let answer = self.tree_answer.clone();
                        let more = self
                            .core
                            .resolve(&mut r, answer)
                            .expect("the request resolves");
                        self.absorb(more);
                    }
                }
                Effect::Cancel(r) => self.cancels.push(r.operation.id),
                Effect::Notify(r) => self.notifications.push(r.operation),
            }
        }
    }

    /// Resolves `request` and keeps what that asked for.
    pub fn resolve<Op: Operation>(&mut self, request: &mut Request<Op>, output: Op::Output) {
        let effects = self
            .core
            .resolve(request, output)
            .expect("the request resolves");
        self.absorb(effects);
    }

    /// Drops every queued request the core has cancelled, as a real shell does on `Cancel`.
    pub fn drop_cancelled(&mut self) {
        let cancelled = self.cancels.clone();
        let live = |id: &RequestId| !cancelled.contains(id);
        self.inventory.retain(|r| live(&r.operation.id));
        self.probes.retain(|r| live(&r.operation.id));
        self.evals.retain(|r| live(&r.operation.id));
        self.prometheus.retain(|r| live(&r.operation.id));
        self.alerts.retain(|r| live(&r.operation.id));
        self.forge_heads.retain(|r| live(&r.operation.id));
        self.forge_statuses.retain(|r| live(&r.operation.id));
        self.caches.retain(|r| live(&r.operation.id));
        self.resolves.retain(|r| live(&r.operation.id));
        self.deployed.retain(|r| live(&r.operation.id));
        self.pending_closures.retain(|r| live(&r.operation.id));
        self.preflights.retain(|r| live(&r.operation.id));
        self.accesses.retain(|r| live(&r.operation.id));
    }

    /// The number of requests of every kind not yet taken by the test.
    pub const fn waiting(&self) -> usize {
        self.inventory.len()
            + self.probes.len()
            + self.evals.len()
            + self.prometheus.len()
            + self.alerts.len()
            + self.forge_heads.len()
            + self.forge_statuses.len()
            + self.caches.len()
            + self.resolves.len()
            + self.deployed.len()
            + self.pending_closures.len()
    }

    /// Start, and answer the machine list with `json`.
    pub fn start_with(&mut self, config: Config, json: &str) {
        self.send(Event::Start(config));
        let mut list = self.take_inventory();
        self.resolve(&mut list, Ok(inventory(json)));
    }

    pub fn take_inventory(&mut self) -> Request<InventoryRequest> {
        assert_eq!(self.inventory.len(), 1, "one inventory request outstanding");
        self.inventory.remove(0)
    }

    pub fn take_probe(&mut self, machine: &str) -> Request<ProbeRequest> {
        let i = self
            .probes
            .iter()
            .position(|r| r.operation.machine == machine)
            .unwrap_or_else(|| panic!("no probe request for {machine}"));
        self.probes.remove(i)
    }

    pub fn take_eval(&mut self) -> Request<EvalRequest> {
        assert_eq!(self.evals.len(), 1, "one evaluation request outstanding");
        self.evals.remove(0)
    }

    pub fn take_prometheus(&mut self) -> Request<PrometheusRequest> {
        assert_eq!(
            self.prometheus.len(),
            1,
            "one Prometheus request outstanding"
        );
        self.prometheus.remove(0)
    }

    pub fn take_alerts(&mut self) -> Request<AlertsRequest> {
        assert_eq!(self.alerts.len(), 1, "one Alertmanager request outstanding");
        self.alerts.remove(0)
    }

    pub fn take_forge_head(&mut self) -> Request<ForgeHeadRequest> {
        assert_eq!(self.forge_heads.len(), 1, "one head request outstanding");
        self.forge_heads.remove(0)
    }

    pub fn take_forge_status(&mut self) -> Request<ForgeStatusRequest> {
        assert_eq!(
            self.forge_statuses.len(),
            1,
            "one status request outstanding"
        );
        self.forge_statuses.remove(0)
    }

    pub fn take_runners(&mut self, forge: usize) -> Request<RunnersRequest> {
        let i = self
            .runner_requests
            .iter()
            .position(|r| r.operation.forge == forge)
            .unwrap_or_else(|| panic!("no runners request for forge {forge}"));
        self.runner_requests.remove(i)
    }

    pub fn take_cache(&mut self, machine: &str) -> Request<CacheRequest> {
        let i = self
            .caches
            .iter()
            .position(|r| r.operation.machine == machine)
            .unwrap_or_else(|| panic!("no cache request for {machine}"));
        self.caches.remove(i)
    }

    pub fn take_deployed(&mut self, machine: &str) -> Request<DeployedClosureRequest> {
        let i = self
            .deployed
            .iter()
            .position(|r| r.operation.machine == machine)
            .unwrap_or_else(|| panic!("no deployed-closure request for {machine}"));
        self.deployed.remove(i)
    }

    pub fn take_pending(&mut self, machine: &str) -> Request<PendingClosureRequest> {
        let i = self
            .pending_closures
            .iter()
            .position(|r| r.operation.machine == machine)
            .unwrap_or_else(|| panic!("no pending-closure request for {machine}"));
        self.pending_closures.remove(i)
    }

    /// Answers `machine`'s probe.
    pub fn probe(&mut self, machine: &str, outcome: ProbeOutcome) {
        let mut r = self.take_probe(machine);
        self.resolve(&mut r, outcome);
    }

    /// Answers `machine`'s count of commits behind.
    pub fn resolve_behind(&mut self, machine: &str, answer: auspex_core::BehindAnswer) {
        let i = self
            .behinds
            .iter()
            .position(|r| r.operation.machine == machine)
            .unwrap_or_else(|| panic!("no count asked for {machine}"));
        let mut r = self.behinds.remove(i);
        self.resolve(&mut r, answer);
    }

    /// Sends one item of the evaluation stream (which stays outstanding).
    pub fn eval_item(
        &mut self,
        eval: &mut Request<EvalRequest>,
        machine: &str,
        outcome: EvalOutcome,
    ) {
        self.resolve(
            eval,
            EvalAnswer::Machine {
                machine: machine.to_owned(),
                outcome,
            },
        );
    }

    /// The report row for `machine`.
    pub fn row(&self, machine: &str) -> MachineReport {
        self.view()
            .report
            .machines
            .into_iter()
            .find(|m| m.name == machine)
            .unwrap_or_else(|| panic!("no row for {machine}"))
    }
}

impl Shell {
    /// The one action request outstanding.
    pub fn take_action(&mut self) -> Request<ActionRequest> {
        assert_eq!(self.actions.len(), 1, "one action request outstanding");
        self.actions.remove(0)
    }

    pub fn take_preflight(&mut self) -> Request<PreflightRequest> {
        assert_eq!(
            self.preflights.len(),
            1,
            "one pre-update check request outstanding"
        );
        self.preflights.remove(0)
    }
}

/// [`full_config`] that may enter act mode, on a machine whose system is `x86_64-linux`.
pub fn act_config() -> Config {
    Config {
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        ..full_config()
    }
}

/// The commit [`clean_preflight`]'s tree stands on.
pub const HEAD_A: &str = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
/// Another commit.
pub const HEAD_B: &str = "ffeeddccbbaa99887766554433221100ffeeddcc";
/// A digest of some uncommitted changes, and of others.
pub const DIGEST_A: &str = "9f8e7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c5b4a39281706f5e4d3c2b1a0";
pub const DIGEST_B: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// What the shell finds when the fleet repository is clean and pushed and the closure is
/// 2 GiB: nothing for the checks to say about either (the probe of [`observed`] reports no
/// `/nix/store` disk, so the disk check, which needs it, says it is unknown).
pub fn clean_preflight() -> auspex_core::PreflightAnswer {
    auspex_core::PreflightAnswer {
        tree: Ok(auspex_domain::preflight::TreeState {
            changed_files: 0,
            upstream: auspex_domain::preflight::Upstream::Tracking {
                name: "origin/main".to_owned(),
                ahead: 0,
                behind: 0,
            },
            head: Some(HEAD_A.to_owned()),
            edits: auspex_domain::preflight::Edits::None,
        }),
        closure: sized(2 << 30),
        present: None,
    }
}

/// A pending closure of one path of `bytes`: what the checks size.
#[expect(
    clippy::unnecessary_wraps,
    reason = "fills the Result field of PreflightAnswer"
)]
pub fn sized(bytes: u64) -> Result<Vec<(StorePath, u64)>, String> {
    Ok(vec![(
        StorePath::new(path('s', "closure-payload")).unwrap(),
        bytes,
    )])
}
impl Shell {
    /// The one freeze or unfreeze save outstanding.
    pub fn take_freeze(&mut self) -> Request<SaveFreezeRequest> {
        assert_eq!(self.freezes.len(), 1, "one freeze save outstanding");
        self.freezes.remove(0)
    }
}
