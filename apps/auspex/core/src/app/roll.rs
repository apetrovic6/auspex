//! `U` and `:update`: update the machines that have an update pending, rolling per tag,
//! Kubernetes-aware.
//!
//! # What the core guarantees
//!
//! - **One confirmation for the whole plan.** `U` collects the machines with an update pending,
//!   leaves out the frozen ones (and refuses outright while it is unknown which are frozen,
//!   exactly as `u` does: [`FreezeView::frozen`](crate::view::FreezeView::frozen) is `None`),
//!   splits the rest by the configured rolling tags ([`auspex_domain::roll::plan`]) and asks one
//!   question that lists the order, what runs at once, what is skipped and the warnings of the
//!   fleet repository (dirty, unpushed), each with its reason, and which cluster (context and
//!   API server) the Kubernetes groups will talk to. Nothing runs before the `y`.
//! - **`:update tag=<t>… [parallel=<n>]` is the same path**, over the pending machines that have
//!   every one of the tags (the rule of `:filter`, which itself never changes what is updated).
//!   The others are one line with their number. The number holds for that run only.
//! - **One auspex updates a fleet at a time.** The `y` takes the fleet's update lock
//!   ([`FleetLockRequest`]); a second `U` or `u` from another auspex is refused while it is held.
//!   It is held for the whole roll.
//! - **One machine at a time by default, over the whole run.** `update.parallel` (or the run's
//!   `parallel=`) is the most machines in their turn at once, rolling groups and the others
//!   together. A turn lasts from the checks until the machine is healthy (and uncordoned).
//! - **Machines that share a rolling tag never update at the same time**, and neither do any two
//!   machines of the groups that use the cluster (one kubeconfig, one etcd). A group is one
//!   machine after another, in name order. The groups are the **whole fleet's**, cut down to the run: a machine
//!   left out of a run still keeps apart the two it joins. `k8s-master` and `taghmata`
//!   ([`ALWAYS_ROLLING`]) are rolling tags even with no `[rolling]` at all, and machines with
//!   either are one group.
//! - **The checks are the group's, the drain is the machine's.** `kubernetes` and `etcd` come
//!   from every machine of the fleet's group, so leaving one out weakens nothing; `drain` comes
//!   from a machine's own tags. A member that asks for nothing, has no built-in tag and is no node
//!   has no node of its own checked or waited for, unless the read at its turn finds one.
//! - **A silent machine of a built-in group holds the group back.** One not known to be up (no
//!   answer to the last probe, still being probed, no usable target), anywhere in the fleet,
//!   refuses the group in the plan; one that does not answer at
//!   its turn skips the rest of the group.
//! - **The `y` is for the fleet the question was made from**: it is refused when the fleet was
//!   read again meanwhile.
//! - **Each machine is checked at its turn, as `u` checks it.** The checks of PR #26 run for it
//!   when its turn comes, and the freeze is looked at again, in the core and by the shell right
//!   before the process starts. A refusal **skips that machine and the roll goes on**; a failure
//!   of a started update, a failed drain, a cluster that is no longer healthy, or a machine that
//!   does not become healthy **stops the whole run**: nothing more starts. A machine whose
//!   update has begun finishes; one still being checked is skipped, one being drained is given back
//!   and not updated, and the rest is skipped, naming the machine that failed. A warning about the fleet repository that was not in the confirmed plan (someone edited
//!   the tree after the `y`), another `HEAD` commit than the plan showed (a pull, or a commit then
//!   pushed), or other uncommitted changes than it showed (the same files saved again: a digest of
//!   what nix would evaluate tells) refuses the machine. A machine whose name has to be typed
//!   (`public`) is skipped: that confirmation is for `u`.
//! - **Kubernetes.** The cluster is read again before every machine that uses it (and so right
//!   after the `y` for the first of each group): any node that is `NotReady` or cordoned, or
//!   `Ready` with a kubelet silent for more than 25 s against the newest lease of the same
//!   read ([`roll::silent_kubelets`]), stops the run, and a node is drained only when it is
//!   schedulable at that moment, which is what makes it auspex's to uncordon. Every call is
//!   pinned to the context the plan showed. Between machines the roll waits ([`AwaitRequest`])
//!   until the updated one runs the deployed system, has no failed unit it did not already have
//!   when its turn began, and its node is `Ready` with a heartbeat newer than the one it had when
//!   the wait began (its own earlier one: no clock is compared with another).
//! - **A node is put back where it is safe to.** After a failed drain, or a quit before the update
//!   started, the node is uncordoned. After an update or a wait that failed the node **stays
//!   cordoned**: the machine may be broken, and workloads must not return to it unasked. That is
//!   said in the log, the status bar, the action log and on stderr at exit, with the command.
//! - **Quit asks, and stops cleanly.** `q` during a roll asks; on `y` nothing new starts, the
//!   running `clan` processes are cancelled ([`ActionRequest`](crate::effects::ActionRequest) is answered when the process
//!   group is gone), a drain in progress is cancelled and its node uncordoned, and
//!   [`ViewModel::quit`](crate::ViewModel::quit) becomes true only when every machine has ended.
//!   A second quit forces (the shell then uncordons what it still can, within a bound).
//! - **While it runs, nothing else changes the world under it**: `u`, `b`, `r` (refresh) and `A`
//!   say that a roll is running, and `U` says so again.
//!
//! The log: the roll has a run of its own in the Log tab (the plan first, one line per machine as
//! it ends, the totals), and each machine has one (its checks' warnings, the drain, `clan`'s
//! output, the wait, the uncordon). A machine that was drained or started has one action-log row
//! (the shell writes it, and its detail says the node was drained and how the machine ended); a
//! machine that was refused or skipped before that was never tried and has none.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use auspex_domain::listing::{arrange, check_known, machines_of, parse_filter};
use auspex_domain::notify::Counts;
use auspex_domain::observe::StorePath;
use auspex_domain::preflight::TreeState;
use auspex_domain::roll::{self, Candidate, ClusterId, EtcdPod, Group, Member, Node, OwnNode};
use auspex_domain::text::{sanitize_line, shell_quote};
use crux_core::Command;
use crux_core::render::render;

use super::act::{ACT_MODE_OFF, Confirm, article, check, not_yet, review};
use super::{Event, Model, Pending, access};
use crate::config::{ALWAYS_ROLLING, Config, MAX_PARALLEL};
use crate::effects::{
    ActionEnd, ActionKind, ActionResult, AwaitAnswer, AwaitRequest, CancelRequest, Effect,
    EndResult, FleetLockRequest, FleetUnlockRequest, Generation, KubeAnswer, KubeOp, KubeReply,
    KubeRequest, LogOp, LogRequest, PreflightAnswer, PreflightRequest, ProbeRequest, RequestId,
    TreeRequest,
};
use crate::view::{RollMachineView, RollState, RollStatus, RollView};

/// How a machine of the roll ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Done,
    Refused(String),
    Failed(String),
    Skipped(String),
    Cancelled,
}

impl Outcome {
    fn line(&self) -> String {
        match self {
            Self::Done => "done".to_owned(),
            Self::Refused(why) => format!("refused: {why}"),
            Self::Failed(why) => format!("failed: {why}"),
            Self::Skipped(why) => format!("skipped: {why}"),
            Self::Cancelled => "cancelled".to_owned(),
        }
    }

    fn state(&self) -> RollState {
        match self {
            Self::Done => RollState::Done,
            Self::Refused(w) => RollState::Refused(w.clone()),
            Self::Failed(w) => RollState::Failed(w.clone()),
            Self::Skipped(w) => RollState::Skipped(w.clone()),
            Self::Cancelled => RollState::Cancelled,
        }
    }

    const fn result(&self) -> EndResult {
        match self {
            Self::Done => EndResult::Done,
            Self::Refused(_) => EndResult::Refused,
            Self::Failed(_) => EndResult::Failed,
            Self::Skipped(_) => EndResult::Skipped,
            Self::Cancelled => EndResult::Cancelled,
        }
    }
}

/// Where one machine is in its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Queued,
    /// The checks before an update are running in the shell.
    Checking,
    /// A fresh probe, for the failed units the machine has before anything is done to it.
    Baseline,
    /// The cluster's nodes are being read before the machine's node goes out of service.
    Reading,
    /// The nodes were read and are fine; the etcd pods are being read before the machine's node
    /// goes out of service. Holds the nodes the pods are judged against.
    ReadingEtcd(Vec<Node>),
    /// `kubectl drain` is running. `cancelling`: the operator quit; the answer will say the
    /// process is gone, and the node is then uncordoned.
    Draining {
        cancelling: bool,
    },
    Updating,
    Waiting,
    /// `kubectl uncordon` is running; `then` is how the machine ends when it is over.
    Uncordoning {
        then: Outcome,
    },
    Ended(Outcome),
}

/// One machine of the roll.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    member: Member,
    /// The index of its rolling group, or `None` for a free machine.
    group: Option<usize>,
    /// Its run in the Log tab, once its turn has begun.
    log: Option<RequestId>,
    step: Step,
    /// The pending system the checks were asked about, and what the update deploys.
    path: Option<String>,
    /// The failed units it had when its turn began.
    baseline: Vec<String>,
    /// What it ran when its turn began.
    before: Option<StorePath>,
    /// auspex cordoned its node (the drain starts with a cordon) and has not uncordoned it.
    cordoned: bool,
    /// Its node was drained: said in its log and its action-log row.
    drained: bool,
    /// What to say of its node, left cordoned, after how it ended. Kept apart from the reason,
    /// which other machines are skipped with.
    note: Option<String>,
}

/// A rolling group while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GroupRun {
    queue: VecDeque<String>,
    /// The machine whose turn it is.
    busy: Option<String>,
    /// Its machines use the cluster: at most one of all such groups at a time.
    cluster: bool,
    /// It holds machines with a built-in tag: one that does not answer at its turn skips the rest.
    builtin: bool,
}

/// The failure that stopped the run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Halt {
    /// The machine that failed.
    name: String,
    /// Its update was cancelled, which is not called a failure.
    cancelled: bool,
    /// What each machine it keeps from being updated is skipped with.
    reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Running,
    Stopping { quit: bool },
    Ended,
}

/// An update of all, from the `y` to its last machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Roll {
    /// The roll's own run in the Log tab.
    log: RequestId,
    status: Status,
    /// The plan's order, for the view.
    order: Vec<String>,
    entries: BTreeMap<String, Entry>,
    groups: Vec<GroupRun>,
    free: VecDeque<String>,
    /// The most machines in their turn at once, over the whole run.
    parallel: usize,
    /// The first failure: nothing more of the run starts.
    halted: Option<Halt>,
    /// `:update`'s tags; empty for `U`.
    tags: Vec<String>,
    ready_timeout_seconds: u64,
    poll_interval_seconds: u64,
    /// The cluster the plan named; every call after it is pinned to its context.
    context: Option<String>,
    /// The kubeconfig the shell resolved, for the command that gives a node back.
    kubeconfig: Option<String>,
    /// The fleet repository's warnings in the confirmed plan: a machine's turn may show these and
    /// no others.
    tree_warnings: Vec<String>,
    /// The fleet repository as the confirmed plan found it (`None`: it was not looked at): a
    /// machine's turn finds the same `HEAD` commit and the same uncommitted changes, or is
    /// refused ([`auspex_domain::preflight::compare`]).
    tree: Option<Result<TreeState, String>>,
    /// The fleet lock, released when the roll is over.
    lock: RequestId,
    /// Nodes left cordoned on purpose, with the command that gives them back.
    left_cordoned: Vec<String>,
    /// Which machine each request of this roll belongs to.
    ids: BTreeMap<RequestId, String>,
}

impl Roll {
    /// A roll that is running, with nothing in it: for the preview's guard test.
    #[cfg(test)]
    pub(super) const fn running_for_test() -> Self {
        Self {
            log: RequestId(0),
            status: Status::Running,
            order: Vec::new(),
            entries: BTreeMap::new(),
            groups: Vec::new(),
            free: VecDeque::new(),
            parallel: 1,
            halted: None,
            tags: Vec::new(),
            ready_timeout_seconds: 0,
            poll_interval_seconds: 0,
            context: None,
            kubeconfig: None,
            tree_warnings: Vec::new(),
            tree: None,
            lock: RequestId(0),
            left_cordoned: Vec::new(),
            ids: BTreeMap::new(),
        }
    }

    pub(super) const fn active(&self) -> bool {
        !matches!(self.status, Status::Ended)
    }

    pub(super) const fn stopping(&self) -> bool {
        matches!(self.status, Status::Stopping { .. })
    }

    fn all_ended(&self) -> bool {
        self.entries
            .values()
            .all(|e| matches!(e.step, Step::Ended(_)))
    }

    fn in_turn(&self) -> usize {
        self.entries
            .values()
            .filter(|e| !matches!(e.step, Step::Queued | Step::Ended(_)))
            .count()
    }

    /// The next machine that may start now, taken from its queue: in the plan's order, the rolling
    /// groups and then the others.
    fn next_up(&mut self) -> Option<String> {
        if self.status != Status::Running || self.in_turn() >= self.parallel {
            return None;
        }
        // The groups that use the cluster share it: one machine of all of them at a time.
        let cluster_busy = self.cluster_busy();
        for g in &mut self.groups {
            if g.busy.is_none() && !(g.cluster && cluster_busy) {
                g.busy = g.queue.pop_front();
                if let Some(next) = &g.busy {
                    return Some(next.clone());
                }
            }
        }
        self.free.pop_front()
    }

    /// A machine of a group that uses the cluster is in its turn: no other such group may start.
    fn cluster_busy(&self) -> bool {
        self.groups.iter().any(|g| g.cluster && g.busy.is_some())
    }

    /// The run as a sentence names it.
    pub(super) fn called(&self) -> String {
        called(&self.tags)
    }

    fn tally(&self) -> Counts {
        let mut n = Counts::default();
        for e in self.entries.values() {
            if let Step::Ended(o) = &e.step {
                match o {
                    Outcome::Done => n.done += 1,
                    Outcome::Refused(_) => n.refused += 1,
                    Outcome::Failed(_) => n.failed += 1,
                    Outcome::Skipped(_) => n.skipped += 1,
                    Outcome::Cancelled => n.cancelled += 1,
                }
            }
        }
        n
    }

    /// The machines whose turn has come, while the roll runs: their state is auspex's doing.
    /// Not those the roll left alone: skipped, or refused with their node never drained.
    pub(super) fn touched(&self) -> impl Iterator<Item = String> + '_ {
        self.entries
            .iter()
            .filter(|(_, e)| {
                self.active()
                    && match &e.step {
                        Step::Queued | Step::Ended(Outcome::Skipped(_)) => false,
                        // A drain that failed, or an update refused after it: the node was
                        // cordoned.
                        Step::Ended(Outcome::Refused(_)) => e.drained,
                        _ => true,
                    }
            })
            .map(|(name, _)| name.clone())
    }

    /// The `kubectl` words that name the cluster the roll works in, for the command that gives a
    /// node back.
    fn kubectl_prefix(&self) -> String {
        let mut prefix = "kubectl".to_owned();
        if let Some(k) = &self.kubeconfig {
            let _ = write!(prefix, " --kubeconfig {}", shell_quote(k));
        }
        if let Some(c) = &self.context {
            let _ = write!(prefix, " --context {}", shell_quote(c));
        }
        prefix
    }

    pub(super) fn view(&self) -> RollView {
        RollView {
            what: what(&self.tags),
            status: match self.status {
                Status::Running => RollStatus::Running,
                Status::Stopping { .. } => RollStatus::Stopping,
                Status::Ended => RollStatus::Ended,
            },
            machines: self
                .order
                .iter()
                .filter_map(|n| self.entries.get(n).map(|e| (n, e)))
                .map(|(name, e)| RollMachineView {
                    name: name.clone(),
                    state: match &e.step {
                        Step::Queued => RollState::Queued,
                        Step::Checking | Step::Baseline | Step::Reading | Step::ReadingEtcd(_) => {
                            RollState::Checking
                        }
                        Step::Draining { .. } => RollState::Draining,
                        Step::Updating => RollState::Updating,
                        Step::Waiting => RollState::Waiting,
                        Step::Uncordoning { .. } => RollState::Uncordoning,
                        Step::Ended(o) => o.state(),
                    },
                })
                .collect(),
            left_cordoned: self.left_cordoned.clone(),
        }
    }

    /// The machines that are not over, for the quit question.
    fn running_names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(_, e)| !matches!(e.step, Step::Queued | Step::Ended(_)))
            .map(|(n, _)| n.as_str())
            .collect()
    }
}

impl Model {
    pub(super) fn roll_active(&self) -> bool {
        self.roll.as_ref().is_some_and(Roll::active)
    }

    /// The run that is going on, or whose lock is being taken, as a sentence names it.
    pub(super) fn run_called(&self) -> String {
        match (&self.roll, &self.lock_wait) {
            (Some(roll), _) if roll.active() => roll.called(),
            (_, Some(LockWait::Roll { planned, .. })) => called(&planned.tags),
            _ => called(&[]),
        }
    }
}

// ---------------------------------------------------------------------------------------
// The plan, and the question about it
// ---------------------------------------------------------------------------------------

/// A rolling group as the question lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlannedGroup {
    group: Group,
}

/// What `U` is about to ask, after the cluster and the fleet repository were looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Planned {
    groups: Vec<PlannedGroup>,
    free: Vec<String>,
    /// Machines with an update pending that this run leaves alone, and why.
    skipped: Vec<(String, String)>,
    /// `:update`'s tags; empty for `U`.
    tags: Vec<String>,
    /// How many machines with an update pending do not have those tags.
    outside: usize,
    parallel: usize,
    ready_timeout_seconds: u64,
    poll_interval_seconds: u64,
    /// The cluster the groups that use it will talk to, when any does.
    cluster: Option<ClusterId>,
    /// What the fleet repository's state warns about, once, for the whole roll.
    tree_warnings: Vec<String>,
    /// The fleet repository as the plan found it (`None`: it was not looked at). Shown in the
    /// question, and what each machine's turn is held to.
    tree: Option<Result<TreeState, String>>,
    /// Machines that are nodes of the cluster yet roll with no group, or only in a group that does
    /// not use the cluster (its label is the second field), so they update beside the cluster's
    /// group: shown in the plan, one warning each. Not held to the plan at a machine's turn (the
    /// cluster does not change under it the way the repository does).
    ungrouped_nodes: Vec<(String, Option<String>)>,
    /// Machines of the plan whose access options were not compared: only what `u` or `d`
    /// already asked for is known, since `U` evaluates nothing for it.
    uncompared: usize,
    /// The fleet read the question was made from.
    generation: Generation,
}

impl Planned {
    pub(super) fn machines(&self) -> usize {
        self.groups
            .iter()
            .map(|g| g.group.members.len())
            .sum::<usize>()
            + self.free.len()
    }

    /// The machines the plan updates.
    pub(super) fn names(&self) -> impl Iterator<Item = &str> {
        self.groups
            .iter()
            .flat_map(|g| g.group.members.iter().map(|m| m.name.as_str()))
            .chain(self.free.iter().map(String::as_str))
    }

    /// `update all`, or `update tag=…`: the run's name in the log, the lock and the questions.
    fn what(&self) -> String {
        what(&self.tags)
    }

    /// The most machines that can be in their turn at once: the chosen number, or fewer when the
    /// rolling groups and the cluster leave less.
    fn at_once(&self) -> usize {
        let cluster = self.groups.iter().any(|g| g.group.uses_cluster());
        let others = self
            .groups
            .iter()
            .filter(|g| !g.group.uses_cluster())
            .count();
        self.parallel
            .min(others + usize::from(cluster) + self.free.len())
    }

    /// The question itself.
    pub(super) fn question(&self) -> String {
        let n = self.machines();
        let s = if n == 1 { "" } else { "s" };
        if self.tags.is_empty() {
            format!("update {n} machine{s} as listed above? y/N")
        } else {
            format!(
                "update {n} machine{s} tagged {}, at most {} at a time, as listed above? y/N",
                self.tags.join(" and "),
                self.at_once()
            )
        }
    }

    /// The question's body: the order, what runs at once, what is skipped, the warnings.
    pub(super) fn lines(&self) -> Vec<String> {
        let tagged = if self.tags.is_empty() {
            String::new()
        } else {
            format!(" tagged {}", self.tags.join(" and "))
        };
        let mut lines = vec![format!(
            "update {} machine{}{tagged}:",
            self.machines(),
            if self.machines() == 1 { "" } else { "s" }
        )];
        if let Some(c) = &self.cluster {
            lines.push(format!(
                "cluster: context {} ({}); every kubectl call is pinned to it",
                c.context, c.server
            ));
        }
        if let Some(Ok(tree)) = &self.tree {
            lines.push(format!(
                "fleet repository: {}",
                auspex_domain::preflight::describe_tree(tree)
            ));
        }
        for g in &self.groups {
            lines.push(group_line(&g.group));
            for m in g.group.members.iter().filter(|m| m.node == OwnNode::Absent) {
                lines.push(format!(
                    "{} is not a node of the cluster and asks for nothing itself: no node of its \
                     own is checked or waited for; group {} still holds the cluster",
                    m.name,
                    g.group.label()
                ));
            }
        }
        if !self.free.is_empty() {
            lines.push(format!("no rolling tag: {}", self.free.join(", ")));
        }
        lines.push(self.concurrency());
        for (name, why) in &self.skipped {
            lines.push(format!("skipped {name}: {why}"));
        }
        if self.outside > 0 {
            lines.push(format!(
                "not in this run: {} machine{} with an update pending, not tagged {}",
                self.outside,
                if self.outside == 1 { "" } else { "s" },
                self.tags.join(" and ")
            ));
        }
        for w in &self.tree_warnings {
            lines.push(format!("warning: {w}"));
        }
        if self.uncompared > 0 {
            lines.push(format!(
                "warning: the access options of {} of these machines were not compared ({} only \
                 uses what u or d already asked for), so a lockout risk there is not known",
                self.uncompared,
                if self.tags.is_empty() { "U" } else { ":update" }
            ));
        }
        // One machine at a time has nothing to run beside.
        for (name, group) in self.ungrouped_nodes.iter().filter(|_| self.at_once() > 1) {
            lines.push(group.as_ref().map_or_else(
                || {
                    format!(
                        "warning: {name} is a node of the cluster but rolls with no group, so it \
                         can update in parallel with the cluster's group (give it a rolling tag \
                         that uses the cluster)"
                    )
                },
                |group| {
                    format!(
                        "warning: {name} is a node of the cluster but rolls in group {group}, \
                         which does not use the cluster, so it can update in parallel with the \
                         cluster's group (give that group `kubernetes = true`, or the machine a \
                         tag that does)"
                    )
                },
            ));
        }
        lines.push(
            "each machine is checked at its turn: a refusal skips it, the first failure stops \
             the whole run (only an update already begun finishes), and a fleet repository that is not as it was at the y (a new warning, another commit, other uncommitted changes) refuses it"
                .to_owned(),
        );
        lines
    }

    /// What can be out of service at the same moment, said plainly.
    fn concurrency(&self) -> String {
        let at_once = self.at_once();
        let mut text = format!(
            "at most {at_once} machine{} updating at once over the whole run (parallel = {})",
            if at_once == 1 { "" } else { "s" },
            self.parallel
        );
        if at_once > 1 {
            text.push_str(", never two of one rolling group or of the cluster's groups");
        }
        text
    }
}

/// A rolling group's line of the question: its order, and what is done between its machines.
fn group_line(group: &Group) -> String {
    let order = group
        .members
        .iter()
        .map(|m| m.name.as_str())
        .collect::<Vec<_>>()
        .join(" → ");
    let mut how = vec!["one at a time".to_owned()];
    if group.kubernetes() {
        how.push("each node must be Ready before the next".to_owned());
    }
    if group.etcd() {
        how.push(
            "every etcd member must be healthy before each machine goes out, and its etcd \
                     Ready again after"
                .to_owned(),
        );
    }
    if group.uses_cluster() && !group.kubernetes() {
        // Nothing else in the line says that the cluster is looked at.
        how.push("the cluster is checked before each machine".to_owned());
    }
    let drains: Vec<String> = group
        .members
        .iter()
        .filter_map(|m| m.drain.map(|t| format!("{} ({t}s)", m.name)))
        .collect();
    if !drains.is_empty() {
        how.push(format!("drains and uncordons {}", drains.join(", ")));
    }
    format!("rolling {} ({}): {order}", group.label(), how.join("; "))
}

/// The run as a sentence names it: `an update of all machines`, or `update tag=…`.
fn called(tags: &[String]) -> String {
    if tags.is_empty() {
        "an update of all machines".to_owned()
    } else {
        what(tags)
    }
}

fn what(tags: &[String]) -> String {
    if tags.is_empty() {
        "update all".to_owned()
    } else {
        let words: Vec<String> = tags.iter().map(|t| format!("tag={t}")).collect();
        format!("update {}", words.join(" "))
    }
}

/// Which look the question is waiting for: the cluster, then its nodes, then the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Context,
    Nodes,
    Etcd,
    Tree,
}

/// `U` before everything it needs to ask has been answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Draft {
    plan: roll::Plan,
    skipped: Vec<(String, String)>,
    tags: Vec<String>,
    outside: usize,
    parallel: usize,
    ready_timeout_seconds: u64,
    poll_interval_seconds: u64,
    cluster: Option<Result<ClusterId, String>>,
    nodes: Option<Result<Vec<Node>, String>>,
    etcd: Option<Result<Vec<EtcdPod>, String>>,
    tree: Option<Result<TreeState, String>>,
    /// The machines whose access options were not compared.
    uncompared: BTreeSet<String>,
    generation: Generation,
}

impl Draft {
    /// What the dialog says is being planned.
    pub(super) fn called(&self) -> String {
        if self.tags.is_empty() {
            "the update of all".to_owned()
        } else {
            what(&self.tags)
        }
    }

    fn context(&self) -> Option<String> {
        match &self.cluster {
            Some(Ok(c)) => Some(c.context.clone()),
            _ => None,
        }
    }

    /// Applies what was found to every group that uses the cluster: one the cluster refuses is not
    /// rolled, and its machines are listed as skipped.
    fn finish(mut self, unavailable: Option<&str>) -> Planned {
        let mut groups = Vec::new();
        for mut group in std::mem::take(&mut self.plan.groups) {
            if group.uses_cluster() {
                let why = match (unavailable, &self.cluster, &self.nodes) {
                    (Some(why), _, _) => Some(format!("kubernetes is not usable here: {why}")),
                    (None, Some(Err(why)), _) | (None, _, Some(Err(why))) => {
                        Some(format!("cannot read the cluster: {why}"))
                    }
                    (None, Some(Ok(_)), Some(Ok(nodes))) => {
                        let members: Vec<&Member> = group.members.iter().collect();
                        let mut why = roll::cluster_refusals(nodes, &members);
                        if group.etcd() && why.is_empty() {
                            match &self.etcd {
                                Some(Ok(pods)) => why.extend(roll::etcd_unhealthy(nodes, pods)),
                                Some(Err(e)) => why.push(format!("cannot read etcd: {e}")),
                                None => why.push("etcd was not asked".to_owned()),
                            }
                        }
                        (!why.is_empty()).then(|| why.join("; "))
                    }
                    _ => Some("the cluster was not asked".to_owned()),
                };
                if let Some(why) = why {
                    for m in &group.members {
                        self.skipped.push((
                            m.name.clone(),
                            format!("not rolled with {}: {why}", group.label()),
                        ));
                    }
                    continue;
                }
                if let Some(Ok(nodes)) = &self.nodes {
                    for m in &mut group.members {
                        if m.node == OwnNode::Shared && !nodes.iter().any(|n| n.name == m.name) {
                            m.node = OwnNode::Absent;
                        }
                    }
                }
            }
            groups.push(PlannedGroup { group });
        }
        self.skipped.sort();
        let cluster = groups
            .iter()
            .any(|g| g.group.uses_cluster())
            .then(|| match &self.cluster {
                Some(Ok(c)) => Some(c.clone()),
                _ => None,
            })
            .flatten();
        let ungrouped_nodes = ungrouped(self.nodes.as_ref(), &groups, &self.plan.free);
        let tree_warnings = auspex_domain::preflight::tree_warnings(match &self.tree {
            Some(Ok(t)) => Ok(t),
            Some(Err(why)) => Err(why.as_str()),
            None => Err("the fleet repository was not looked at"),
        });
        // Counted over the plan as it is left, after the cluster's refusals.
        let uncompared = groups
            .iter()
            .flat_map(|g| g.group.members.iter().map(|m| &m.name))
            .chain(&self.plan.free)
            .filter(|n| self.uncompared.contains(*n))
            .count();
        Planned {
            groups,
            free: self.plan.free,
            skipped: self.skipped,
            tags: self.tags,
            outside: self.outside,
            parallel: self.parallel,
            ready_timeout_seconds: self.ready_timeout_seconds,
            poll_interval_seconds: self.poll_interval_seconds,
            cluster,
            tree_warnings,
            tree: self.tree,
            ungrouped_nodes,
            uncompared,
            generation: self.generation,
        }
    }
}

/// A machine that is a node of the cluster and rolls with no group, or only in a group that does
/// not use the cluster, would go out of service beside the cluster group's machine, which is what
/// the group exists to prevent. The node list is already in hand, so say so.
fn ungrouped(
    nodes: Option<&Result<Vec<Node>, String>>,
    groups: &[PlannedGroup],
    free: &[String],
) -> Vec<(String, Option<String>)> {
    match nodes {
        Some(Ok(nodes)) if groups.iter().any(|g| g.group.uses_cluster()) => {
            let is_node = |name: &str| nodes.iter().any(|n| n.name == name);
            let mut found: Vec<(String, Option<String>)> = groups
                .iter()
                .filter(|g| !g.group.uses_cluster())
                .flat_map(|g| {
                    g.group
                        .members
                        .iter()
                        .filter(|m| is_node(&m.name))
                        .map(|m| (m.name.clone(), Some(g.group.label())))
                })
                .chain(
                    free.iter()
                        .filter(|f| is_node(f))
                        .map(|f| (f.clone(), None)),
                )
                .collect();
            found.sort();
            found
        }
        _ => Vec::new(),
    }
}

/// Whether `row`'s machine has an update pending, as the status badges say.
fn update_pending(row: &super::Row) -> bool {
    use auspex_domain::status::{Badge, MachineFacts, machine_status};
    let error = row.target.as_ref().err().map(|e| e.error.to_string());
    let facts = MachineFacts {
        target_error: error.as_deref(),
        ..row.facts(auspex_domain::status::Outstanding::default())
    };
    machine_status(&facts)
        .badges
        .contains(&Badge::UpdatePending)
}

const UPDATE_USAGE: &str =
    "usage: :update tag=<tag>… [parallel=<1..16>] (act mode; U updates every pending machine)";

/// The words after `:update`: the tags, and the number at once if one is given. Unknown and
/// repeated words are refused, never ignored.
fn parse_update(words: &[String]) -> Result<(Vec<String>, Option<usize>), String> {
    let mut tags: Vec<String> = Vec::new();
    let mut parallel = None;
    for word in words {
        let word = sanitize_line(word);
        if let Some(n) = word.strip_prefix("parallel=") {
            if parallel.is_some() {
                return Err("parallel= is given twice".to_owned());
            }
            let digits = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
            let n = digits
                .then(|| n.parse::<usize>().ok())
                .flatten()
                .filter(|n| (1..=MAX_PARALLEL).contains(n))
                .ok_or_else(|| format!("not a number of machines: {word} (1..{MAX_PARALLEL})"))?;
            parallel = Some(n);
        } else if word.starts_with("tag=") {
            let tag = parse_filter(std::slice::from_ref(&word))?;
            if tag.iter().any(|t| tags.contains(t)) {
                return Err(format!("{word} is given twice"));
            }
            tags.extend(tag);
        } else {
            return Err(format!("not a word of :update: {word}. {UPDATE_USAGE}"));
        }
    }
    Ok((tags, parallel))
}

/// `:update …`.
pub(super) fn command(model: &mut Model, words: &[String]) -> Command<Effect, Event> {
    model.view.notice = None;
    if words.is_empty() {
        return model.notice(UPDATE_USAGE);
    }
    match parse_update(words) {
        Ok((tags, parallel)) => request(model, tags, parallel),
        Err(why) => model.notice(why),
    }
}

/// The pending machines of one run.
struct Selection<'a> {
    candidates: Vec<Candidate<'a>>,
    /// Left alone, and why.
    skipped: Vec<(String, String)>,
    /// How many are not among the run's tags.
    outside: usize,
}

/// Sorts the machines with an update pending: `tagged` are the rows the run is about.
fn select<'a>(
    model: &'a Model,
    config: &Config,
    frozen: &BTreeSet<&str>,
    tagged: &[usize],
) -> Selection<'a> {
    let mut candidates = Vec::new();
    let mut skipped = Vec::new();
    let mut outside = 0;
    for (index, row) in model.rows.iter().enumerate() {
        if !update_pending(row) {
            continue;
        }
        let name = row.machine.name.as_str();
        if !tagged.contains(&index) {
            outside += 1;
        } else if frozen.contains(name) {
            skipped.push((name.to_owned(), "frozen".to_owned()));
        } else if config.public_machines.contains(name) {
            skipped.push((
                name.to_owned(),
                "marked public: its name has to be typed, so update it with u".to_owned(),
            ));
        } else if let Err(why) = check(model, ActionKind::Update, name) {
            skipped.push((name.to_owned(), why));
        } else if let lockouts @ [_, ..] = access::cached_lockouts(model, name).as_slice() {
            // A lockout-class change is confirmed by name, which only `u` can ask for.
            skipped.push((
                name.to_owned(),
                format!(
                    "lockout risk: {}: update it with u, which asks for its name",
                    lockouts.join("; ")
                ),
            ));
        } else {
            candidates.push(Candidate {
                name,
                tags: &row.machine.tags,
            });
        }
    }
    Selection {
        candidates,
        skipped,
        outside,
    }
}

/// Why a group with a built-in tag may not be rolled: the machines of it, anywhere in the fleet,
/// that are not known to be up. They may be down, and one more out can cost the quorum.
fn silent(model: &Model, group: &Group) -> Option<String> {
    use auspex_domain::observe::ProbeOutcome;
    if !group.joined {
        return None;
    }
    let [mut silent, mut waiting, mut untargeted]: [Vec<&str>; 3] = Default::default();
    for row in &model.rows {
        let name = row.machine.name.as_str();
        if !group.fleet.iter().any(|f| f == name) {
            continue;
        }
        match &row.probe {
            Some(ProbeOutcome::Observed(_)) => {}
            _ if row.target.is_err() => untargeted.push(name),
            None => waiting.push(name),
            Some(_) => silent.push(name),
        }
    }
    let mut why = Vec::new();
    if !silent.is_empty() {
        why.push(format!(
            "no answer to the last probe from {}",
            silent.join(", ")
        ));
    }
    for name in waiting {
        why.push(format!("{name} is still being probed"));
    }
    for name in untargeted {
        why.push(format!("{name} has no usable ssh target"));
    }
    (!why.is_empty()).then(|| why.join("; "))
}

/// The rolling groups and free machines of a run over `candidates`. A built-in group with a silent
/// machine is taken out, its machines added to `skipped`.
fn groups(
    model: &Model,
    config: &Config,
    candidates: &[Candidate<'_>],
    skipped: &mut Vec<(String, String)>,
) -> roll::Plan {
    // Added here, after every shell's and file's say: the rules cannot be turned off, only given
    // other settings.
    let mut rules = config.rolling.rules.clone();
    for tag in ALWAYS_ROLLING {
        rules.entry(tag.to_owned()).or_default();
    }
    // The groups are the whole fleet's, cut down to the run's machines.
    let fleet: Vec<Candidate<'_>> = model
        .rows
        .iter()
        .map(|r| Candidate {
            name: r.machine.name.as_str(),
            tags: &r.machine.tags,
        })
        .collect();
    let run: BTreeSet<&str> = candidates.iter().map(|c| c.name).collect();
    let mut plan = roll::plan(&fleet, &run, &rules, &ALWAYS_ROLLING);
    plan.groups.retain(|group| {
        let Some(why) = silent(model, group) else {
            return true;
        };
        for m in &group.members {
            let why = format!("not rolled with {}: {why}", group.label());
            skipped.push((m.name.clone(), why));
        }
        false
    });
    plan
}

/// `U` (no tags, the configured number) and `:update`.
pub(super) fn request(
    model: &mut Model,
    tags: Vec<String>,
    parallel: Option<usize>,
) -> Command<Effect, Event> {
    model.view.notice = None;
    let Some(config) = model.config.clone() else {
        return model.notice("nothing is loaded yet");
    };
    if !config.allow_act {
        return model.notice("act mode is not available in this run");
    }
    if !model.act {
        return model.notice(ACT_MODE_OFF);
    }
    if model.roll_active() || model.lock_wait.is_some() {
        let text = format!("{} is already running", model.run_called());
        return model.notice(text);
    }
    if let Some(a) = model.action.as_ref().filter(|a| a.active()) {
        let text = format!("{} of {} is already running", article(a.kind), a.machine);
        return model.notice(text);
    }
    if model.freeze.rechecking() {
        return model.notice(model.freeze.rechecking_notice());
    }
    if model.inventory != super::Inventory::Loaded
        || model
            .outstanding
            .values()
            .any(|p| matches!(p, Pending::Inventory | Pending::Eval | Pending::EvalOne(_)))
    {
        return model.notice(super::act::REFRESH_RUNNING);
    }
    // The same answer `u` gives, once for everything: while it is unknown which machines are
    // frozen, updating "the rest" would update the one the operator froze.
    let view = super::view_freeze(model);
    let Some(frozen) = view.frozen() else {
        let why = view.unknown.as_deref().unwrap_or("unknown");
        return model.notice(format!(
            "which machines are frozen is unknown ({why}); not updating anything"
        ));
    };

    let all_tags: Vec<&[String]> = model
        .rows
        .iter()
        .map(|r| r.machine.tags.as_slice())
        .collect();
    if let Err(why) = check_known(&tags, &all_tags) {
        return model.notice(why);
    }
    // The machines `:filter` would show for these tags; every one when there is none.
    let tagged = machines_of(&arrange(&all_tags, &tags, &[]));
    let Selection {
        candidates,
        skipped,
        outside,
    } = select(model, &config, &frozen, &tagged);
    if candidates.is_empty() {
        let mut text = if tags.is_empty() {
            "no machine has an update that U can start".to_owned()
        } else {
            format!(
                "no machine tagged {} has an update that can be started",
                tags.join(" and ")
            )
        };
        if !skipped.is_empty() {
            let names: Vec<&str> = skipped.iter().map(|(n, _)| n.as_str()).collect();
            let _ = write!(text, " (left alone: {})", names.join(", "));
        }
        return model.notice(text);
    }
    let uncompared: BTreeSet<String> = candidates
        .iter()
        .filter(|c| config.access_check && !access::is_compared(model, c.name))
        .map(|c| c.name.to_owned())
        .collect();
    let mut skipped = skipped;
    let plan = groups(model, &config, &candidates, &mut skipped);
    let draft = Draft {
        uncompared,
        generation: model.generation,
        plan,
        skipped,
        tags,
        outside,
        parallel: parallel.unwrap_or(config.rolling.parallel).max(1),
        ready_timeout_seconds: config.rolling.ready_timeout_seconds,
        poll_interval_seconds: config.rolling.poll_interval_seconds,
        cluster: None,
        nodes: None,
        etcd: None,
        tree: None,
    };

    let mut commands = super::act::drop_confirm(model);
    let cluster = draft.plan.groups.iter().any(Group::uses_cluster)
        && config.rolling.kubernetes_unavailable.is_none();
    // Which cluster, then its nodes, then the repository: each look is its own request, and the
    // question opens when the last is in.
    commands.push(ask_stage(
        model,
        draft,
        if cluster { Stage::Context } else { Stage::Tree },
    ));
    Command::all(commands)
}

/// Opens the checking dialog for `stage` and asks the shell for what it needs.
fn ask_stage(model: &mut Model, draft: Draft, stage: Stage) -> Command<Effect, Event> {
    let id = model.fresh_id();
    let context = draft.context();
    let (flake, timeout_seconds) = model.config.as_ref().map_or_else(
        || (String::new(), 0),
        |c| (c.flake.clone(), c.preflight_timeout_seconds),
    );
    model.ask(Confirm::CheckingCluster {
        id,
        draft: Box::new(draft),
        stage,
    });
    let asked = match stage {
        Stage::Context | Stage::Nodes | Stage::Etcd => Command::request_from_shell(KubeRequest {
            id,
            log: None,
            context,
            op: match stage {
                Stage::Context => KubeOp::Context,
                Stage::Nodes => KubeOp::Nodes,
                _ => KubeOp::EtcdPods,
            },
        })
        .then_send(move |answer| Event::KubeAnswered { id, answer }),
        Stage::Tree => Command::request_from_shell(TreeRequest {
            id,
            flake,
            timeout_seconds,
        })
        .then_send(move |answer| Event::TreeChecked { id, answer }),
    };
    Command::all([asked, render()])
}

/// Opens the question, or says there is nothing to roll.
fn open_question(model: &mut Model, planned: Planned) -> Command<Effect, Event> {
    if planned.machines() == 0 {
        let why: Vec<String> = planned
            .skipped
            .iter()
            .map(|(n, w)| format!("{n}: {w}"))
            .collect();
        return model.notice(format!("nothing to update: {}", why.join("; ")));
    }
    model.ask(Confirm::UpdateAll(Box::new(planned)));
    render()
}

/// What a look at the world answered, for [`stage_answered`].
enum Found<'a> {
    Kube(&'a KubeAnswer),
    Tree(&'a Result<TreeState, String>),
}

/// An answer to the plan's own questions. `None`: it is not the one the dialog waits for.
fn stage_answered(
    model: &mut Model,
    id: RequestId,
    found: &Found<'_>,
) -> Option<Command<Effect, Event>> {
    let Some(Confirm::CheckingCluster {
        id: waiting, stage, ..
    }) = &model.confirm
    else {
        return None;
    };
    if *waiting != id {
        return None;
    }
    let stage = *stage;
    let Some(Confirm::CheckingCluster { mut draft, .. }) = model.confirm.take() else {
        return None;
    };
    let unavailable = model
        .config
        .as_ref()
        .and_then(|c| c.rolling.kubernetes_unavailable.clone());
    match (stage, found) {
        (Stage::Context, Found::Kube(answer)) => {
            let cluster = match answer {
                Ok(KubeReply::Cluster(c)) => Ok(c.clone()),
                Ok(_) => Err(
                    "the shell answered the question which cluster with something else".to_owned(),
                ),
                Err(why) => Err(why.clone()),
            };
            let next = if cluster.is_ok() {
                Stage::Nodes
            } else {
                Stage::Tree
            };
            draft.cluster = Some(cluster);
            Some(ask_stage(model, *draft, next))
        }
        (Stage::Nodes, Found::Kube(answer)) => {
            draft.nodes = Some(match answer {
                Ok(KubeReply::Nodes(nodes)) => Ok(nodes.clone()),
                Ok(KubeReply::Cancelled) => Err("the request was cancelled".to_owned()),
                Ok(_) => Err("the shell answered a node list with something else".to_owned()),
                Err(why) => Err(why.clone()),
            });
            let next = if draft.plan.groups.iter().any(Group::etcd)
                && matches!(draft.nodes, Some(Ok(_)))
            {
                Stage::Etcd
            } else {
                Stage::Tree
            };
            Some(ask_stage(model, *draft, next))
        }
        (Stage::Etcd, Found::Kube(answer)) => {
            draft.etcd = Some(match answer {
                Ok(KubeReply::EtcdPods(pods)) => Ok(pods.clone()),
                Ok(KubeReply::Cancelled) => Err("the request was cancelled".to_owned()),
                Ok(_) => Err("the shell answered a pod list with something else".to_owned()),
                Err(why) => Err(why.clone()),
            });
            Some(ask_stage(model, *draft, Stage::Tree))
        }
        (Stage::Tree, Found::Tree(tree)) => {
            draft.tree = Some((*tree).clone());
            let planned = draft.finish(unavailable.as_deref());
            Some(open_question(model, planned))
        }
        // The shell answered something that was not asked at this stage: leave the dialog as
        // it was (it is cancelled by any key).
        _ => None,
    }
}

/// The fleet repository's answer, for the plan.
pub(super) fn tree_checked(
    model: &mut Model,
    id: RequestId,
    answer: &Result<TreeState, String>,
) -> Option<Command<Effect, Event>> {
    stage_answered(model, id, &Found::Tree(answer))
        .or_else(|| update_tree_answered(model, id, answer))
}

// ---------------------------------------------------------------------------------------
// The lock
// ---------------------------------------------------------------------------------------

/// What is waiting for the fleet's update lock, or for the last look at the fleet repository that
/// follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LockWait {
    /// A `u` of this machine, confirmed; `tree` is the fleet repository as its dialog showed it.
    Update {
        id: RequestId,
        machine: String,
        tree: Result<TreeState, String>,
    },
    /// A reboot of this machine, confirmed.
    Reboot { id: RequestId, machine: String },
    /// A preview of this pending system of this machine, confirmed.
    Preview {
        id: RequestId,
        machine: String,
        path: StorePath,
    },
    /// A rollback, confirmed.
    Rollback {
        id: RequestId,
        asked: super::rollback::Asked,
    },
    /// The lock for a `u` is held and the repository is being read once more: `id` is that
    /// request, `lock` the lock's. The update starts only if the tree is still as the dialog
    /// showed it.
    UpdateTree {
        id: RequestId,
        lock: RequestId,
        machine: String,
        tree: Result<TreeState, String>,
    },
    /// A `U`, confirmed.
    Roll {
        id: RequestId,
        planned: Box<Planned>,
    },
}

impl LockWait {
    const fn id(&self) -> RequestId {
        match self {
            Self::Update { id, .. }
            | Self::Reboot { id, .. }
            | Self::Preview { id, .. }
            | Self::Rollback { id, .. }
            | Self::UpdateTree { id, .. }
            | Self::Roll { id, .. } => *id,
        }
    }
}

fn lock_command(id: RequestId, what: String) -> Command<Effect, Event> {
    Command::request_from_shell(FleetLockRequest { id, what })
        .then_send(move |answer| Event::FleetLockAnswered { id, answer })
}

/// A `u` has passed every rule and the last look at the freeze file: take the fleet's lock, then
/// look at the fleet repository once more, then launch. `tree` is the repository as the dialog
/// the operator confirmed showed it.
pub(super) fn lock_for_update(
    model: &mut Model,
    machine: String,
    tree: Result<TreeState, String>,
) -> Command<Effect, Event> {
    let id = model.fresh_id();
    let what = format!("update {machine}");
    model.lock_wait = Some(LockWait::Update { id, machine, tree });
    Command::all([lock_command(id, what), render()])
}

/// A reboot has passed every rule and the last look at the freeze file: take the fleet's lock,
/// then ask for it.
pub(super) fn lock_for_reboot(model: &mut Model, machine: String) -> Command<Effect, Event> {
    let id = model.fresh_id();
    let what = format!("reboot {machine}");
    model.lock_wait = Some(LockWait::Reboot { id, machine });
    Command::all([lock_command(id, what), render()])
}

/// A preview was confirmed: take the fleet's lock, so that no other auspex updates the machine
/// while its dry run holds the switch lock there.
pub(super) fn lock_for_preview(
    model: &mut Model,
    machine: String,
    path: StorePath,
) -> Command<Effect, Event> {
    let id = model.fresh_id();
    let what = format!("preview {machine}");
    model.lock_wait = Some(LockWait::Preview { id, machine, path });
    Command::all([lock_command(id, what), render()])
}

/// A rollback has passed every rule and the last look at the freeze file.
pub(super) fn lock_for_rollback(
    model: &mut Model,
    asked: super::rollback::Asked,
) -> Command<Effect, Event> {
    let id = model.fresh_id();
    let what = format!("roll back {}", asked.machine);
    model.lock_wait = Some(LockWait::Rollback { id, asked });
    Command::all([lock_command(id, what), render()])
}

/// The shell's answer about the lock.
pub(super) fn lock_answered(
    model: &mut Model,
    id: RequestId,
    answer: &Result<(), String>,
) -> Command<Effect, Event> {
    let Some(wait) = model.lock_wait.take_if(|w| w.id() == id) else {
        return Command::done();
    };
    if let Err(why) = answer {
        let doing = match wait {
            LockWait::Reboot { .. } => "rebooting",
            LockWait::Preview { .. } => "previewing",
            LockWait::Rollback { .. } => "rolling back",
            _ => "updating",
        };
        return model.notice(format!("not {doing}: {why}"));
    }
    let unlock =
        || -> Command<Effect, Event> { Command::notify_shell(FleetUnlockRequest { id }).into() };
    // Quit while the lock was being taken: nothing is started on the way out.
    if model.view.quit || !model.act {
        return Command::all([unlock(), render()]);
    }
    match wait {
        LockWait::Rollback { asked, .. } => super::act::rollback_locked(model, asked, id),
        LockWait::Update { machine, tree, .. } => {
            // The world may have moved while the lock was taken: decided again.
            if let Err(why) = check(model, ActionKind::Update, &machine) {
                return Command::all([unlock(), model.notice(why)]);
            }
            // The last rule: `clan` deploys the tree as it is when it starts, and the dialog was
            // answered at some earlier time. The tree is read again, under the lock, and the
            // update starts only on the commit and the changes the dialog showed.
            let tree_id = model.fresh_id();
            let (flake, timeout_seconds) = model.config.as_ref().map_or_else(
                || (String::new(), 0),
                |c| (c.flake.clone(), c.preflight_timeout_seconds),
            );
            model.lock_wait = Some(LockWait::UpdateTree {
                id: tree_id,
                lock: id,
                machine,
                tree,
            });
            Command::all([
                Command::request_from_shell(TreeRequest {
                    id: tree_id,
                    flake,
                    timeout_seconds,
                })
                .then_send(move |answer| Event::TreeChecked {
                    id: tree_id,
                    answer,
                }),
                render(),
            ])
        }
        LockWait::Reboot { machine, .. } => super::act::reboot_locked(model, machine, id),
        LockWait::Preview { machine, path, .. } => {
            super::act::preview_locked(model, machine, path, id)
        }
        // Not the lock's answer: that is a tree look, which has its own.
        LockWait::UpdateTree { .. } => Command::done(),
        LockWait::Roll { planned, .. } => start(model, &planned, id),
    }
}

/// The repository as it is, read after the lock was taken for a `u`. `None`: `id` is not that
/// look.
fn update_tree_answered(
    model: &mut Model,
    id: RequestId,
    answer: &Result<TreeState, String>,
) -> Option<Command<Effect, Event>> {
    let LockWait::UpdateTree {
        lock,
        machine,
        tree,
        ..
    } = model.lock_wait.take_if(|w| w.id() == id)?
    else {
        return None;
    };
    let unlock = || -> Command<Effect, Event> {
        Command::notify_shell(FleetUnlockRequest { id: lock }).into()
    };
    if model.view.quit || !model.act {
        return Some(Command::all([unlock(), render()]));
    }
    let now = answer.as_ref().map_err(String::as_str);
    let planned = tree.as_ref().map_err(String::as_str);
    match auspex_domain::preflight::compare(planned, now) {
        auspex_domain::preflight::TreeChange::Moved(why) => {
            return Some(Command::all([
                unlock(),
                model.notice(format!("not updating {machine}: {why}")),
            ]));
        }
        // Said in the status bar: this update goes ahead on the commit alone.
        auspex_domain::preflight::TreeChange::CommitOnly(note) => {
            model.view.notice = Some(note);
        }
        auspex_domain::preflight::TreeChange::Same => {}
    }
    // The world may have moved while the tree was read: decided again, as at the lock.
    if let Err(why) = check(model, ActionKind::Update, &machine) {
        return Some(Command::all([unlock(), model.notice(why)]));
    }
    Some(super::act::launch_locked(model, machine, lock))
}

// ---------------------------------------------------------------------------------------
// The roll
// ---------------------------------------------------------------------------------------

fn log(run: RequestId, op: LogOp) -> Command<Effect, Event> {
    Command::notify_shell(LogRequest { run, op }).into()
}

fn say(run: RequestId, text: impl Into<String>) -> Command<Effect, Event> {
    log(run, LogOp::Line { text: text.into() })
}

/// The operator confirmed the plan: the fleet's lock is taken, and then the roll starts. The
/// world may have moved while the question was open, so the guards are decided again; each
/// machine is decided again at its turn anyway.
pub(super) fn confirmed(model: &mut Model, planned: &Planned) -> Command<Effect, Event> {
    if !model.act {
        return model.notice(ACT_MODE_OFF);
    }
    if model.roll_active()
        || model.lock_wait.is_some()
        || model
            .action
            .as_ref()
            .is_some_and(super::act::Action::active)
    {
        return model.notice("another action is already running");
    }
    if model.freeze.rechecking() {
        return model.notice(model.freeze.rechecking_notice());
    }
    // What was listed, and what keeps its machines apart, came from that read.
    if planned.generation != model.generation {
        return model.notice(format!(
            "the fleet was read again since the question: nothing is updated; ask again ({})",
            if planned.tags.is_empty() {
                "U"
            } else {
                ":update"
            }
        ));
    }
    let id = model.fresh_id();
    model.lock_wait = Some(LockWait::Roll {
        id,
        planned: Box::new(planned.clone()),
    });
    Command::all([lock_command(id, planned.what()), render()])
}

/// The lock is held: the roll starts.
fn start(model: &mut Model, planned: &Planned, lock: RequestId) -> Command<Effect, Event> {
    let run = model.fresh_id();
    let mut entries = BTreeMap::new();
    let mut order = Vec::new();
    let mut groups = Vec::new();
    let entry = |member: Member, group: Option<usize>| Entry {
        member,
        group,
        log: None,
        step: Step::Queued,
        path: None,
        before: None,
        baseline: Vec::new(),
        cordoned: false,
        drained: false,
        note: None,
    };
    for (index, planned_group) in planned.groups.iter().enumerate() {
        let group = &planned_group.group;
        groups.push(GroupRun {
            queue: group.members.iter().map(|m| m.name.clone()).collect(),
            busy: None,
            cluster: group.uses_cluster(),
            builtin: group.joined,
        });
        for m in &group.members {
            order.push(m.name.clone());
            entries.insert(m.name.clone(), entry(m.clone(), Some(index)));
        }
    }
    for name in &planned.free {
        order.push(name.clone());
        entries.insert(
            name.clone(),
            entry(
                Member {
                    name: name.clone(),
                    kubernetes: false,
                    drain: None,
                    etcd: false,
                    cluster: false,
                    node: OwnNode::Shared,
                },
                None,
            ),
        );
    }
    let mut roll = Roll {
        log: run,
        status: Status::Running,
        order,
        entries,
        groups,
        free: planned.free.iter().cloned().collect(),
        parallel: planned.parallel,
        halted: None,
        tags: planned.tags.clone(),
        ready_timeout_seconds: planned.ready_timeout_seconds,
        poll_interval_seconds: planned.poll_interval_seconds,
        context: planned.cluster.as_ref().map(|c| c.context.clone()),
        kubeconfig: planned.cluster.as_ref().map(|c| c.kubeconfig.clone()),
        tree_warnings: planned.tree_warnings.clone(),
        tree: planned.tree.clone(),
        lock,
        left_cordoned: Vec::new(),
        ids: BTreeMap::new(),
    };
    let mut out = vec![log(
        run,
        LogOp::Begin {
            title: planned.what(),
            group: true,
        },
    )];
    for line in planned.lines() {
        out.push(say(run, line));
    }
    advance(model, &mut roll, &mut out);
    model.roll = Some(roll);
    out.push(render());
    Command::all(out)
}

/// Starts whatever may start now, and ends the roll when nothing is left.
fn advance(model: &mut Model, roll: &mut Roll, out: &mut Vec<Command<Effect, Event>>) {
    while let Some(next) = roll.next_up() {
        begin(model, roll, &next, out);
    }
    if roll.active() && roll.all_ended() {
        finish(model, roll, out);
    }
}

fn words(tally: Counts) -> String {
    let Counts {
        done,
        refused,
        failed,
        skipped,
        cancelled,
    } = tally;
    format!(
        "{done} done, {refused} refused, {failed} failed, {skipped} skipped, \
         {cancelled} cancelled"
    )
}

fn finish(model: &mut Model, roll: &mut Roll, out: &mut Vec<Command<Effect, Event>>) {
    let quit = matches!(roll.status, Status::Stopping { quit: true });
    let stopped = roll.stopping();
    roll.status = Status::Ended;
    let tally = roll.tally();
    let totals = words(tally);
    let mut text = format!("{} over: {totals}", what(&roll.tags));
    if let Some(Halt {
        name, cancelled, ..
    }) = &roll.halted
    {
        let _ = if *cancelled {
            write!(text, "; stopped when the update of {name} was cancelled")
        } else {
            write!(text, "; stopped by the failure of {name}")
        };
    }
    if !roll.left_cordoned.is_empty() {
        let _ = write!(text, "; LEFT CORDONED: {}", roll.left_cordoned.join(", "));
    }
    // Told before the run is closed: closing it is what stops the shell's clock for it.
    if !stopped {
        out.extend(super::notify::rolled(tally, roll.tags.clone(), roll.log));
    }
    out.push(log(
        roll.log,
        LogOp::End {
            text: text.clone(),
            result: EndResult::Done,
        },
    ));
    out.push(Command::notify_shell(FleetUnlockRequest { id: roll.lock }).into());
    if quit {
        model.view.quit = true;
    } else {
        model.view.notice = Some(text);
    }
}

/// A machine's turn begins: its run in the Log tab, the guards, and the checks.
fn begin(model: &mut Model, roll: &mut Roll, name: &str, out: &mut Vec<Command<Effect, Event>>) {
    let run = model.fresh_id();
    if let Some(e) = roll.entries.get_mut(name) {
        e.log = Some(run);
        e.step = Step::Checking;
    }
    out.push(log(
        run,
        LogOp::Begin {
            title: format!("update {name}"),
            group: false,
        },
    ));
    out.push(say(roll.log, format!("{name}: starting")));
    // The guards `u` applies before it asks, decided now rather than at the `y`.
    let shown = check(model, ActionKind::Update, name)
        .and_then(|shown| not_yet(model, name).map_or(Ok(shown), Err));
    let shown = match shown {
        Ok(s) => s,
        Err(why) => {
            end_member(model, roll, name, Outcome::Refused(why), false, out);
            return;
        }
    };
    let (flake, timeout_seconds) = model.config.as_ref().map_or_else(
        || (String::new(), 0),
        |c| (c.flake.clone(), c.preflight_timeout_seconds),
    );
    let id = model.fresh_id();
    roll.ids.insert(id, name.to_owned());
    if let Some(e) = roll.entries.get_mut(name) {
        e.path = Some(shown.path.clone());
    }
    out.push(say(run, format!("checking {name} before the update")));
    out.push(
        Command::request_from_shell(PreflightRequest {
            id,
            machine: name.to_owned(),
            flake,
            store_path: shown.store_path,
            target: model.target_of(name),
            timeout_seconds,
        })
        .then_send(move |answer| Event::PreflightAnswered { id, answer }),
    );
}

/// The checks of the machine whose request was `id` are in. `None`: `id` is not the roll's.
pub(super) fn preflight_answered(
    model: &mut Model,
    id: RequestId,
    answer: &PreflightAnswer,
) -> Option<Command<Effect, Event>> {
    with_roll(model, id, |model, roll, name, out| {
        let (Some(entry), Some(run)) = (
            roll.entries.get(&name),
            roll.entries.get(&name).and_then(|e| e.log),
        ) else {
            return;
        };
        if entry.step != Step::Checking || roll.stopping() {
            return;
        }
        let asked = entry.path.clone();
        // The world may have moved while the shell looked: decided again, as `u` does at its `y`.
        let now = match check(model, ActionKind::Update, &name) {
            Ok(now) => now,
            Err(why) => return end_member(model, roll, &name, Outcome::Refused(why), false, out),
        };
        if asked.as_deref() != Some(now.path.as_str()) {
            return end_member(
                model,
                roll,
                &name,
                Outcome::Refused(
                    "its pending system changed while it was being checked".to_owned(),
                ),
                false,
                out,
            );
        }
        let review = review(model, &name, answer);
        if !review.refusals.is_empty() {
            return end_member(
                model,
                roll,
                &name,
                Outcome::Refused(review.refusals.join("; ")),
                false,
                out,
            );
        }
        if review.typed_confirmation {
            return end_member(
                model,
                roll,
                &name,
                Outcome::Refused("its name has to be typed to update it: use u on it".to_owned()),
                false,
                out,
            );
        }
        // The warnings about the fleet repository were shown in the plan the operator confirmed.
        // One that is not among them is news: someone changed the tree (or its upstream) since,
        // and `clan` deploys the tree as it is now. That machine is not updated on it.
        let now_tree = answer.tree.as_ref().map_err(String::as_str);
        let tree = auspex_domain::preflight::tree_warnings(now_tree);
        // (The warning that the changes could not be fingerprinted carries its reason, which can
        // differ between two looks; what it means for this turn is decided by `compare` below.)
        let is_news = |w: &&String| {
            !roll.tree_warnings.contains(w) && !auspex_domain::preflight::is_fingerprint_warning(w)
        };
        if let Some(new) = tree.iter().find(is_news) {
            return end_member(
                model,
                roll,
                &name,
                Outcome::Refused(format!(
                    "the fleet repository is not as the confirmed plan found it: {new}"
                )),
                false,
                out,
            );
        }
        // The same warnings are not the same tree: a pull, or a commit then pushed, leaves a
        // clean pushed tree clean and pushed, and the same files saved again leave their count and
        // their text as they were. The commit and a digest of the changes tell.
        let planned = roll
            .tree
            .as_ref()
            .map_or(Err("the fleet repository was not looked at"), |t| {
                t.as_ref().map_err(String::as_str)
            });
        match auspex_domain::preflight::compare(planned, now_tree) {
            auspex_domain::preflight::TreeChange::Same => {}
            auspex_domain::preflight::TreeChange::CommitOnly(note) => {
                out.push(say(run, format!("warning: {note}")));
            }
            auspex_domain::preflight::TreeChange::Moved(why) => {
                return end_member(model, roll, &name, Outcome::Refused(why), false, out);
            }
        }
        for w in review.warnings.iter().filter(|w| !tree.contains(w)) {
            out.push(say(run, format!("warning: {w}")));
        }
        start_baseline(model, roll, &name, out);
    })
}

/// A fresh probe, before anything is done to the machine: which units are already failed.
fn start_baseline(
    model: &mut Model,
    roll: &mut Roll,
    name: &str,
    out: &mut Vec<Command<Effect, Event>>,
) {
    let machine = model.rows.iter().find(|r| r.machine.name == name);
    let target = machine
        .and_then(|r| r.target.as_ref().ok())
        .map(|t| t.target.clone());
    let class = machine.map(|r| r.machine.class);
    let (Some(target), Some(class)) = (target, class) else {
        return end_member(
            model,
            roll,
            name,
            Outcome::Refused("it has no usable ssh target".to_owned()),
            false,
            out,
        );
    };
    let id = model.fresh_id();
    let generation = model.generation;
    roll.ids.insert(id, name.to_owned());
    if let Some(e) = roll.entries.get_mut(name) {
        e.step = Step::Baseline;
    }
    out.push(
        Command::request_from_shell(ProbeRequest {
            id,
            generation,
            machine: name.to_owned(),
            class,
            target,
        })
        .then_send(move |outcome| Event::ProbeAnswered {
            generation,
            id,
            outcome,
        }),
    );
}

/// The baseline probe of a machine of the roll is in. `None`: `id` is not the roll's.
pub(super) fn probed(
    model: &mut Model,
    id: RequestId,
    outcome: &auspex_domain::observe::ProbeOutcome,
) -> Option<Command<Effect, Event>> {
    with_roll(model, id, |model, roll, name, out| {
        if roll.entries.get(&name).map(|e| &e.step) != Some(&Step::Baseline) || roll.stopping() {
            return;
        }
        let run = roll.entries.get(&name).and_then(|e| e.log);
        // A machine that does not answer now is not one to start on: its health afterwards could
        // not be told from its health before.
        if !matches!(outcome, auspex_domain::observe::ProbeOutcome::Observed(_)) {
            let why = match outcome {
                auspex_domain::observe::ProbeOutcome::Unreachable { reason }
                | auspex_domain::observe::ProbeOutcome::Failed { reason } => reason.clone(),
                auspex_domain::observe::ProbeOutcome::Observed(_) => String::new(),
            };
            skip_silent_group(roll, &name, out);
            return end_member(
                model,
                roll,
                &name,
                Outcome::Refused(format!("it does not answer a probe at its turn: {why}")),
                false,
                out,
            );
        }
        let baseline = roll::failed_units(outcome).unwrap_or_default();
        if let (Some(run), false) = (run, baseline.is_empty()) {
            out.push(say(
                run,
                format!("already failed before the update: {}", baseline.join(", ")),
            ));
        }
        if let Some(e) = roll.entries.get_mut(&name) {
            e.baseline = baseline;
            if let auspex_domain::observe::ProbeOutcome::Observed(observed) = outcome {
                e.before.clone_from(&observed.current_system);
            }
        }
        if roll
            .entries
            .get(&name)
            .is_some_and(|e| e.member.uses_cluster())
        {
            start_reading(model, roll, &name, out);
        } else {
            proceed(model, roll, &name, out);
        }
    })
}

/// `name` does not answer at its turn: in a built-in group, the rest of the group is not updated
/// either. Nothing was done to it, so the other machines go on.
fn skip_silent_group(roll: &mut Roll, name: &str, out: &mut Vec<Command<Effect, Event>>) {
    let Some(g) = roll.entries.get(name).and_then(|e| e.group) else {
        return;
    };
    if !roll.groups[g].builtin {
        return;
    }
    let rest: Vec<String> = roll.groups[g].queue.drain(..).collect();
    for next in rest {
        let why = format!("not started: {name} of its group does not answer");
        finalize(roll, &next, Outcome::Skipped(why), out);
    }
}

/// The cluster's nodes, read again right before this machine's node may go out of service.
fn start_reading(
    model: &mut Model,
    roll: &mut Roll,
    name: &str,
    out: &mut Vec<Command<Effect, Event>>,
) {
    let id = model.fresh_id();
    roll.ids.insert(id, name.to_owned());
    let run = roll.entries.get(name).and_then(|e| e.log);
    if let Some(e) = roll.entries.get_mut(name) {
        e.step = Step::Reading;
    }
    out.push(
        Command::request_from_shell(KubeRequest {
            id,
            log: run,
            context: roll.context.clone(),
            op: KubeOp::Nodes,
        })
        .then_send(move |answer| Event::KubeAnswered { id, answer }),
    );
}

/// The etcd pods, read right before this machine's node may go out of service: the nodes were
/// just read and are fine, and `nodes` is what the pods are judged against.
fn start_reading_etcd(
    model: &mut Model,
    roll: &mut Roll,
    name: &str,
    nodes: Vec<Node>,
    out: &mut Vec<Command<Effect, Event>>,
) {
    let id = model.fresh_id();
    roll.ids.insert(id, name.to_owned());
    let run = roll.entries.get(name).and_then(|e| e.log);
    if let Some(e) = roll.entries.get_mut(name) {
        e.step = Step::ReadingEtcd(nodes);
    }
    out.push(
        Command::request_from_shell(KubeRequest {
            id,
            log: run,
            context: roll.context.clone(),
            op: KubeOp::EtcdPods,
        })
        .then_send(move |answer| Event::KubeAnswered { id, answer }),
    );
}

/// The drain, or the update itself.
fn proceed(model: &mut Model, roll: &mut Roll, name: &str, out: &mut Vec<Command<Effect, Event>>) {
    match roll.entries.get(name).and_then(|e| e.member.drain) {
        Some(timeout_seconds) => start_drain(model, roll, name, timeout_seconds, out),
        None => start_update(model, roll, name, out),
    }
}

fn start_drain(
    model: &mut Model,
    roll: &mut Roll,
    name: &str,
    timeout_seconds: u64,
    out: &mut Vec<Command<Effect, Event>>,
) {
    let id = model.fresh_id();
    roll.ids.insert(id, name.to_owned());
    let context = roll.context.clone();
    let Some(entry) = roll.entries.get_mut(name) else {
        return;
    };
    // `kubectl drain` cordons first and leaves the node cordoned if it fails: from here on the
    // node is ours (it was schedulable a moment ago: the cluster was just read).
    entry.cordoned = true;
    entry.drained = true;
    entry.step = Step::Draining { cancelling: false };
    let run = entry.log;
    if let Some(run) = run {
        out.push(say(
            run,
            format!("draining node {name} (kubectl's timeout {timeout_seconds}s)"),
        ));
    }
    out.push(
        Command::request_from_shell(KubeRequest {
            id,
            log: run,
            context,
            op: KubeOp::Drain {
                node: name.to_owned(),
                timeout_seconds,
            },
        })
        .then_send(move |answer| Event::KubeAnswered { id, answer }),
    );
}

fn start_update(
    model: &mut Model,
    roll: &mut Roll,
    name: &str,
    out: &mut Vec<Command<Effect, Event>>,
) {
    let id = model.fresh_id();
    let log = roll.entries.get(name).and_then(|e| e.log);
    let request = match super::act::action_request(model, ActionKind::Update, name, id, log) {
        Ok(r) => r,
        Err(why) => return end_member(model, roll, name, Outcome::Refused(why), false, out),
    };
    // A new update of the machine: what was offered is about the one before.
    out.extend(super::rollback::forget(model, name));
    roll.ids.insert(id, name.to_owned());
    if let Some(e) = roll.entries.get_mut(name) {
        e.step = Step::Updating;
    }
    out.push(
        Command::request_from_shell(request).then_send(move |end| Event::ActionEnded { id, end }),
    );
}

/// An update of the roll ended. `None`: `id` is not the roll's.
pub(super) fn action_ended(
    model: &mut Model,
    id: RequestId,
    end: &ActionEnd,
) -> Option<Command<Effect, Event>> {
    with_roll(model, id, |model, roll, name, out| {
        if roll.entries.get(&name).map(|e| &e.step) != Some(&Step::Updating) {
            return;
        }
        let describe = || {
            let mut text = end.result.label().to_owned();
            if let Some(code) = end.exit_code {
                let _ = write!(text, ", exit {code}");
            }
            if let Some(last) = end.summary.last() {
                let _ = write!(text, ": {last}");
            }
            if let Some(why) = &end.explanation {
                let _ = write!(text, ". {why}");
            }
            text
        };
        match end.result {
            ActionResult::Succeeded => {
                // What the update changed: probe and evaluate the machine again, whatever the
                // wait below finds.
                out.extend(super::act::refresh_machine(model, &name));
                await_deployed(model, roll, &name, false);
                start_wait(model, roll, &name, out);
            }
            // Nothing was started, so a drained node is given back.
            ActionResult::Refused => {
                let why = end.summary.last().cloned().unwrap_or_else(describe);
                end_member(model, roll, &name, Outcome::Refused(why), false, out);
            }
            // A failed deploy may have switched anyway: the row is refreshed, as for `u`, and a
            // drained node stays cordoned.
            ActionResult::Failed | ActionResult::TimedOut => {
                out.extend(super::act::refresh_machine(model, &name));
                await_deployed(model, roll, &name, true);
                watch(model, roll, &name, true, out);
                end_member(model, roll, &name, Outcome::Failed(describe()), true, out);
            }
            ActionResult::Cancelled => {
                out.extend(super::act::refresh_machine(model, &name));
                end_member(model, roll, &name, Outcome::Cancelled, true, out);
            }
        }
    })
}

/// After the refresh, which forgets an earlier one: the next probe of `name` says whether it
/// runs what its turn was to deploy.
fn await_deployed(model: &mut Model, roll: &Roll, name: &str, failed: bool) {
    let Some(entry) = roll.entries.get(name) else {
        return;
    };
    if let Some(action) = entry.log
        && let Some(confirmed) = entry.path.as_deref().and_then(|p| StorePath::new(p).ok())
    {
        let awaited = super::history::Awaited {
            action,
            confirmed,
            before: entry.before.clone(),
            failed,
        };
        model.deployed.insert(name.to_owned(), awaited);
    }
}

/// A turn that ended in failure after its update ran: the machine is watched, as after a `u`,
/// for the offer to roll it back.
fn watch(
    model: &mut Model,
    roll: &Roll,
    name: &str,
    failed: bool,
    out: &mut Vec<Command<Effect, Event>>,
) {
    let Some(entry) = roll.entries.get(name) else {
        return;
    };
    let Some(expect) = entry.path.as_deref().and_then(|p| StorePath::new(p).ok()) else {
        return;
    };
    out.extend(super::rollback::watch(
        model,
        super::rollback::Updated {
            machine: name.to_owned(),
            expect,
            before: entry.before.clone(),
            baseline: Some(entry.baseline.clone()),
            failed,
            stale: false,
        },
    ));
}

/// The update is over: wait for the machine to run the new system, have no new failed unit and
/// (Kubernetes) have its node `Ready` with a heartbeat newer than the update.
fn start_wait(
    model: &mut Model,
    roll: &mut Roll,
    name: &str,
    out: &mut Vec<Command<Effect, Event>>,
) {
    let Some(entry) = roll.entries.get(name) else {
        return;
    };
    let run = entry.log;
    // A member with no node of its own has nothing in the cluster to wait for.
    let own = entry.member.node != OwnNode::Absent;
    let node = (entry.member.kubernetes && own).then(|| name.to_owned());
    let etcd = entry.member.etcd && own;
    let baseline = entry.baseline.clone();
    let expect = entry.path.as_deref().and_then(|p| StorePath::new(p).ok());
    let machine = model.rows.iter().find(|r| r.machine.name == name);
    let target = machine
        .and_then(|r| r.target.as_ref().ok())
        .map(|t| t.target.clone());
    let class = machine.map(|r| r.machine.class);
    let (Some(expect), Some(target), Some(class)) = (expect, target, class) else {
        return end_member(
            model,
            roll,
            name,
            Outcome::Failed("updated, but there is nothing to check its health against".to_owned()),
            true,
            out,
        );
    };
    let id = model.fresh_id();
    roll.ids.insert(id, name.to_owned());
    let context = roll.context.clone();
    if let Some(e) = roll.entries.get_mut(name) {
        e.step = Step::Waiting;
    }
    if let Some(run) = run {
        out.push(say(
            run,
            format!(
                "updated; waiting for {name} to be healthy{} (up to {}s)",
                if node.is_some() && etcd {
                    " and its node Ready, with a heartbeat after the update, and its etcd Ready"
                } else if node.is_some() {
                    " and its node Ready, with a heartbeat after the update"
                } else {
                    ""
                },
                roll.ready_timeout_seconds
            ),
        ));
    }
    out.push(
        Command::request_from_shell(AwaitRequest {
            id,
            log: run,
            machine: name.to_owned(),
            class,
            target,
            expect,
            node,
            etcd,
            context,
            baseline,
            timeout_seconds: roll.ready_timeout_seconds,
            poll_seconds: roll.poll_interval_seconds,
        })
        .then_send(move |answer| Event::AwaitAnswered { id, answer }),
    );
}

/// The wait for health ended. `None`: `id` is not the roll's.
pub(super) fn awaited(
    model: &mut Model,
    id: RequestId,
    answer: &AwaitAnswer,
) -> Option<Command<Effect, Event>> {
    with_roll(model, id, |model, roll, name, out| {
        if roll.entries.get(&name).map(|e| &e.step) != Some(&Step::Waiting) {
            return;
        }
        match answer {
            Ok(()) => end_member(model, roll, &name, Outcome::Done, false, out),
            // The machine took the update and is not well: its node is not put back in service.
            Err(why) => {
                watch(model, roll, &name, false, out);
                end_member(
                    model,
                    roll,
                    &name,
                    Outcome::Failed(format!("not healthy after the update: {why}")),
                    true,
                    out,
                );
            }
        }
    })
}

/// A call to the cluster ended: the plan's looks at it, or a read, drain or uncordon of the roll.
#[expect(
    clippy::too_many_lines,
    reason = "one arm per step a call to the cluster can answer for; split, it stops reading as the machine's turn"
)]
pub(super) fn kube_answered(
    model: &mut Model,
    id: RequestId,
    answer: &KubeAnswer,
) -> Option<Command<Effect, Event>> {
    if let Some(command) = stage_answered(model, id, &Found::Kube(answer)) {
        return Some(command);
    }
    with_roll(model, id, |model, roll, name, out| {
        let Some(step) = roll.entries.get(&name).map(|e| e.step.clone()) else {
            return;
        };
        match step {
            Step::Reading => {
                if roll.stopping() {
                    return;
                }
                let nodes = match answer {
                    Ok(KubeReply::Nodes(nodes)) => nodes,
                    Ok(_) => {
                        return end_member(
                            model,
                            roll,
                            &name,
                            Outcome::Failed("the cluster could not be read before it".to_owned()),
                            false,
                            out,
                        );
                    }
                    Err(why) => {
                        return end_member(
                            model,
                            roll,
                            &name,
                            Outcome::Failed(format!(
                                "the cluster could not be read before it: {why}"
                            )),
                            false,
                            out,
                        );
                    }
                };
                if !roll::leases_read(nodes)
                    && let Some(run) = roll.entries.get(&name).and_then(|e| e.log)
                {
                    // `cluster_unhealthy` cannot tell a silent kubelet without them: said, so a
                    // roll that went ahead on a cluster nobody could vouch for is not a mystery.
                    out.push(say(
                        run,
                        format!(
                            "{name}: the node leases could not be read, so whether a kubelet has \
                             gone silent was not checked"
                        ),
                    ));
                }
                let mut why = roll::cluster_unhealthy(nodes);
                let listed = nodes.iter().any(|n| n.name == name);
                if let Some(e) = roll.entries.get_mut(&name) {
                    match (e.member.node, listed) {
                        // Its node is there after all: checked and waited for like the others.
                        (OwnNode::Absent, true) => e.member.node = OwnNode::Shared,
                        (OwnNode::Required | OwnNode::Shared, false) => {
                            why.push(format!("{name} is not a node of the cluster"));
                        }
                        _ => {}
                    }
                }
                if why.is_empty() {
                    if roll.entries.get(&name).is_some_and(|e| e.member.etcd) {
                        start_reading_etcd(model, roll, &name, nodes.clone(), out);
                    } else {
                        proceed(model, roll, &name, out);
                    }
                } else {
                    // A cluster that is already short of a node is not the moment to take
                    // another out: not this machine's refusal but the run's stop.
                    end_member(
                        model,
                        roll,
                        &name,
                        Outcome::Failed(format!("the cluster is not healthy: {}", why.join("; "))),
                        false,
                        out,
                    );
                }
            }
            Step::ReadingEtcd(nodes) => {
                if roll.stopping() {
                    return;
                }
                let why = match answer {
                    Ok(KubeReply::EtcdPods(pods)) => {
                        let why = roll::etcd_unhealthy(&nodes, pods);
                        if why.is_empty() {
                            return proceed(model, roll, &name, out);
                        }
                        format!("etcd is not healthy: {}", why.join("; "))
                    }
                    Ok(_) => "etcd could not be read before it".to_owned(),
                    Err(why) => format!("etcd could not be read before it: {why}"),
                };
                // Another member out of service while one is down can cost the quorum: the
                // run's stop, as for a sick cluster.
                end_member(model, roll, &name, Outcome::Failed(why), false, out);
            }
            Step::Draining { cancelling } => {
                // A quit or another machine's failure asked the drain to stop, however it then
                // ended: the update has not started, so the node is given back, and it is not a
                // failure of its own.
                let stopped = cancelling || roll.stopping();
                let outcome = match answer {
                    Ok(KubeReply::Done) if !stopped => {
                        if let Some(run) = roll.entries.get(&name).and_then(|e| e.log) {
                            out.push(say(run, format!("{name} is drained")));
                        }
                        return start_update(model, roll, &name, out);
                    }
                    answer if stopped || matches!(answer, Ok(KubeReply::Cancelled)) => roll
                        .halted
                        .as_ref()
                        .map_or(Outcome::Cancelled, |h| Outcome::Skipped(h.reason.clone())),
                    Ok(_) => Outcome::Failed(
                        "drain failed: kubectl answered with something else".to_owned(),
                    ),
                    Err(why) => Outcome::Failed(format!("drain failed: {why}")),
                };
                end_member(model, roll, &name, outcome, false, out);
            }
            Step::Uncordoning { then } => {
                let uncordoned = matches!(answer, Ok(KubeReply::Done));
                if let Some(e) = roll.entries.get_mut(&name) {
                    e.cordoned = !uncordoned;
                }
                if uncordoned {
                    if let Some(run) = roll.entries.get(&name).and_then(|e| e.log) {
                        out.push(say(run, format!("{name} is uncordoned")));
                    }
                    return finalize(roll, &name, then, out);
                }
                let why = match answer {
                    Err(why) => why.clone(),
                    _ => "the request was cancelled".to_owned(),
                };
                let by_hand = format!("{} uncordon {name}", roll.kubectl_prefix());
                roll.left_cordoned.push(name.clone());
                let note = format!(
                    "node {name} may still be cordoned: could not uncordon it ({why}); uncordon \
                     it by hand ({by_hand})"
                );
                if let Some(e) = roll.entries.get_mut(&name) {
                    e.note = Some(note);
                }
                let outcome = match then {
                    Outcome::Done => {
                        Outcome::Failed("updated, but its node was not uncordoned".to_owned())
                    }
                    Outcome::Failed(f) => Outcome::Failed(f),
                    Outcome::Cancelled => Outcome::Failed("cancelled".to_owned()),
                    other => Outcome::Failed(other.line()),
                };
                finalize(roll, &name, outcome, out);
            }
            _ => {}
        }
    })
}

/// Ends machine `name` as `outcome`. A node auspex cordoned is uncordoned first, unless `keep`:
/// the update or the wait failed, the machine may be broken, and it stays cordoned, said in the
/// outcome with the command that gives it back.
fn end_member(
    model: &mut Model,
    roll: &mut Roll,
    name: &str,
    outcome: Outcome,
    keep: bool,
    out: &mut Vec<Command<Effect, Event>>,
) {
    let cordoned = roll.entries.get(name).is_some_and(|e| e.cordoned);
    if cordoned {
        // Before the uncordon, so that nothing starts while a failed machine's node is given back,
        // and before a cancel is written down as the failure it leaves behind.
        halt(roll, name, &outcome, out);
    }
    if !cordoned {
        return finalize(roll, name, outcome, out);
    }
    if keep {
        let by_hand = format!("{} uncordon {name}", roll.kubectl_prefix());
        let note = format!("node {name} is left cordoned (the machine may be broken): {by_hand}");
        roll.left_cordoned.push(name.to_owned());
        if let Some(e) = roll.entries.get_mut(name) {
            e.note = Some(note);
        }
        let outcome = match outcome {
            Outcome::Cancelled => Outcome::Failed("cancelled".to_owned()),
            other => other,
        };
        return finalize(roll, name, outcome, out);
    }
    let id = model.fresh_id();
    roll.ids.insert(id, name.to_owned());
    let run = roll.entries.get(name).and_then(|e| e.log);
    let context = roll.context.clone();
    if let Some(e) = roll.entries.get_mut(name) {
        e.step = Step::Uncordoning { then: outcome };
    }
    if let Some(run) = run {
        out.push(say(run, format!("uncordoning node {name}")));
    }
    out.push(
        Command::request_from_shell(KubeRequest {
            id,
            log: run,
            context,
            op: KubeOp::Uncordon {
                node: name.to_owned(),
            },
        })
        .then_send(move |answer| Event::KubeAnswered { id, answer }),
    );
}

/// The first failure of the run: nothing more of it starts, and what has not begun its update is
/// taken out of its turn. A quit has its own reason for those, so it is left to [`stop`].
fn halt(roll: &mut Roll, name: &str, outcome: &Outcome, out: &mut Vec<Command<Effect, Event>>) {
    let (cancelled, reason) = match outcome {
        Outcome::Failed(why) => (false, format!("not started: {name} failed ({why})")),
        Outcome::Cancelled => (
            true,
            format!("not started: the update of {name} was cancelled"),
        ),
        _ => return,
    };
    if roll.status != Status::Running || roll.halted.is_some() {
        return;
    }
    roll.halted = Some(Halt {
        name: name.to_owned(),
        cancelled,
        reason: reason.clone(),
    });
    let mut queued: Vec<String> = Vec::new();
    for g in &mut roll.groups {
        queued.extend(g.queue.drain(..));
    }
    queued.extend(roll.free.drain(..));
    let what = if cancelled { "was cancelled" } else { "failed" };
    out.push(say(
        roll.log,
        format!("{name} {what}: nothing more of this run is started"),
    ));
    for next in queued {
        finalize(roll, &next, Outcome::Skipped(reason.clone()), out);
    }
    let others: Vec<String> = roll
        .entries
        .keys()
        .filter(|n| *n != name)
        .cloned()
        .collect();
    for other in others {
        withdraw(roll, &other, Outcome::Skipped(reason.clone()), out);
    }
}

/// Cancels what is outstanding for `name`.
fn cancel_requests(roll: &Roll, name: &str, out: &mut Vec<Command<Effect, Event>>) {
    for (id, _) in roll.ids.iter().filter(|(_, n)| *n == name) {
        out.push(Command::notify_shell(CancelRequest { id: *id }).into());
    }
}

/// Takes `name` out of its turn if its update has not begun: what stops a run, a quit or a
/// failure, does the same to it. Checks and reads are dropped by the shell without an answer (or
/// answered after the machine has ended, which is then ignored), so it ends now, as `outcome`. A
/// drain answers its cancellation: the machine ends, uncordoned, when it does.
fn withdraw(roll: &mut Roll, name: &str, outcome: Outcome, out: &mut Vec<Command<Effect, Event>>) {
    match roll.entries.get(name).map(|e| &e.step) {
        Some(Step::Checking | Step::Baseline | Step::Reading | Step::ReadingEtcd(_)) => {
            cancel_requests(roll, name, out);
            finalize(roll, name, outcome, out);
        }
        Some(Step::Draining { cancelling: false }) => {
            cancel_requests(roll, name, out);
            if let Some(e) = roll.entries.get_mut(name) {
                e.step = Step::Draining { cancelling: true };
            }
        }
        _ => {}
    }
}

/// The machine is over: its line in the roll's run, its own run closed, and, when it failed, the
/// machines not yet started skipped.
fn finalize(roll: &mut Roll, name: &str, outcome: Outcome, out: &mut Vec<Command<Effect, Event>>) {
    let Some(entry) = roll.entries.get_mut(name) else {
        return;
    };
    // The failure as the others are told it, and as the machine's own lines say it.
    let reason = outcome.clone();
    let outcome = match (outcome, entry.note.take()) {
        (Outcome::Failed(why), Some(note)) => Outcome::Failed(format!("{why}; {note}")),
        (outcome, _) => outcome,
    };
    let mut line = outcome.line();
    if entry.drained {
        line.push_str(" [node drained first]");
    }
    let result = outcome.result();
    entry.step = Step::Ended(outcome);
    let (group, run) = (entry.group, entry.log);
    roll.ids.retain(|_, n| n != name);
    out.push(say(roll.log, format!("{name}: {line}")));
    if let Some(run) = run {
        out.push(log(run, LogOp::End { text: line, result }));
    }
    // Only the machine whose turn it is frees the group: another member may still be running
    // (a quit ends the queued ones while one is being stopped).
    if let Some(g) = group
        && roll.groups[g].busy.as_deref() == Some(name)
    {
        roll.groups[g].busy = None;
    }
    halt(roll, name, &reason, out);
}

/// Runs `f` for the machine whose request `id` was, with the roll taken out of the model so both
/// can be used, then starts what may start. `None` when `id` is not the roll's.
fn with_roll(
    model: &mut Model,
    id: RequestId,
    f: impl FnOnce(&mut Model, &mut Roll, String, &mut Vec<Command<Effect, Event>>),
) -> Option<Command<Effect, Event>> {
    let name = model.roll.as_ref()?.ids.get(&id)?.clone();
    let mut roll = model.roll.take()?;
    roll.ids.remove(&id);
    let mut out = Vec::new();
    f(model, &mut roll, name, &mut out);
    advance(model, &mut roll, &mut out);
    model.roll = Some(roll);
    out.push(render());
    Some(Command::all(out))
}

// ---------------------------------------------------------------------------------------
// Quitting
// ---------------------------------------------------------------------------------------

/// The quit question while a roll runs.
pub(super) fn quit_question(roll: &Roll) -> String {
    let running = roll.running_names();
    let doing = if running.is_empty() {
        "waiting for its turn".to_owned()
    } else {
        running.join(", ")
    };
    format!(
        "{} is running ({} of {} over; now: {doing}); quit and stop it? \
         Nothing new starts and running updates are cancelled; a node drained but not yet \
         updated is uncordoned, a node whose update was stopped stays cordoned and is named \
         (an activation already under way on a machine may complete) y/N",
        roll.called(),
        roll.entries
            .values()
            .filter(|e| matches!(e.step, Step::Ended(_)))
            .count(),
        roll.entries.len()
    )
}

/// Stops the roll: nothing new starts and running work is cancelled. A node drained but not yet
/// updated is uncordoned before its machine ends; one whose update was under way stays cordoned,
/// said in the log. With `quit`, [`ViewModel::quit`](crate::ViewModel::quit) becomes true when the
/// last machine has ended.
pub(super) fn stop(model: &mut Model, quit: bool) -> Vec<Command<Effect, Event>> {
    let Some(mut roll) = model.roll.take() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if roll.active() {
        roll.status = Status::Stopping { quit };
        out.push(say(roll.log, "stopping: the operator quit"));
        let names: Vec<String> = roll.entries.keys().cloned().collect();
        for name in names {
            match roll.entries[&name].step {
                Step::Queued => {
                    roll.free.retain(|n| *n != name);
                    for g in &mut roll.groups {
                        g.queue.retain(|n| *n != name);
                    }
                    finalize(
                        &mut roll,
                        &name,
                        Outcome::Skipped("the operator quit before its turn".to_owned()),
                        &mut out,
                    );
                }
                // The wait follows an update: its node is already ours and the machine already
                // changed, so it stays cordoned.
                Step::Waiting => {
                    cancel_requests(&roll, &name, &mut out);
                    roll.ids.retain(|_, n| *n != name);
                    end_member(model, &mut roll, &name, Outcome::Cancelled, true, &mut out);
                }
                // The update answers its cancellation: the machine ends when it does.
                Step::Updating => cancel_requests(&roll, &name, &mut out),
                _ => withdraw(&mut roll, &name, Outcome::Cancelled, &mut out),
            }
        }
        advance(model, &mut roll, &mut out);
    }
    model.roll = Some(roll);
    out
}

/// A second quit while the first is still stopping the roll: leave now, cancelling even the
/// uncordons. The shell then uncordons what is still registered as cordoned by auspex, within a
/// bound, and says which nodes it could not.
pub(super) fn force(model: &mut Model) -> Vec<Command<Effect, Event>> {
    let Some(roll) = model.roll.as_mut() else {
        return Vec::new();
    };
    roll.ids
        .keys()
        .map(|id| Command::notify_shell(CancelRequest { id: *id }).into())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which machines count as auspex's doing. Looked at here: a refresh is refused while a roll
    /// runs, so no event shows the difference between a queued machine and one left alone.
    #[test]
    fn touched_leaves_out_the_machines_the_roll_left_alone() {
        let entry = |name: &str, step: Step, drained: bool| {
            let member = Member {
                name: name.to_owned(),
                kubernetes: true,
                drain: None,
                etcd: false,
                cluster: true,
                node: OwnNode::Required,
            };
            let entry = Entry {
                member,
                group: None,
                log: None,
                step,
                path: None,
                baseline: Vec::new(),
                before: None,
                cordoned: false,
                drained,
                note: None,
            };
            (name.to_owned(), entry)
        };
        let refused = || Step::Ended(Outcome::Refused(String::new()));
        let roll = Roll {
            log: RequestId(1),
            status: Status::Running,
            order: Vec::new(),
            entries: BTreeMap::from([
                entry("checking", Step::Checking, false),
                entry("done", Step::Ended(Outcome::Done), false),
                entry("refused-after-drain", refused(), true),
                entry("queued", Step::Queued, false),
                entry("refused", refused(), false),
                entry(
                    "skipped",
                    Step::Ended(Outcome::Skipped(String::new())),
                    false,
                ),
            ]),
            groups: Vec::new(),
            free: VecDeque::new(),
            parallel: 1,
            halted: None,
            tags: Vec::new(),
            ready_timeout_seconds: 1,
            poll_interval_seconds: 1,
            context: None,
            kubeconfig: None,
            tree_warnings: Vec::new(),
            tree: None,
            lock: RequestId(2),
            left_cordoned: Vec::new(),
            ids: BTreeMap::new(),
        };
        let touched: Vec<String> = roll.touched().collect();
        assert_eq!(touched, ["checking", "done", "refused-after-drain"]);
    }

    /// No event gets here: any key closes the question before another lock can be asked for. The
    /// guard stands on its own all the same, and only this looks at it.
    #[test]
    fn the_y_is_refused_while_another_lock_is_being_taken() {
        let planned = Planned {
            groups: Vec::new(),
            free: vec!["luna".to_owned()],
            skipped: Vec::new(),
            tags: Vec::new(),
            outside: 0,
            parallel: 1,
            ready_timeout_seconds: 1,
            poll_interval_seconds: 1,
            cluster: None,
            tree_warnings: Vec::new(),
            tree: None,
            ungrouped_nodes: Vec::new(),
            uncompared: 0,
            generation: Generation::default(),
        };
        let mut model = Model {
            act: true,
            lock_wait: Some(LockWait::Reboot {
                id: RequestId(7),
                machine: "sol".to_owned(),
            }),
            ..Model::default()
        };
        let _ = confirmed(&mut model, &planned);
        assert_eq!(
            model.view.notice.as_deref(),
            Some("another action is already running")
        );
        assert!(matches!(model.lock_wait, Some(LockWait::Reboot { .. })));
    }
}
