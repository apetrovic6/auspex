//! What answers each effect: the real adapters in `auspex-effects`, or the `--demo` script.
//!
//! `crate::shell::Shell::fulfil` decides *that* an effect is answered and carries the
//! request; this module decides *how*. Every method returns the operation's output, or
//! `Err(Cancelled)` when its token fired.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use auspex_core::effects::{
    AccessRequest, ActionKind, ActionRequest, AlertsAnswer, AwaitAnswer, AwaitRequest,
    BehindRequest, CacheRequest, ClosureAnswer, DeployedClosureRequest, EvalRequest, FilesRequest,
    ForgeHeadAnswer, ForgeHeadRequest, ForgeStatusAnswer, ForgeStatusRequest, GenerationsAnswer,
    GenerationsRequest, InputsAnswer, InputsRead, InputsRequest, InventoryAnswer, InventoryRequest,
    JournalAnswer, JournalRequest, KubeAnswer, KubeOp, KubeReply, KubeRequest,
    PendingClosureRequest, PreflightAnswer, PreflightRequest, ProbeRequest, PrometheusAnswer,
    PrometheusRequest, ResolveRequest, RunnersRequest, ShellRequest, TreeRequest,
    UnitJournalAnswer, UnitJournalRequest, VarsAnswer, VarsRequest,
};
use auspex_domain::behind::{BehindAnswer, BehindUnknown};
use auspex_domain::files::{FilesAnswer, FilesUnknown};
use auspex_domain::fleet::{ConnectTimeout, Target, is_plain_name};
use auspex_domain::observe::{ProbeOutcome, StorePath};
use auspex_domain::preflight::TreeState;
use auspex_domain::rollback::Layout;
use auspex_domain::runners::{ForgeAnswer, Scope};
use auspex_domain::status::NarCache;
use auspex_domain::text::sanitized_tail;
use auspex_domain::vars::join;
use auspex_effects::access::{self, AccessAnswer, AccessParams};
use auspex_effects::cache::{self, CacheParams, GitParams};
use auspex_effects::clan::{self, ClanLine, ClanLocator, ClanRun, ResolveParams, RunParams};
use auspex_effects::closure::{self, PendingParams};
use auspex_effects::dryrun::{self, DryRunParams};
use auspex_effects::files::{self, FilesParams, Session};
use auspex_effects::forge::{self, Token};
use auspex_effects::http::HttpClient;
use auspex_effects::kube::{self, KubeParams};
use auspex_effects::nix::{self, EvalItem, EvalMachine, EvalParams, FlakeRef};
use auspex_effects::reboot::{self, RebootEnd, RebootWait};
use auspex_effects::rollback::{self, RollbackEnd};
use auspex_effects::ssh::{self, ControlDir, ProbeParams};
use auspex_effects::{
    CancellationToken, Cancelled, act, alertmanager, behind, dns, history, inputs, journal,
    narinfo, preflight, prometheus, runners as forge_runners, vars,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::config::{FlakeSource, Settings};
use crate::demo::Demo;
use crate::output::Stream;

/// How long the local closure size of a finished deploy may take.
const CLOSURE_SIZE_TIMEOUT: Duration = Duration::from_secs(10);

/// The Prometheus `instance` label a machine has when the config names none.
#[must_use]
pub fn default_instance(machine: &str) -> String {
    format!("{machine}:9100")
}

/// What to ask Prometheus for, keyed by the label to query, valued by the label the core
/// asked with.
///
/// The core asks under the label the config names (`prometheus_instance`) or, when it names
/// none, under the machine's own name (`PrometheusConfig::instance_for`). The default label
/// is `<name>:9100`, so a label the config does not name is queried as that.
#[must_use]
pub fn prometheus_queries(
    asked: &[String],
    explicit: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    asked
        .iter()
        .map(|label| {
            let query = if explicit.contains(label) {
                label.clone()
            } else {
                default_instance(label)
            };
            (query, label.clone())
        })
        .collect()
}

/// Prometheus's answer, keyed back by the labels the core asked with.
#[must_use]
pub fn rekey<T>(
    answer: BTreeMap<String, T>,
    queries: &BTreeMap<String, String>,
) -> BTreeMap<String, T> {
    answer
        .into_iter()
        .filter_map(|(query, v)| queries.get(&query).map(|l| (l.clone(), v)))
        .collect()
}

/// How long reading `flake.lock` may take: one local file.
const INPUTS_TIMEOUT: Duration = Duration::from_secs(10);

/// The adapters or the demo.
#[expect(
    clippy::large_enum_variant,
    reason = "one `Backend` is made per run; boxing the demo's script would change every test that \
              builds one, to save a move that does not matter"
)]
pub enum Backend {
    /// `auspex-effects`.
    Real(Box<Real>),
    /// The `--demo` script: no I/O at all.
    Demo(Demo),
}

impl Backend {
    /// How long an ssh approval may take, as configured; the demo asks for none.
    #[must_use]
    pub const fn approval_deadline(&self) -> Duration {
        match self {
            Self::Real(r) => r.approval_deadline,
            Self::Demo(_) => Duration::ZERO,
        }
    }

    /// `Effect::Inventory`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn inventory(
        &self,
        op: &InventoryRequest,
        cancel: &CancellationToken,
    ) -> Result<InventoryAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.inventory(op, cancel).await,
            Self::Demo(d) => d.inventory(cancel).await,
        }
    }

    /// `Effect::Probe`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn probe(
        &self,
        op: &ProbeRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<ProbeOutcome, Cancelled> {
        match self {
            Self::Real(r) => r.probe(op, cancel, on_approval).await,
            Self::Demo(d) => d.probe(op, cancel).await,
        }
    }

    /// `Effect::Baseline` and each look of `Effect::Watch`: a probe over the ssh connection
    /// that is already there, `None` when there is none. It never asks for an approval.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn probe_if_connected(
        &self,
        op: &ProbeRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<ProbeOutcome>, Cancelled> {
        match self {
            Self::Real(r) => r.probe_if_connected(op, cancel).await,
            Self::Demo(d) => d.probe(op, cancel).await.map(Some),
        }
    }

    /// `Effect::Evaluate`: items go to `tx`, ending with `Finished` unless cancelled.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn evaluate(
        &self,
        op: &EvalRequest,
        cancel: &CancellationToken,
        tx: UnboundedSender<EvalItem>,
    ) -> Result<(), Cancelled> {
        match self {
            Self::Real(r) => r.evaluate(op, cancel, tx).await,
            Self::Demo(d) => d.evaluate(op, cancel, tx).await,
        }
    }

    /// `Effect::Prometheus`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn prometheus(
        &self,
        op: &PrometheusRequest,
        cancel: &CancellationToken,
    ) -> Result<PrometheusAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.prometheus(op, cancel).await,
            Self::Demo(d) => d.prometheus(op, cancel).await,
        }
    }

    /// `Effect::Alerts`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn alerts(&self, cancel: &CancellationToken) -> Result<AlertsAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.alerts(cancel).await,
            Self::Demo(d) => d.alerts(cancel).await,
        }
    }

    /// `Effect::ForgeHead`: `HEAD` of the fleet checkout, for the CI badge.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn forge_head(
        &self,
        op: &ForgeHeadRequest,
        cancel: &CancellationToken,
    ) -> Result<ForgeHeadAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.forge_head(op, cancel).await,
            // The demo configures no forge, so the core never asks; if it did, say so.
            Self::Demo(_) => Ok(Err("the demo has no forge".to_owned())),
        }
    }

    /// `Effect::Behind`: how far behind `HEAD` a deployed commit is.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn commits_behind(
        &self,
        op: &BehindRequest,
        cancel: &CancellationToken,
    ) -> Result<BehindAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.commits_behind(op, cancel).await,
            Self::Demo(d) => d.commits_behind(op, cancel).await,
        }
    }

    /// `Effect::Files`: how many of the commits a machine is behind touch its files.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn commits_touching_files(
        &self,
        op: &FilesRequest,
        cancel: &CancellationToken,
    ) -> Result<FilesAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.commits_touching_files(op, cancel).await,
            Self::Demo(d) => d.commits_touching_files(op, cancel).await,
        }
    }

    /// `Effect::ForgeStatus`: the forge's combined status of that commit.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn forge_status(
        &self,
        op: &ForgeStatusRequest,
        cancel: &CancellationToken,
    ) -> Result<ForgeStatusAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.forge_status(op, cancel).await,
            Self::Demo(_) => Ok(Err("the demo has no forge".to_owned())),
        }
    }

    /// `Effect::Runners`: one forge entry's runners and queue.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn runners(
        &self,
        op: &RunnersRequest,
        cancel: &CancellationToken,
    ) -> Result<ForgeAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.runners(op, cancel).await,
            // The demo configures no forge, so the core never asks; if it did, say so.
            Self::Demo(_) => Ok(forge_failure("the demo has no forge")),
        }
    }

    /// `Effect::CacheLookup`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn cache_lookup(
        &self,
        op: &CacheRequest,
        cancel: &CancellationToken,
    ) -> Result<NarCache, Cancelled> {
        match self {
            Self::Real(r) => r.cache_lookup(op, cancel).await,
            Self::Demo(d) => d.cache_lookup(op, cancel).await,
        }
    }

    /// `Effect::ResolveAddresses`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn resolve(
        &self,
        op: &ResolveRequest,
        cancel: &CancellationToken,
    ) -> Result<BTreeMap<String, Vec<std::net::IpAddr>>, Cancelled> {
        match self {
            Self::Real(r) => r.resolve(op, cancel).await,
            Self::Demo(d) => d.resolve(op, cancel).await,
        }
    }

    /// `Effect::DeployedClosure`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn deployed_closure(
        &self,
        op: &DeployedClosureRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<ClosureAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.deployed_closure(op, cancel, on_approval).await,
            Self::Demo(d) => d.deployed_closure(op, cancel).await,
        }
    }

    /// `Effect::PendingClosure`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn pending_closure(
        &self,
        op: &PendingClosureRequest,
        cancel: &CancellationToken,
    ) -> Result<ClosureAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.pending_closure(op, cancel).await,
            Self::Demo(d) => d.pending_closure(op, cancel).await,
        }
    }

    /// `Effect::Vars`: a machine's generators and their status.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn vars(
        &self,
        op: &VarsRequest,
        cancel: &CancellationToken,
    ) -> Result<VarsAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.vars(op, cancel).await,
            Self::Demo(d) => d.vars(op, cancel).await,
        }
    }

    /// `Effect::Access`: the access options at the deployed commit and as the fleet is now.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn access(
        &self,
        op: &AccessRequest,
        cancel: &CancellationToken,
    ) -> Result<AccessAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.access(op, cancel).await,
            Self::Demo(d) => d.access(op, cancel).await,
        }
    }

    /// `Effect::Inputs`: the fleet flake's inputs.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn inputs(
        &self,
        op: &InputsRequest,
        cancel: &CancellationToken,
    ) -> Result<InputsAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.inputs(op, cancel).await,
            Self::Demo(d) => d.inputs(cancel).await,
        }
    }

    /// `Effect::UnitJournal`: one machine's part of `:journal`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn unit_journal(
        &self,
        op: &UnitJournalRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<UnitJournalAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.unit_journal(op, cancel, on_approval).await,
            Self::Demo(d) => d.unit_journal(op, cancel).await,
        }
    }

    /// `Effect::Journal`: a failed unit's journal.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn journal(
        &self,
        op: &JournalRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<JournalAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.journal(op, cancel, on_approval).await,
            Self::Demo(d) => d.journal(op, cancel).await,
        }
    }

    /// `Effect::Generations`: the machine's system generations.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn generations(
        &self,
        op: &GenerationsRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<GenerationsAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.generations(op, cancel, on_approval).await,
            Self::Demo(d) => d.generations(op, cancel).await,
        }
    }

    /// The closure size of a system that is in this store, or `None`. The demo runs nothing.
    pub async fn closure_bytes(&self, path: &StorePath, cancel: &CancellationToken) -> Option<u64> {
        match self {
            Self::Real(r) => {
                history::local_closure_bytes(&r.nix, path, CLOSURE_SIZE_TIMEOUT, cancel).await
            }
            Self::Demo(_) => None,
        }
    }

    /// `Effect::Preflight`: the checks before an update that need the world. The tree check
    /// and the closure size run together, each bounded by `op.timeout_seconds`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn preflight(
        &self,
        op: &PreflightRequest,
        cancel: &CancellationToken,
    ) -> Result<PreflightAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.preflight(op, cancel).await,
            Self::Demo(d) => d.preflight(op, cancel).await,
        }
    }

    /// `Effect::Inspect`: the config inspector's evaluator, until `jobs` is closed or `cancel`
    /// fires.
    pub async fn inspect_session(
        &self,
        jobs: tokio::sync::mpsc::UnboundedReceiver<auspex_effects::inspect::Job>,
        cancel: CancellationToken,
    ) {
        match self {
            Self::Real(r) => r.inspect_session(jobs, cancel).await,
            Self::Demo(d) => match &d.inspect_with {
                Some(params) => {
                    auspex_effects::inspect::session(params.clone(), jobs, cancel).await;
                }
                None => crate::demo_inspect::session(jobs, cancel).await,
            },
        }
    }

    /// `Effect::Tree`: the state of the fleet repository, for the plan of an update of all.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn tree(
        &self,
        op: &TreeRequest,
        cancel: &CancellationToken,
    ) -> Result<Result<TreeState, String>, Cancelled> {
        match self {
            Self::Real(r) => r.tree(op, cancel).await,
            Self::Demo(d) => d.tree(op, cancel).await,
        }
    }

    /// The `kubectl` and kubeconfig this run talks to the cluster with, when it has any: what the
    /// shell's record of cordoned nodes needs to uncordon one at exit.
    #[must_use]
    pub fn kubectl_target(&self) -> Option<(OsString, PathBuf)> {
        match self {
            Self::Real(r) => r.kubectl_target(),
            Self::Demo(d) => d.real_actions.as_ref().and_then(|r| r.kubectl_target()),
        }
    }

    /// `Effect::RunAction`: the process's lines go to `sink` as they are printed; the result is
    /// how it ended, or why it could not be started or was refused.
    ///
    /// `starting` is called once, right before an update's `clan` is spawned, and not at all when
    /// it never is: from then on the machine may be changed.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired: the process group has been killed and reaped.
    pub async fn run_action(
        &self,
        op: &ActionRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
        starting: &(dyn Fn() + Sync),
    ) -> Result<Result<ClanRun, String>, Cancelled> {
        match self {
            Self::Real(r) => r.run_action(op, cancel, sink, starting).await,
            Self::Demo(d) => d.run_action(op, cancel, sink, starting).await,
        }
    }

    /// `Effect::RunAction` of a reboot: not a program of the fleet, so not [`Self::run_action`].
    /// `say` gets a line at each step.
    pub async fn reboot(
        &self,
        op: &ActionRequest,
        cancel: &CancellationToken,
        say: &(dyn Fn(&str) + Sync),
    ) -> RebootEnd {
        match self {
            Self::Real(r) => r.reboot(op, cancel, say).await,
            Self::Demo(d) => d.reboot(op, cancel, say).await,
        }
    }

    /// `Effect::RunAction` of a preview: build the pending system, copy it to the machine and
    /// run its dry run there. Progress and output go to `sink`; the dry run's lines are the
    /// answer, or why there is none.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired: every local child has been killed and reaped.
    pub async fn dry_run(
        &self,
        op: &ActionRequest,
        may_hold: &AtomicBool,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<Result<Vec<String>, String>, Cancelled> {
        match self {
            Self::Real(r) => r.dry_run(op, may_hold, cancel, sink).await,
            Self::Demo(d) => d.dry_run(op, may_hold, cancel, sink).await,
        }
    }

    /// `Effect::RunAction` of a rollback: a script of ours over ssh. `say` gets its lines.
    pub async fn rollback(
        &self,
        op: &ActionRequest,
        cancel: &CancellationToken,
        say: &(dyn Fn(Stream, &str) + Sync),
    ) -> RollbackEnd {
        match self {
            Self::Real(r) => r.rollback(op, cancel, say).await,
            Self::Demo(d) => d.rollback(op, cancel, say).await,
        }
    }

    /// `Effect::Kube`: one call to the cluster; a drain's output goes to `sink`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired: `kubectl` has been killed and reaped.
    pub async fn kube(
        &self,
        op: &KubeRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<KubeAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.kube(op, cancel, sink).await,
            Self::Demo(d) => d.kube(op, cancel, sink).await,
        }
    }

    /// `Effect::Await`: probe the updated machine (and read its node) every `op.poll_seconds` until it
    /// is healthy, or `op.timeout_seconds` has passed.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn await_healthy(
        &self,
        op: &AwaitRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<AwaitAnswer, Cancelled> {
        match self {
            Self::Real(r) => r.await_loop(op, cancel, sink, true).await,
            Self::Demo(d) => d.await_healthy(op, cancel, sink).await,
        }
    }

    /// The call that panics in a test, if the demo was given one.
    #[must_use]
    pub const fn fault(&self) -> Option<&crate::demo::Fault> {
        match self {
            Self::Demo(d) => d.fault.as_ref(),
            Self::Real(_) => None,
        }
    }

    /// `Effect::OpenShell`: the program and argv of the operator's own ssh session, or why there
    /// is none. Only says what to run (the TUI loop runs it, with the terminal): nothing here
    /// starts a process.
    ///
    /// # Errors
    ///
    /// The demo has no machines; the real backend's ssh cannot be found or has no control
    /// directory.
    pub fn shell_command(&self, op: &ShellRequest) -> Result<(PathBuf, Vec<String>), String> {
        match self {
            Self::Real(r) => r.shell_command(op),
            Self::Demo(_) => Err(
                "this is the demo: its machines are scripted, there is nothing to ssh to"
                    .to_owned(),
            ),
        }
    }
}

/// An absolute path to `name` on an absolute `PATH` entry, as `auspex-effects` would find
/// it, or `None`.
#[must_use]
pub fn on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Which `nix-eval-jobs` to run.
///
/// The one on `PATH` when it is there, so the system's own wins; otherwise the
/// absolute store path the package compiled in (`AUSPEX_NIX_EVAL_JOBS`, set in
/// `nix/auspex/package.nix`), the way `auspex-effects` finds `prlimit`. A dev build has no
/// compiled-in path and simply asks `PATH`.
#[must_use]
pub fn nix_eval_jobs() -> OsString {
    if on_path(nix::DEFAULT_NIX_EVAL_JOBS).is_some() {
        return OsString::from(nix::DEFAULT_NIX_EVAL_JOBS);
    }
    match option_env!("AUSPEX_NIX_EVAL_JOBS") {
        Some(p) if Path::new(p).is_absolute() => OsString::from(p),
        _ => OsString::from(nix::DEFAULT_NIX_EVAL_JOBS),
    }
}

/// A program, overridable by an undocumented environment variable. The overrides exist for
/// the end-to-end and signal tests (a fake `ssh`, `nix` or `nix-eval-jobs`); they are not
/// configuration, and the program must be an absolute path or a bare name either way
/// (`auspex-effects` refuses a relative one).
pub(crate) fn program(variable: &str, default: OsString) -> OsString {
    std::env::var_os(variable)
        .filter(|v| !v.is_empty())
        .unwrap_or(default)
}

/// What the CI badge needs of the shell: the forge's URL, and the token read at start (or why
/// it could not be). The token is a [`Token`]: it does not print.
struct ForgeAdapter {
    url: String,
    /// `Ok(None)`: no `forge.token_file`, ask anonymously. `Err`: the file was refused (group- or
    /// world-accessible, not yours, unreadable, not a token): no request is made, because
    /// asking anonymously instead would hide that the operator's token is not in use.
    token: Result<Option<Token>, String>,
}

/// Both reads of a forge entry failed, for the same reason.
fn forge_failure(why: &str) -> ForgeAnswer {
    ForgeAnswer {
        runners: Err(why.to_owned()),
        queued: Err(why.to_owned()),
    }
}

/// How long the vars tab waits for `clan vars check`: it evaluates the machine, uncached.
pub const VARS_CHECK_TIMEOUT: Duration = Duration::from_secs(600);

/// One `[[runners.forge]]` entry as the adapter needs it: where, whose runners, and the token
/// read at start (or why it could not be: then no request is made, as for the CI badge).
struct RunnerAdapter {
    url: String,
    scope: Scope,
    token: Result<Option<Token>, String>,
}

/// The real adapters, with everything they need from the config.
pub struct Real {
    ssh: OsString,
    nix: OsString,
    nix_store: OsString,
    nix_eval_jobs: OsString,
    nix_instantiate: OsString,
    git: OsString,
    control_dir: Result<ControlDir, String>,
    connect_timeout: ConnectTimeout,
    control_persist: u64,
    approval_deadline: Duration,
    probe_deadline: Duration,
    /// Where the rollback script looks on the machine.
    layout: Layout,
    eval_timeout: Duration,
    workers: u32,
    max_memory_mib: u32,
    http: Result<HttpClient, String>,
    http_timeout: Duration,
    dns_timeout: Duration,
    prometheus_url: Option<String>,
    /// The labels the config names; any other label the core asks for is a machine name
    /// and is looked up as `<name>:9100`.
    explicit_instances: BTreeSet<String>,
    alertmanager_url: Option<String>,
    cache_url: Option<String>,
    /// The CI badge's forge, when `[forge]` is configured.
    forge: Option<ForgeAdapter>,
    /// The runners view's forges, in config order (a request names one by its index).
    runner_forges: Vec<RunnerAdapter>,
    /// `[runners] unit_glob`, when `[runners]` is configured: the probe lists the units it matches.
    runner_glob: Option<String>,
    cache_dir: Option<PathBuf>,
    flake_source: FlakeSource,
    /// Where a preview reads the system it built: `/`, but for [`Self::with_preview`].
    store_root: PathBuf,
    /// Which `clan` each fleet pins, found once and kept for the run.
    clan: ClanLocator,
    /// What the listings of machines' files remember for this run.
    files_session: Session,
    /// An explicit path to `clan`, set only by [`Self::for_actions`] (the tests' fake): wins over
    /// resolution. A real run always resolves the fleet's pinned `clan` from its lock.
    clan_path: Option<PathBuf>,
    /// `kubectl`, and the kubeconfig it is given (or why there is none): what `U` asks the
    /// cluster with.
    kubectl: OsString,
    kubeconfig: Result<PathBuf, String>,
    /// How long one short `kubectl` call may take, when not [`KubeParams`]'s 30 s: set only by
    /// [`Self::with_kube_timeout`], for tests.
    kube_timeout: Option<Duration>,
    /// How long the vars tab's `clan vars check` may take.
    vars_timeout: Duration,
}

impl std::fmt::Debug for Real {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Real").finish_non_exhaustive()
    }
}

impl Real {
    /// The adapters configured from `settings`. Nothing is spawned here; the control
    /// directory is created and checked once.
    ///
    /// # Panics
    ///
    /// Never: `settings.timeouts.ssh_connect` was validated when the config was parsed, and
    /// the default is in range.
    #[must_use]
    pub fn new(settings: &Settings, flake_source: FlakeSource) -> Self {
        let t = settings.timeouts;
        let explicit_instances = settings
            .machines
            .values()
            .filter_map(|m| m.prometheus_instance.clone())
            .collect();
        Self {
            ssh: program("AUSPEX_SSH", OsString::from(ssh::DEFAULT_SSH)),
            nix: program("AUSPEX_NIX", OsString::from(nix::DEFAULT_NIX)),
            nix_store: program("AUSPEX_NIX_STORE", OsString::from(nix::DEFAULT_NIX_STORE)),
            nix_eval_jobs: program("AUSPEX_NIX_EVAL_JOBS", nix_eval_jobs()),
            nix_instantiate: program(
                "AUSPEX_NIX_INSTANTIATE",
                OsString::from(files::DEFAULT_NIX_INSTANTIATE),
            ),
            git: program("AUSPEX_GIT", OsString::from(cache::DEFAULT_GIT)),
            control_dir: ControlDir::prepare(&ControlDir::default_path()).map_err(|e| e.0),
            connect_timeout: ConnectTimeout::new(t.ssh_connect).unwrap_or(ConnectTimeout::DEFAULT),
            control_persist: settings.ssh.control_persist,
            approval_deadline: Duration::from_secs(t.ssh_approval),
            probe_deadline: Duration::from_secs(t.probe),
            layout: Layout::product(),
            eval_timeout: Duration::from_secs(t.eval),
            workers: settings.eval.workers,
            max_memory_mib: settings.eval.max_memory_mb,
            http: HttpClient::new(),
            // One HTTP request is no slower than one probe should be.
            http_timeout: Duration::from_secs(t.probe.max(1)),
            dns_timeout: Duration::from_secs(t.ssh_connect.max(1)),
            prometheus_url: settings.prometheus.as_ref().map(|p| p.url.clone()),
            explicit_instances,
            alertmanager_url: settings.alertmanager_url.clone(),
            cache_url: settings.cache_url.clone(),
            // The token file is read here, once, at start.
            forge: settings.forge.as_ref().map(|f| ForgeAdapter {
                url: f.url.clone(),
                token: f
                    .token_file
                    .as_deref()
                    .map(forge::read_token_file)
                    .transpose(),
            }),
            runner_forges: settings.runners.as_ref().map_or_else(Vec::new, |r| {
                r.forges
                    .iter()
                    .map(|f| RunnerAdapter {
                        url: f.url.clone(),
                        scope: f.scope.clone(),
                        token: f
                            .token_file
                            .as_deref()
                            .map(forge::read_token_file)
                            .transpose(),
                    })
                    .collect()
            }),
            runner_glob: settings.runners.as_ref().map(|r| r.unit_glob.clone()),
            cache_dir: cache::default_dir(),
            flake_source,
            store_root: PathBuf::from("/"),
            clan: ClanLocator::new(),
            files_session: Session::default(),
            // Never from the environment: an inherited variable (a profile, a wrapper, a
            // leftover from debugging) would change which binary deploys. Only the tests'
            // constructor, `for_actions`, sets it.
            clan_path: None,
            kubectl: program("AUSPEX_KUBECTL", OsString::from(kube::DEFAULT_KUBECTL)),
            kubeconfig: crate::config::resolve_kubeconfig(settings.kubeconfig.as_deref()),
            kube_timeout: None,
            vars_timeout: VARS_CHECK_TIMEOUT,
        }
    }

    /// How the fleet's pinned `clan` is found for `u`: with the locator's own `nix` (from
    /// `PATH`), not this backend's, which `AUSPEX_NIX` or the tests' constructor may have set. The locator
    /// runs that program to build the clan that then deploys, so an inherited override (a profile,
    /// a wrapper, a leftover) must not be able to choose it.
    fn resolve_params(&self) -> ResolveParams<'_> {
        let mut resolve = ResolveParams::new();
        resolve.config_path = self.clan_path.as_deref();
        resolve
    }

    /// `s`: ssh as the operator would run it by hand, to the machine's target. The program is
    /// `AUSPEX_SSH` or `ssh` (the same one the probes use, so a test's fake serves both), and
    /// the argv is the domain's [`SshOperation::Interactive`](auspex_domain::fleet::SshOperation).
    /// No control directory means no way to name the probes' socket, so no login: the same
    /// refusal every probe shows, rather than a login that silently skips the master.
    fn shell_command(&self, op: &ShellRequest) -> Result<(PathBuf, Vec<String>), String> {
        let dir = self
            .control_dir
            .as_ref()
            .map_err(|why| format!("ssh cannot be used: {why}"))?;
        ssh::interactive_command(&self.ssh, &op.target, dir)
    }

    /// Adapters that can run actions and nothing else: for the shell's own tests, which run
    /// the real `u` and `b` against fake `clan` and `nix` programs over a scripted fleet
    /// ([`crate::demo::Demo::real_actions`]). No control directory is created and no other
    /// adapter has what it needs, so a request of any other kind answers with a failure.
    #[must_use]
    pub fn for_actions(nix: OsString, clan_path: Option<PathBuf>) -> Self {
        let off = || "this backend only runs actions".to_owned();
        Self {
            ssh: OsString::from(ssh::DEFAULT_SSH),
            nix,
            nix_store: OsString::from(nix::DEFAULT_NIX_STORE),
            nix_eval_jobs: OsString::from(nix::DEFAULT_NIX_EVAL_JOBS),
            nix_instantiate: OsString::from(files::DEFAULT_NIX_INSTANTIATE),
            git: OsString::from(cache::DEFAULT_GIT),
            control_dir: Err(off()),
            connect_timeout: ConnectTimeout::DEFAULT,
            control_persist: 60,
            approval_deadline: Duration::from_secs(60),
            probe_deadline: Duration::from_secs(30),
            layout: Layout::product(),
            eval_timeout: Duration::from_secs(60),
            workers: 1,
            max_memory_mib: 1024,
            http: Err(off()),
            http_timeout: Duration::from_secs(5),
            dns_timeout: Duration::from_secs(5),
            prometheus_url: None,
            explicit_instances: BTreeSet::new(),
            alertmanager_url: None,
            cache_url: None,
            forge: None,
            runner_forges: Vec::new(),
            runner_glob: None,
            cache_dir: None,
            flake_source: FlakeSource::Default,
            store_root: PathBuf::from("/"),
            clan: ClanLocator::new(),
            files_session: Session::default(),
            clan_path,
            kubectl: OsString::from(kube::DEFAULT_KUBECTL),
            kubeconfig: Err(off()),
            kube_timeout: None,
            vars_timeout: VARS_CHECK_TIMEOUT,
        }
    }

    /// These adapters with `git` and a binary cache URL as given: for the shell's own tests,
    /// which run the checks before an update against a fake `git` and a fake `nix`.
    #[must_use]
    pub fn with_git_and_cache(mut self, git: OsString, cache_url: Option<String>) -> Self {
        self.git = git;
        self.cache_url = cache_url;
        self
    }

    fn kubectl_target(&self) -> Option<(OsString, PathBuf)> {
        self.kubeconfig
            .as_ref()
            .ok()
            .map(|p| (self.kubectl.clone(), p.clone()))
    }

    /// These adapters with `ssh` and its control directory as given: for this crate's tests, which
    /// run a journal query or a reboot against a fake `ssh`. Nothing but a test calls this.
    #[must_use]
    pub fn with_ssh(mut self, ssh: OsString, control_dir: &std::path::Path) -> Self {
        self.ssh = ssh;
        self.control_dir = ControlDir::prepare(control_dir).map_err(|e| e.0);
        self
    }

    /// These adapters with the rollback script looking at `layout` instead of the machine's own
    /// directories: for the tests, which run it on this computer over a temporary root.
    #[must_use]
    pub fn with_layout(mut self, layout: Layout) -> Self {
        self.layout = layout;
        self
    }

    /// These adapters with `kubectl` and the kubeconfig as given: for the shell's own tests, which
    /// run `U` against a fake `kubectl`.
    #[must_use]
    pub fn with_kubectl(mut self, kubectl: OsString, kubeconfig: PathBuf) -> Self {
        self.kubectl = kubectl;
        self.kubeconfig = Ok(kubeconfig);
        self
    }

    /// These adapters with each short `kubectl` call allowed `timeout` instead of 30 s: for the
    /// shell's own tests, whose fake `kubectl` hangs on purpose and must not be cut off by the
    /// product's bound before the thing the test is about has happened (a loaded machine takes
    /// longer than 30 s over an exit). The default is unchanged; nothing but a test calls this.
    #[must_use]
    pub const fn with_kube_timeout(mut self, timeout: Duration) -> Self {
        self.kube_timeout = Some(timeout);
        self
    }

    /// These adapters able to preview and to ask a machine what it has: `ssh` and its control
    /// directory, and the store read under `store_root`. For tests with fake programs; nothing
    /// else calls it.
    ///
    /// # Errors
    ///
    /// The control directory cannot be prepared.
    pub fn with_preview(
        mut self,
        ssh: OsString,
        control_dir: &Path,
        store_root: PathBuf,
    ) -> Result<Self, String> {
        self.ssh = ssh;
        self.control_dir = Ok(ControlDir::prepare(control_dir).map_err(|e| e.0)?);
        self.store_root = store_root;
        Ok(self)
    }

    /// The vars tab's deadlines (the check's and the names'), shortened: for tests.
    #[must_use]
    pub const fn with_vars_timeout(mut self, timeout: Duration) -> Self {
        self.vars_timeout = timeout;
        self.eval_timeout = timeout;
        self
    }

    /// `Effect::Vars`: what `clan vars check` says about the machine, then the generators' names.
    /// One failing leaves the other; neither one's output is in a reason.
    pub(crate) async fn vars(
        &self,
        op: &VarsRequest,
        cancel: &CancellationToken,
    ) -> Result<VarsAnswer, Cancelled> {
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => return Ok(Err(self.fleet_error(&op.flake, &e.0))),
        };
        let resolve = self.resolve_params();
        let check = match self.clan.resolve(&resolve, &flake, cancel).await? {
            Ok(clan) => {
                vars::check(&clan.path, &flake, &op.machine, self.vars_timeout, cancel).await?
            }
            Err(e) => Err(sanitized_tail(&e.to_string(), 3).join(" ")),
        };
        let list = vars::names(
            &self.nix,
            &flake,
            &op.machine,
            op.class,
            self.eval_timeout,
            self.max_memory_mib,
            cancel,
        )
        .await?;
        Ok(Ok(join(check, list)))
    }

    /// What is wrong locally and will affect every request of a kind, said once at start
    /// rather than only on every row.
    #[must_use]
    pub fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if let Err(why) = &self.control_dir {
            notes.push(format!("ssh cannot be used, so every probe fails: {why}"));
        }
        if let Err(why) = &self.http
            && (self.prometheus_url.is_some()
                || self.alertmanager_url.is_some()
                || self.cache_url.is_some())
        {
            notes.push(format!(
                "no HTTP client, so Prometheus, Alertmanager and the cache badge are off: {why}"
            ));
        }
        if let Some(f) = &self.forge {
            if let Err(why) = &f.token {
                notes.push(format!(
                    "the CI badge is unknown, and no request is made: {why}"
                ));
            }
            if let Err(why) = &self.http {
                notes.push(format!("no HTTP client, so the CI badge is unknown: {why}"));
            }
        }
        for f in &self.runner_forges {
            if let Err(why) = &f.token {
                notes.push(format!(
                    "the runners of a forge are unknown, and no request is made: {why}"
                ));
            }
        }
        if !self.runner_forges.is_empty()
            && let Err(why) = &self.http
        {
            notes.push(format!(
                "no HTTP client, so the runners of every forge are unknown: {why}"
            ));
        }
        notes
    }

    fn fleet_error(&self, flake: &str, reason: &str) -> String {
        format!(
            "cannot read the fleet at {flake} (from {}): {reason}",
            self.flake_source.describe()
        )
    }

    async fn inventory(
        &self,
        op: &InventoryRequest,
        cancel: &CancellationToken,
    ) -> Result<InventoryAnswer, Cancelled> {
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => return Ok(Err(self.fleet_error(&op.flake, &e.0))),
        };
        // The machine list is one evaluation of the flake: the same budget as the rest.
        let answer = nix::inventory(&self.nix, &flake, self.eval_timeout, cancel).await?;
        Ok(answer.map_err(|reason| self.fleet_error(&op.flake, &reason)))
    }

    async fn probe(
        &self,
        op: &ProbeRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<ProbeOutcome, Cancelled> {
        let control_dir = match &self.control_dir {
            Ok(d) => d,
            Err(why) => {
                return Ok(ProbeOutcome::Unreachable {
                    reason: format!("cannot probe: {why}"),
                });
            }
        };
        let mut params = ProbeParams::new(control_dir);
        params.ssh_program = &self.ssh;
        params.connect_timeout = self.connect_timeout;
        params.control_persist = self.control_persist;
        params.approval_deadline = self.approval_deadline;
        params.on_approval = Some(on_approval);
        params.deadline = self.probe_deadline;
        params.runner_glob = self.runner_glob.as_deref();
        ssh::probe(&op.target, op.class, &params, cancel).await
    }

    async fn inspect_session(
        &self,
        jobs: tokio::sync::mpsc::UnboundedReceiver<auspex_effects::inspect::Job>,
        cancel: CancellationToken,
    ) {
        let params = auspex_effects::inspect::Params {
            program: self.nix.clone(),
            git: self.git.clone(),
            timeout: self.eval_timeout,
            max_memory_mib: self.max_memory_mib,
        };
        auspex_effects::inspect::session(params, jobs, cancel).await;
    }

    async fn probe_if_connected(
        &self,
        op: &ProbeRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<ProbeOutcome>, Cancelled> {
        let Ok(control_dir) = &self.control_dir else {
            return Ok(None);
        };
        let mut params = ProbeParams::new(control_dir);
        params.ssh_program = &self.ssh;
        params.connect_timeout = self.connect_timeout;
        params.control_persist = self.control_persist;
        params.deadline = self.probe_deadline;
        ssh::probe_if_connected(&op.target, op.class, &params, cancel).await
    }

    async fn evaluate(
        &self,
        op: &EvalRequest,
        cancel: &CancellationToken,
        tx: UnboundedSender<EvalItem>,
    ) -> Result<(), Cancelled> {
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => {
                let _ = tx.send(EvalItem::Finished {
                    error: Some(self.fleet_error(&op.flake, &e.0)),
                });
                return Ok(());
            }
        };
        let machines: Vec<EvalMachine> = op
            .machines
            .iter()
            .map(|m| EvalMachine {
                name: m.name.clone(),
                class: m.class,
            })
            .collect();
        let mut eval = EvalParams::new();
        eval.program = &self.nix_eval_jobs;
        eval.workers = self.workers;
        eval.max_memory_mib = self.max_memory_mib;
        eval.timeout = self.eval_timeout;
        let mut git = GitParams::new();
        git.program = &self.git;
        let cache = CacheParams {
            cache_dir: self.cache_dir.as_deref(),
            flake_dir: Path::new(&op.flake),
            git,
        };
        cache::evaluate_cached(&flake, &machines, &eval, &cache, cancel, tx).await
    }

    async fn prometheus(
        &self,
        op: &PrometheusRequest,
        cancel: &CancellationToken,
    ) -> Result<PrometheusAnswer, Cancelled> {
        let Some(url) = &self.prometheus_url else {
            return Ok(Err("prometheus is not configured".to_owned()));
        };
        let client = match &self.http {
            Ok(c) => c,
            Err(why) => return Ok(Err(why.clone())),
        };
        let asked = prometheus_queries(&op.instances, &self.explicit_instances);
        let wanted: BTreeSet<String> = asked.keys().cloned().collect();
        let answer = prometheus::query(
            client,
            url,
            &wanted,
            &SystemTime::now,
            self.http_timeout,
            cancel,
        )
        .await?;
        Ok(answer.map(|samples| rekey(samples, &asked)))
    }

    async fn alerts(&self, cancel: &CancellationToken) -> Result<AlertsAnswer, Cancelled> {
        let Some(url) = &self.alertmanager_url else {
            return Ok(Err("alertmanager is not configured".to_owned()));
        };
        let client = match &self.http {
            Ok(c) => c,
            Err(why) => return Ok(Err(why.clone())),
        };
        alertmanager::query(client, url, self.http_timeout, cancel).await
    }

    /// `Effect::ForgeHead` with the real `git`, each command bounded by the HTTP timeout.
    async fn forge_head(
        &self,
        op: &ForgeHeadRequest,
        cancel: &CancellationToken,
    ) -> Result<ForgeHeadAnswer, Cancelled> {
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => return Ok(Err(self.fleet_error(&op.flake, &e.0))),
        };
        let mut git = GitParams::new();
        git.program = &self.git;
        git.timeout = self.http_timeout;
        let token = self
            .forge
            .as_ref()
            .and_then(|f| f.token.as_ref().ok())
            .and_then(Option::as_ref);
        forge::head(&git, &flake, op.want_origin, token, cancel).await
    }

    /// `Effect::Behind` with the real `git`, the whole look bounded as one `HEAD` read is.
    async fn commits_behind(
        &self,
        op: &BehindRequest,
        cancel: &CancellationToken,
    ) -> Result<BehindAnswer, Cancelled> {
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => {
                let why = self.fleet_error(&op.flake, &e.0);
                return Ok(Err(BehindUnknown::Git(why)));
            }
        };
        let mut git = GitParams::new();
        git.program = &self.git;
        git.timeout = self.http_timeout;
        behind::commits_behind(&git, &flake, &op.commit, cancel).await
    }

    /// `Effect::Files`: the evaluation is bounded like the fleet's, each `git` command like a
    /// `HEAD` read.
    async fn commits_touching_files(
        &self,
        op: &FilesRequest,
        cancel: &CancellationToken,
    ) -> Result<FilesAnswer, Cancelled> {
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => {
                let why = self.fleet_error(&op.flake, &e.0);
                return Ok(Err(FilesUnknown::Git(why)));
            }
        };
        let mut params = FilesParams::new();
        params.program = &self.nix_instantiate;
        params.timeout = self.eval_timeout;
        params.git.program = &self.git;
        params.git.timeout = self.http_timeout;
        params.cache_dir = self.cache_dir.as_deref();
        params.max_memory_mib = self.max_memory_mib;
        params.session = Some(&self.files_session);
        let machine = EvalMachine {
            name: op.machine.clone(),
            class: op.class,
        };
        files::commits_touching_files(
            &params,
            &flake,
            &machine,
            (&op.commit, &op.head),
            op.evaluate,
            cancel,
        )
        .await
    }

    /// `Effect::Runners`: the runners and the queue of one forge entry, with its token.
    async fn runners(
        &self,
        op: &RunnersRequest,
        cancel: &CancellationToken,
    ) -> Result<ForgeAnswer, Cancelled> {
        let Some(f) = self.runner_forges.get(op.forge) else {
            return Ok(forge_failure("no such forge entry"));
        };
        let client = match &self.http {
            Ok(c) => c,
            Err(why) => return Ok(forge_failure(&format!("forge: {why}"))),
        };
        let token = match &f.token {
            Ok(t) => t.as_ref(),
            Err(why) => return Ok(forge_failure(why)),
        };
        forge_runners::list(client, &f.url, &f.scope, token, self.http_timeout, cancel).await
    }

    /// `Effect::ForgeStatus`: one request, with the token when there is one.
    async fn forge_status(
        &self,
        op: &ForgeStatusRequest,
        cancel: &CancellationToken,
    ) -> Result<ForgeStatusAnswer, Cancelled> {
        let Some(f) = &self.forge else {
            return Ok(Err("forge is not configured".to_owned()));
        };
        let client = match &self.http {
            Ok(c) => c,
            Err(why) => return Ok(Err(format!("forge: {why}"))),
        };
        let token = match &f.token {
            Ok(t) => t.as_ref(),
            Err(why) => return Ok(Err(why.clone())),
        };
        forge::combined_status(
            client,
            &f.url,
            &op.repo,
            &op.commit,
            token,
            self.http_timeout,
            cancel,
        )
        .await
    }

    async fn cache_lookup(
        &self,
        op: &CacheRequest,
        cancel: &CancellationToken,
    ) -> Result<NarCache, Cancelled> {
        let (Some(url), Ok(client)) = (&self.cache_url, &self.http) else {
            return Ok(NarCache::Failed);
        };
        narinfo::lookup(client, url, &op.store_path, self.http_timeout, cancel).await
    }

    async fn resolve(
        &self,
        op: &ResolveRequest,
        cancel: &CancellationToken,
    ) -> Result<BTreeMap<String, Vec<std::net::IpAddr>>, Cancelled> {
        dns::resolve(&op.hosts, self.dns_timeout, cancel).await
    }

    async fn deployed_closure(
        &self,
        op: &DeployedClosureRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<ClosureAnswer, Cancelled> {
        let control_dir = match &self.control_dir {
            Ok(d) => d,
            Err(why) => {
                return Ok(Err(format!("cannot query the deployed closure: {why}")));
            }
        };
        // The probe's parameters: the same ssh, control directory and approval phase, so a
        // warm master is reused and a cold one authenticates once, for both. Only the script
        // deadline differs: `timeouts.diff`.
        let mut params = ProbeParams::new(control_dir);
        params.ssh_program = &self.ssh;
        params.connect_timeout = self.connect_timeout;
        params.control_persist = self.control_persist;
        params.approval_deadline = self.approval_deadline;
        params.on_approval = Some(on_approval);
        params.deadline = Duration::from_secs(op.timeout_seconds);
        closure::deployed(&op.target, &params, cancel).await
    }

    async fn inputs(
        &self,
        op: &InputsRequest,
        cancel: &CancellationToken,
    ) -> Result<InputsAnswer, Cancelled> {
        let read = inputs::read(&op.flake, INPUTS_TIMEOUT, cancel).await?;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        Ok(read.map(|inputs| InputsRead { inputs, now }))
    }

    async fn unit_journal(
        &self,
        op: &UnitJournalRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<UnitJournalAnswer, Cancelled> {
        let control_dir = match &self.control_dir {
            Ok(d) => d,
            Err(why) => return Ok(Err(format!("cannot read the journal: {why}"))),
        };
        // As for the journal: the probe's ssh, so a warm master is reused.
        let mut params = ProbeParams::new(control_dir);
        params.ssh_program = &self.ssh;
        params.connect_timeout = self.connect_timeout;
        params.control_persist = self.control_persist;
        params.approval_deadline = self.approval_deadline;
        params.on_approval = Some(on_approval);
        params.deadline = Duration::from_secs(op.timeout_seconds);
        journal::merged_journal(&op.target, &op.unit, op.since, &params, cancel).await
    }

    async fn journal(
        &self,
        op: &JournalRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<JournalAnswer, Cancelled> {
        let control_dir = match &self.control_dir {
            Ok(d) => d,
            Err(why) => return Ok(Err(format!("cannot read the journal: {why}"))),
        };
        // As for the deployed closure: the probe's ssh, so a warm master is reused.
        let mut params = ProbeParams::new(control_dir);
        params.ssh_program = &self.ssh;
        params.connect_timeout = self.connect_timeout;
        params.control_persist = self.control_persist;
        params.approval_deadline = self.approval_deadline;
        params.on_approval = Some(on_approval);
        params.deadline = Duration::from_secs(op.timeout_seconds);
        journal::unit_journal(&op.target, &op.unit, &params, cancel).await
    }

    async fn generations(
        &self,
        op: &GenerationsRequest,
        cancel: &CancellationToken,
        on_approval: &(dyn Fn(bool) + Sync),
    ) -> Result<GenerationsAnswer, Cancelled> {
        let control_dir = match &self.control_dir {
            Ok(d) => d,
            Err(why) => return Ok(Err(format!("cannot read the generations: {why}"))),
        };
        // As for the journal: the probe's ssh, so a warm master is reused.
        let mut params = ProbeParams::new(control_dir);
        params.ssh_program = &self.ssh;
        params.connect_timeout = self.connect_timeout;
        params.control_persist = self.control_persist;
        params.approval_deadline = self.approval_deadline;
        params.on_approval = Some(on_approval);
        params.deadline = Duration::from_secs(op.timeout_seconds);
        history::generations(&op.target, &params, cancel).await
    }

    async fn pending_closure(
        &self,
        op: &PendingClosureRequest,
        cancel: &CancellationToken,
    ) -> Result<ClosureAnswer, Cancelled> {
        let params = PendingParams {
            nix: &self.nix,
            nix_store: &self.nix_store,
            cache_url: self.cache_url.as_deref(),
            timeout: Duration::from_secs(op.timeout_seconds),
        };
        closure::pending(&op.store_path, &params, cancel).await
    }

    /// `Effect::Access` with the real `git` and `nix`, under `op.timeout_seconds`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired: the process group has been killed and reaped.
    pub async fn access(
        &self,
        op: &AccessRequest,
        cancel: &CancellationToken,
    ) -> Result<AccessAnswer, Cancelled> {
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => return Ok(Err(self.fleet_error(&op.flake, &e.0))),
        };
        let params = AccessParams {
            nix: &self.nix,
            git: &self.git,
            timeout: Duration::from_secs(op.timeout_seconds.max(1)),
            max_memory_mib: self.max_memory_mib,
        };
        access::access(&params, &flake, &op.machine, &op.commit, cancel).await
    }

    /// The fleet repository's state (one `git status`), bounded by `timeout`.
    async fn tree_of(
        &self,
        flake: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Result<TreeState, String>, Cancelled> {
        let flake_ref = match FlakeRef::new(flake) {
            Ok(f) => f,
            Err(e) => return Ok(Err(self.fleet_error(flake, &e.0))),
        };
        let mut git = GitParams::new();
        git.program = &self.git;
        git.timeout = timeout;
        preflight::fleet_tree(&git, &flake_ref, cancel).await
    }

    /// `Effect::Tree` with the real `git`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired: the process group has been killed and reaped.
    pub async fn tree(
        &self,
        op: &TreeRequest,
        cancel: &CancellationToken,
    ) -> Result<Result<TreeState, String>, Cancelled> {
        self.tree_of(
            &op.flake,
            Duration::from_secs(op.timeout_seconds.max(1)),
            cancel,
        )
        .await
    }

    /// `Effect::Preflight` with the real adapters: `git` and `nix`, both bounded by
    /// `op.timeout_seconds` (at least a second).
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired: both processes have been killed and reaped.
    pub async fn preflight(
        &self,
        op: &PreflightRequest,
        cancel: &CancellationToken,
    ) -> Result<PreflightAnswer, Cancelled> {
        // The same bound for both; never "none". Each adapter enforces it on its own children.
        let timeout = Duration::from_secs(op.timeout_seconds.max(1));
        let tree = self.tree_of(&op.flake, timeout, cancel);
        let size = async {
            let params = PendingParams {
                nix: &self.nix,
                nix_store: &self.nix_store,
                cache_url: self.cache_url.as_deref(),
                timeout,
            };
            preflight::closure_size(&op.store_path, &params, cancel).await
        };
        let (tree, closure) = tokio::join!(tree, size);
        let closure = closure?;
        // What a preview (or anything else) already copied there takes no more space. When
        // the machine cannot be asked, the estimate is as it was.
        let present = if let (Ok(sizes), Some(Ok(target)), Ok(dir)) = (
            &closure,
            op.target.as_deref().map(Target::parse),
            &self.control_dir,
        ) {
            let ssh = self.script_params(dir);
            let paths = sizes.iter().map(|(path, _)| path);
            dryrun::present_on(&target, &ssh, paths, cancel).await?
        } else {
            None
        };
        Ok(PreflightAnswer {
            tree: tree?,
            closure,
            present,
        })
    }

    /// The ssh settings of a constant script sent outside a probe.
    fn script_params<'a>(&'a self, control_dir: &'a ControlDir) -> ProbeParams<'a> {
        let mut ssh = ProbeParams::new(control_dir);
        ssh.ssh_program = &self.ssh;
        ssh.connect_timeout = self.connect_timeout;
        ssh.control_persist = self.control_persist;
        ssh.approval_deadline = self.approval_deadline;
        ssh.deadline = self.probe_deadline;
        ssh
    }

    /// The wait behind `Effect::Await`. With `probe` off the machine's own health is taken as
    /// given and only its node is waited for: the demo's scripted machines never change what they
    /// run, so a test of the node wait against a fake `kubectl` cannot probe them.
    pub(crate) async fn await_loop(
        &self,
        op: &AwaitRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
        probe: bool,
    ) -> Result<AwaitAnswer, Cancelled> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(op.timeout_seconds);
        // The update has just ended: a node counts as back only for a heartbeat newer than the one
        // it has now. Each node's own heartbeat is compared with its own earlier one, so no clock is
        // compared with another: a node whose clock runs ahead of this machine's would pass on a
        // heartbeat from before the switch, and one that runs behind would never pass.
        let mut since = match &op.node {
            Some(node) => self.heartbeat_now(op, node, cancel, sink).await?,
            None => None,
        };
        loop {
            let machine = if probe {
                let request = ProbeRequest {
                    id: op.id,
                    generation: auspex_core::effects::Generation::default(),
                    machine: op.machine.clone(),
                    class: op.class,
                    target: op.target.clone(),
                };
                let outcome = self.probe(&request, cancel, &|_| {}).await?;
                auspex_domain::roll::healthy(&outcome, &op.expect, &op.baseline)
            } else {
                Ok(())
            };
            let last = match (machine, &op.node) {
                (Err(why), _) => why,
                (Ok(()), None) => return Ok(Ok(())),
                (Ok(()), Some(node)) => {
                    let ask = KubeRequest {
                        id: op.id,
                        log: op.log,
                        context: op.context.clone(),
                        op: KubeOp::Nodes,
                    };
                    match self.kube(&ask, cancel, sink).await? {
                        Ok(KubeReply::Nodes(nodes)) => {
                            use auspex_domain::roll::{NodeState, Since};
                            // The record could not be taken when the wait began (the cluster did
                            // not answer, or did not list the node): the first look that has the
                            // node takes it, and a heartbeat after that is the proof.
                            if since.is_none() {
                                since = auspex_domain::roll::heartbeat_of(&nodes, node);
                            }
                            let state = auspex_domain::roll::node_state(
                                &nodes,
                                node,
                                since.unwrap_or(Since::Unasked),
                            );
                            // A kind of heartbeat the record lacked (its lease read failed, say)
                            // is recorded by this look, after it was judged: it proves nothing
                            // itself, a later one of the same kind does.
                            auspex_domain::roll::note_heartbeat(&mut since, &nodes, node);
                            match state {
                                NodeState::Ready => {
                                    match self.etcd_back(op, &nodes, node, cancel, sink).await? {
                                        None => return Ok(Ok(())),
                                        Some(why) => why,
                                    }
                                }
                                NodeState::NotReady => format!("node {node} is NotReady"),
                                NodeState::Stale => format!(
                                    "node {node} is Ready, but its kubelet has not been heard from \
                                     since the wait began"
                                ),
                                NodeState::Missing => format!("node {node} is not in the cluster"),
                            }
                        }
                        Ok(other) => format!("kubectl answered {other:?} to a node list"),
                        Err(why) => format!("cannot read the cluster: {why}"),
                    }
                }
            };
            sink(Stream::Note, &format!("{}: not yet: {last}", op.machine));
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(Err(last));
            }
            tokio::select! {
                () = cancel.cancelled() => return Err(Cancelled),
                () = tokio::time::sleep(left.min(Duration::from_secs(op.poll_seconds.max(1)))) => {}
            }
        }
    }

    /// The heartbeat `node` has as a wait begins, to be beaten (see `await_loop`); `None`
    /// when the cluster could not be read or has no such node.
    async fn heartbeat_now(
        &self,
        op: &AwaitRequest,
        node: &str,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<Option<auspex_domain::roll::Since>, Cancelled> {
        let ask = KubeRequest {
            id: op.id,
            log: op.log,
            context: op.context.clone(),
            op: KubeOp::Nodes,
        };
        Ok(match self.kube(&ask, cancel, sink).await? {
            Ok(KubeReply::Nodes(nodes)) => auspex_domain::roll::heartbeat_of(&nodes, node),
            _ => None,
        })
    }

    /// For an etcd group, whether the node's etcd pod is `Ready` again: `None` when it is (or the
    /// group does not ask), else why not. What cannot be read is not ready.
    async fn etcd_back(
        &self,
        op: &AwaitRequest,
        nodes: &[auspex_domain::roll::Node],
        node: &str,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<Option<String>, Cancelled> {
        if !op.etcd {
            return Ok(None);
        }
        let ask = KubeRequest {
            id: op.id,
            log: op.log,
            context: op.context.clone(),
            op: KubeOp::EtcdPods,
        };
        Ok(match self.kube(&ask, cancel, sink).await? {
            Ok(KubeReply::EtcdPods(pods)) => {
                auspex_domain::roll::etcd_member_ready(nodes, &pods, node).err()
            }
            Ok(other) => Some(format!("kubectl answered {other:?} to a pod list")),
            Err(why) => Some(format!("cannot read etcd: {why}")),
        })
    }

    /// `Effect::Kube` with the real `kubectl`.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired: `kubectl` has been killed and reaped.
    pub async fn kube(
        &self,
        op: &KubeRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<KubeAnswer, Cancelled> {
        let kubeconfig = match &self.kubeconfig {
            Ok(p) => p,
            Err(why) => return Ok(Err(format!("no kubeconfig: {why}"))),
        };
        let mut params = KubeParams::new(&self.kubectl, kubeconfig);
        if let Some(timeout) = self.kube_timeout {
            params.timeout = timeout;
        }
        params.context = op.context.as_deref();
        Ok(match &op.op {
            KubeOp::Context => kube::cluster_id(&params, cancel)
                .await?
                .map(KubeReply::Cluster),
            KubeOp::Nodes => kube::nodes(&params, cancel).await?.map(KubeReply::Nodes),
            KubeOp::EtcdPods => kube::etcd_pods(&params, cancel)
                .await?
                .map(KubeReply::EtcdPods),
            KubeOp::Uncordon { node } => {
                sink(Stream::Note, &format!("kubectl uncordon {node}"));
                kube::set_cordon(&params, node, false, cancel)
                    .await?
                    .map(|()| KubeReply::Done)
            }
            KubeOp::Drain {
                node,
                timeout_seconds,
            } => {
                sink(
                    Stream::Note,
                    &format!(
                        "kubectl drain {node} --ignore-daemonsets --delete-emptydir-data \
                         --timeout {timeout_seconds}s"
                    ),
                );
                let (tx, mut rx) = unbounded_channel::<ClanLine>();
                let forward = |l: ClanLine| {
                    let stream = match l.stream {
                        clan::Stream::Stdout => Stream::Stdout,
                        clan::Stream::Stderr => Stream::Stderr,
                    };
                    sink(stream, &l.text);
                };
                let work = kube::drain(&params, node, *timeout_seconds, cancel, tx);
                pump(work, &mut rx, &forward)
                    .await?
                    .map(|()| KubeReply::Done)
            }
        })
    }

    /// The probe's ssh (control directory, approval, deadline) with the reboot script, once.
    /// The name is checked again and the target parsed again: a request that fails either asks
    /// nothing.
    pub async fn reboot(
        &self,
        op: &ActionRequest,
        cancel: &CancellationToken,
        say: &(dyn Fn(&str) + Sync),
    ) -> RebootEnd {
        if !is_plain_name(&op.machine) {
            return RebootEnd::NotAsked("refused: not a plain machine name".to_owned());
        }
        let target = match op.target.as_deref().map(Target::parse) {
            Some(Ok(t)) => t,
            Some(Err(e)) => return RebootEnd::NotAsked(format!("refused: {e}")),
            None => return RebootEnd::NotAsked("refused: no usable ssh target".to_owned()),
        };
        let control_dir = match &self.control_dir {
            Ok(d) => d,
            Err(why) => return RebootEnd::NotAsked(format!("ssh cannot be used: {why}")),
        };
        let mut params = ProbeParams::new(control_dir);
        params.ssh_program = &self.ssh;
        params.connect_timeout = self.connect_timeout;
        params.control_persist = self.control_persist;
        params.approval_deadline = self.approval_deadline;
        params.deadline = self.probe_deadline;
        let wait = RebootWait {
            timeout: Duration::from_secs(op.wait_seconds),
            poll: Duration::from_secs(op.poll_seconds.max(1)),
        };
        reboot::reboot(&target, &params, wait, cancel, say).await
    }

    /// The preview of what an update would restart ([`dryrun::preview`]).
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired.
    pub async fn dry_run(
        &self,
        op: &ActionRequest,
        may_hold: &AtomicBool,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<Result<Vec<String>, String>, Cancelled> {
        let target = match op.target.as_deref().map(Target::parse) {
            Some(Ok(t)) => t,
            Some(Err(e)) => return Ok(Err(format!("refused: {e}"))),
            None => return Ok(Err("refused: no usable ssh target".to_owned())),
        };
        let Some(system) = &op.preview else {
            return Ok(Err("refused: no system to preview".to_owned()));
        };
        let control_dir = match &self.control_dir {
            Ok(d) => d,
            Err(why) => return Ok(Err(format!("ssh cannot be used: {why}"))),
        };
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => return Ok(Err(self.fleet_error(&op.flake, &e.0))),
        };
        let ssh = self.script_params(control_dir);
        let local = clan::current_system();
        let params = DryRunParams {
            nix: &self.nix,
            flake: &flake,
            machine: &op.machine,
            class: op.class,
            system_type: op.system.as_deref(),
            local_system: &local,
            system,
            target: &target,
            ssh,
            run: RunParams::new(),
            store_root: &self.store_root,
            may_hold,
        };
        dryrun::preview(&params, cancel, &|stream, text| {
            let stream = match stream {
                Some(clan::Stream::Stdout) => Stream::Stdout,
                Some(clan::Stream::Stderr) => Stream::Stderr,
                None => Stream::Note,
            };
            sink(stream, text);
        })
        .await
    }

    /// The probe's ssh with the rollback script, once, and then what the machine says it
    /// runs. The name is checked again and the target parsed again.
    pub async fn rollback(
        &self,
        op: &ActionRequest,
        cancel: &CancellationToken,
        say: &(dyn Fn(Stream, &str) + Sync),
    ) -> RollbackEnd {
        let refused = |why: String| RollbackEnd::NotStarted(why);
        if !is_plain_name(&op.machine) {
            return refused("refused: not a plain machine name".to_owned());
        }
        let Some(chosen) = &op.rollback else {
            return refused("refused: no generation was chosen".to_owned());
        };
        let target = match op.target.as_deref().map(Target::parse) {
            Some(Ok(t)) => t,
            Some(Err(e)) => return refused(format!("refused: {e}")),
            None => return refused("refused: no usable ssh target".to_owned()),
        };
        let control_dir = match &self.control_dir {
            Ok(d) => d,
            Err(why) => return refused(format!("ssh cannot be used: {why}")),
        };
        let mut params = ProbeParams::new(control_dir);
        params.ssh_program = &self.ssh;
        params.connect_timeout = self.connect_timeout;
        params.control_persist = self.control_persist;
        params.approval_deadline = self.approval_deadline;
        params.deadline = self.probe_deadline;
        let wait = RebootWait {
            timeout: Duration::from_secs(op.wait_seconds),
            poll: Duration::from_secs(op.poll_seconds.max(1)),
        };
        let say = |stream: clan::Stream, text: &str| {
            let stream = match stream {
                clan::Stream::Stdout => Stream::Stdout,
                clan::Stream::Stderr => Stream::Stderr,
            };
            say(stream, text);
        };
        rollback::rollback(&target, &params, &self.layout, chosen, wait, cancel, &say).await
    }

    /// `Update`: resolve the fleet's pinned `clan` (a build of `clan-cli` the first time, which
    /// can take minutes and is said in the output), then run it. `Build`: `nix build` here.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when `cancel` fired: the process group has been killed and reaped. A refusal,
    /// or a program that cannot be started, is the inner `Err`.
    pub async fn run_action(
        &self,
        op: &ActionRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
        starting: &(dyn Fn() + Sync),
    ) -> Result<Result<ClanRun, String>, Cancelled> {
        let flake = match FlakeRef::new(&op.flake) {
            Ok(f) => f,
            Err(e) => return Ok(Err(self.fleet_error(&op.flake, &e.0))),
        };
        let params = RunParams::new();
        let (tx, mut rx) = unbounded_channel::<ClanLine>();
        let forward = |l: ClanLine| {
            let stream = match l.stream {
                clan::Stream::Stdout => Stream::Stdout,
                clan::Stream::Stderr => Stream::Stderr,
            };
            sink(stream, &l.text);
        };
        let ran = match op.kind {
            ActionKind::Update => {
                // Checked here as well as by `act::update`, before the (slow) resolution: a
                // refused name must not cost a build of clan.
                if let Err(r) = act::update_args(&op.machine) {
                    return Ok(Err(format!("refused: {r}")));
                }
                sink(Stream::Note, "resolving the fleet's pinned clan…");
                let resolve = self.resolve_params();
                let binary = match self.clan.resolve(&resolve, &flake, cancel).await? {
                    Ok(b) => b,
                    Err(e) => return Ok(Err(e.to_string())),
                };
                sink(
                    Stream::Note,
                    &format!("clan: {} ({})", binary.path.display(), binary.source),
                );
                sink(
                    Stream::Note,
                    &format!(
                        "$ clan {}",
                        act::update_argv(&flake, &op.machine)
                            .map(|a| shown(&a))
                            .unwrap_or_default()
                    ),
                );
                // From here the machine may be changed: the shell is told before `clan` exists.
                starting();
                let work = act::update(&binary.path, &flake, &op.machine, &params, cancel, tx);
                pump(work, &mut rx, &forward).await?
            }
            // [`Self::reboot`] and [`Self::rollback`]: neither has a program here to run.
            ActionKind::Reboot => {
                return Ok(Err("refused: a reboot is not run this way".to_owned()));
            }
            // [`Self::dry_run`].
            ActionKind::Preview => {
                return Ok(Err("refused: a preview is not run this way".to_owned()));
            }
            ActionKind::Rollback => {
                return Ok(Err("refused: a rollback is not run this way".to_owned()));
            }
            ActionKind::Build => {
                let local = clan::current_system();
                let work = act::build(
                    &self.nix,
                    &flake,
                    &op.machine,
                    op.class,
                    op.system.as_deref(),
                    &local,
                    &params,
                    cancel,
                    tx,
                );
                sink(
                    Stream::Note,
                    &format!(
                        "$ nix {}",
                        act::build_argv(&flake, &op.machine, op.class)
                            .map(|a| shown(&a))
                            .unwrap_or_default()
                    ),
                );
                pump(work, &mut rx, &forward).await?
            }
        };
        Ok(run_outcome(ran, sink))
    }
}

/// What a `clan` run came to. An error is **nothing done**: no binary, a refused name, a spawn that
/// failed. The one error after the process exists (it could not be waited for, and was killed)
/// is a run that ended without a code: what it was doing may have happened, so it is a failure, not
/// a refusal (a drained node is not put back in service on it).
fn run_outcome(
    ran: Result<ClanRun, auspex_effects::clan::ClanError>,
    sink: &(dyn Fn(Stream, &str) + Sync),
) -> Result<ClanRun, String> {
    match ran {
        Err(e) if e.started => {
            sink(Stream::Note, &e.to_string());
            Ok(ClanRun {
                end: clan::RunEnd::Exited {
                    code: None,
                    signal: None,
                },
                lines_dropped: 0,
                long_lines: 0,
                unread: false,
            })
        }
        other => other.map_err(|e| e.to_string()),
    }
}

/// An argv as one line, for the output's first line. Only shown, never run.
fn shown(argv: &[OsString]) -> String {
    argv.iter()
        .map(|a| a.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs `work` (which owns the sending half of `rx`) while handing each line to `forward` as
/// it arrives, then hands over whatever was still queued when `work` finished.
///
/// Lines first: when both are ready the line is taken, so the order the process printed in
/// is the order shown.
async fn pump<T>(
    work: impl std::future::Future<Output = T>,
    rx: &mut UnboundedReceiver<ClanLine>,
    forward: &impl Fn(ClanLine),
) -> T {
    tokio::pin!(work);
    let result = loop {
        tokio::select! {
            biased;
            Some(line) = rx.recv() => forward(line),
            r = &mut work => break r,
        }
    };
    while let Ok(line) = rx.try_recv() {
        forward(line);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `clan` that never started is an error (nothing was done); one that was started and then
    /// lost is a run that ended without a code, said in the output.
    #[test]
    fn only_a_clan_that_never_started_is_an_error() {
        use auspex_effects::clan::{ClanError, ClanStep};
        let said = std::sync::Mutex::new(Vec::<String>::new());
        let sink = |_: Stream, t: &str| said.lock().unwrap().push(t.to_owned());
        let never = ClanError {
            step: ClanStep::Run,
            reason: "not found".to_owned(),
            started: false,
        };
        assert_eq!(
            run_outcome(Err(never), &sink),
            Err("running clan: not found".to_owned())
        );
        let lost = ClanError {
            started: true,
            reason: "waiting for clan failed: x".to_owned(),
            step: ClanStep::Run,
        };
        let run = run_outcome(Err(lost), &sink).expect("it ran");
        assert!(!run.end.success());
        assert_eq!(
            said.lock().unwrap().as_slice(),
            ["running clan: waiting for clan failed: x"]
        );
    }

    #[test]
    fn a_missing_http_client_is_noted_for_alertmanager_alone() {
        let mut real = Real::for_actions(OsString::from("nix"), None);
        let noted = |r: &Real| r.notes().iter().any(|n| n.contains("Alertmanager"));
        assert!(!noted(&real));
        real.alertmanager_url = Some("http://127.0.0.1:1".to_owned());
        assert!(noted(&real), "{:?}", real.notes());
    }

    #[tokio::test]
    async fn a_hung_alertmanager_request_is_cancelled() {
        // Never accepted: the connection opens and no answer comes.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut real = Real::for_actions(OsString::from("nix"), None);
        real.http = HttpClient::new();
        real.http_timeout = Duration::from_secs(60);
        real.alertmanager_url = Some(format!("http://{}", listener.local_addr().unwrap()));
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            c.cancel();
        });
        let answer = tokio::time::timeout(Duration::from_secs(10), real.alerts(&cancel)).await;
        assert_eq!(answer.expect("cancelled at once"), Err(Cancelled));
    }

    /// `u` runs the fleet's pinned `clan`, found from its lock. An environment variable that
    /// named another binary would silently replace it in the release build, so none is read:
    /// the only way to name one is the tests' constructor.
    /// `AUSPEX_NIX` (and the tests' `nix`) is for evaluation and `b`; it must not be the program
    /// that builds the clan `u` deploys with.
    #[test]
    fn the_nix_that_resolves_clan_is_not_the_overridable_one() {
        let real = Real::for_actions(OsString::from("/overridden/nix"), None);
        let params = real.resolve_params();
        assert_eq!(params.nix, std::ffi::OsStr::new(nix::DEFAULT_NIX));
    }

    #[test]
    fn no_environment_variable_names_the_clan_that_deploys() {
        fn walk(dir: &std::path::Path, name: &str, read: &mut usize) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, name, read);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    *read += 1;
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(!text.contains(name), "{} mentions {name}", path.display());
                }
            }
        }
        let mut read = 0;
        walk(
            std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src")),
            concat!("AUSPEX", "_CLAN"),
            &mut read,
        );
        assert!(read > 5, "the sources were found");
    }

    #[test]
    fn unnamed_instances_are_asked_as_name_9100_and_answered_by_name() {
        let explicit = BTreeSet::from(["terra-exporter:9100".to_owned()]);
        let asked = ["luna".to_owned(), "terra-exporter:9100".to_owned()];
        let q = prometheus_queries(&asked, &explicit);
        assert_eq!(
            q,
            BTreeMap::from([
                ("luna:9100".to_owned(), "luna".to_owned()),
                (
                    "terra-exporter:9100".to_owned(),
                    "terra-exporter:9100".to_owned()
                ),
            ])
        );
        let answer = BTreeMap::from([
            ("luna:9100".to_owned(), 1),
            ("terra-exporter:9100".to_owned(), 2),
            ("stranger:9100".to_owned(), 3),
        ]);
        assert_eq!(
            rekey(answer, &q),
            BTreeMap::from([
                ("luna".to_owned(), 1),
                ("terra-exporter:9100".to_owned(), 2),
            ])
        );
    }
}
