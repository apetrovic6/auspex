//! Fulfilling the core's effects: the one place every `Effect` meets its adapter.
//!
//! `Shell::fulfil` matches every variant, exhaustively, so a variant added to the core is
//! a compile error here and never a request dropped on the floor. For each request it:
//!
//! - opens a [`CancellationToken`] for the request id, a child of the shell's root token;
//! - starts the adapter call as a task and returns at once, so the UI keeps drawing;
//! - moves the Crux `Request` into that task, which resolves it with the adapter's answer
//!   (the core builds the answer event itself, so an answer cannot reach the wrong row);
//! - forgets the token when the call is over.
//!
//! `Effect::Cancel` cancels that id's token: the adapter kills and reaps whatever it
//! started and returns `Err(Cancelled)`, and the task drops the request unanswered. The
//! evaluation is a stream: resolved once per machine as results arrive, then once with
//! `Finished`, after which the request is dropped. If the evaluator's stream ever ended
//! without a `Finished`, the shell sends one with an error rather than leave the core
//! waiting, so the core's "no result for this machine" rule always gets to run.
//!
//! When a refresh starts (its machine-list request appears), the shell arms the global
//! deadline for that generation: `timeouts.settle` later it sends `DeadlinePassed`.
//!
//! The package preview's two closure queries are the exception: the core leaves them
//! running past that deadline, and the shell bounds each by `timeouts.diff` instead
//! (`within`): ssh's approval phase and the query itself count, not the wait for a slot,
//! and when it passes the adapter kills and reaps what it started and the request is answered
//! as a failure, which the core turns into a `failed` preview.

mod inspect;
mod unwritten;

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::thread::ThreadId;
use std::time::Duration;

use auspex_core::effects::{
    BaselineRequest, DeployedNote, EndResult, EvalAnswer, Generation, GenerationsAnswer,
    GenerationsRequest, JournalAnswer, JournalRequest, KubeOp, KubeReply, KubeRequest,
    LoadFreezesAnswer, LogOp, LogRequest, ProbeRequest, RequestId, SaveFreezeAnswer, ShellEnd,
    ShellRequest, TimelineAnswer, TimelineRequest, UnitJournalAnswer, UnitJournalRequest,
    WatchAnswer, WatchRequest,
};
use auspex_core::{
    ActionEnd, ActionKind, ActionResult, Auspex, ConfirmKind, Core, Effect, Event, ViewModel,
};
use auspex_domain::fleet::MachineClass;
use auspex_domain::history::Timeline;
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::rollback::{MachineState, Refusal};
use auspex_effects::clan::{ClanRun, RunEnd};
use auspex_effects::deploylog::{
    ActionId, ActionKind as LoggedKind, ActionLog, ActionResult as LoggedResult, Made, NewAction,
    OpenParams, Outcome,
};
use auspex_effects::dryrun::LOCK_SECONDS;
use auspex_effects::fleetlock::{self, FleetLock};
use auspex_effects::freeze::FreezeStore;
use auspex_effects::nix::EvalItem;
use auspex_effects::reboot::{Asked, RebootEnd};
use auspex_effects::rollback::RollbackEnd;
use auspex_effects::{CancellationToken, Cancelled, history};
use crux_core::Request;
use crux_core::capability::Operation;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, OnceCell, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::task::TaskTracker;
use unwritten::{RowSender, Stage, Unwritten};

use crate::backend::Backend;
use crate::cordon::{Cordons, LAST_RESORT_BOUND};
use crate::handoff::Handoff;
use crate::log::Log;
use crate::notify::{Notifier, Sink};
use crate::output::{Output, Stream};
use crate::panics::{self, Internal, Panicked, guarded, internal_error};

/// How many per-machine calls (probes, cache lookups) may run at once.
///
/// Each probe holds
/// an ssh process and its pipes, so a fleet of thousands would otherwise run out of file
/// descriptors and fail the evaluator and git with it (review C2). Fleet-wide calls (the list,
/// the evaluation, Prometheus, DNS) are not limited: they must not queue behind hung probes.
pub const MAX_CONCURRENT: usize = 32;

/// How many of `:journal`'s ssh run at once.
pub const MAX_UNIT_JOURNALS: usize = 6;

/// How many package-preview queries may run at once: 8.
///
/// Each query (deployed or pending) takes one slot of its own; nothing pairs a machine's two.
///
/// A pool of their own, never the one above. A preview holds its permits for up to
/// `timeouts.diff`, and the global deadline deliberately leaves it running, so sharing would let
/// a fleet of slow previews hold every permit past `timeouts.settle` and starve another
/// machine's probe or cache lookup: the deadline would then cut that lookup (the machine
/// loses its `cached` badge) and time the whole scan out.
pub const MAX_PREVIEW_QUERIES: usize = 8;

/// How many counts of commits behind run at once. A pool of their own, never a probe's: a `git`
/// that hangs (a dead network mount) must not keep a machine from being probed.
pub const MAX_BEHIND_LOOKUPS: usize = 4;

/// How long the note waits for the fleet to be counted: 500 ms.
///
/// It is sent after the first host starts waiting for the ssh agent, and says how many do.
/// Each host first checks for a live master (milliseconds), so by now every host that needs
/// an approval is counted.
pub const APPROVAL_NOTE_DELAY: Duration = Duration::from_millis(500);

/// How long a shutdown waits for adapter calls to kill and reap what they started.
pub const REAP_GRACE: Duration = Duration::from_secs(5);

/// An action-log row held open for one machine of an update of all.
struct RowSlot {
    sender: RowSender,
    exit_code: Option<i32>,
    /// What happened to the machine before its row closes: the drain, the update's summary.
    notes: Vec<String>,
}

/// How long [`Shell::record_left`] tries for the lock on the held rows.
const ROWS_LOCK_WAIT: Duration = Duration::from_millis(500);

/// Counts a row's task as at the log for as long as it lives ([`Shell::record_left`]).
struct AtTheLog(Arc<AtomicUsize>);

impl AtTheLog {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for AtTheLog {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How long [`Shell::terminate`] waits for the core to stop what runs (and uncordon what it can)
/// before it cancels everything.
pub const TERMINATE_BOUND: Duration = Duration::from_secs(20);

/// The detail of a row closed because the loop thread panicked.
fn left_detail(notes: Vec<String>, lines: &[String]) -> String {
    let mut detail = notes;
    detail.push("auspex panicked before this was over".to_owned());
    detail.extend(lines.iter().cloned());
    detail.join(" | ")
}

/// The core, the adapters behind it, and every request in flight.
pub struct Shell {
    /// The open config inspector's session and the way to its evaluator task.
    inspector: Mutex<Option<(u64, UnboundedSender<auspex_effects::inspect::Job>)>>,
    core: Core<Auspex>,
    backend: Backend,
    /// One token per outstanding request id.
    tokens: Mutex<HashMap<RequestId, CancellationToken>>,
    /// The parent of every token: cancelled on quit and on a termination signal.
    root: CancellationToken,
    tasks: TaskTracker,
    /// The log (stderr or the TUI's list). Shared with the notifications' tasks.
    pub log: Arc<Log>,
    /// ntfy and desktop notifications; sends nothing until told where.
    notifier: Notifier,
    /// Signalled after every change to the core's state, for headless mode's wait.
    changed: Notify,
    /// `timeouts.settle`.
    settle: Duration,
    /// `timeouts.diff`, when the package preview is on: the backstop fires this long after
    /// the global deadline ([`Event::PreviewDeadlinePassed`]).
    preview_grace: Mutex<Option<Duration>>,
    /// The current refresh's deadline timer, cancelled when the next refresh arms its own.
    deadline: Mutex<Option<CancellationToken>>,
    /// Machine names the config has `[machines.<name>]` for, and whether a name the fleet
    /// does not have was already reported this run.
    configured: Mutex<(BTreeSet<String>, bool)>,
    /// Permits for per-machine calls ([`MAX_CONCURRENT`]).
    limit: Arc<Semaphore>,
    /// Permits for package-preview queries ([`MAX_PREVIEW_QUERIES`]), never taken from `limit`.
    previews: Arc<Semaphore>,
    /// Permits for counts of commits behind ([`MAX_BEHIND_LOOKUPS`]).
    behinds: Arc<Semaphore>,
    /// One vars fetch at a time: a cancelled one is reaped before the next starts.
    vars: Arc<Semaphore>,
    approvals: AtomicUsize,
    approval_noted: AtomicBool,
    /// What the Log tab draws: the output of the current and last action.
    output: Output,
    /// How to open the action log, when one is configured.
    action_log_params: Mutex<Option<OpenParams>>,
    /// The action log, opened on first use (`None` inside: it could not be).
    action_log: OnceCell<Option<ActionLog>>,
    /// The last thing auspex could not do besides the action itself, for the status bar.
    warning: Mutex<Option<String>>,
    /// Where `s` asks the TUI loop for the terminal. `None` in every run that has no loop to
    /// give it: headless, and tests of the core's effects.
    handoff: Mutex<Option<UnboundedSender<Handoff>>>,
    /// Where `f` keeps a freeze, when a state file is configured.
    freeze_store: Mutex<Option<FreezeStore>>,
    /// The reason the CI badge was last written to the log, so it is written once.
    ci_noted: Mutex<Option<String>>,
    /// The reason each runners forge entry last had written to the log, by entry, so it is written
    /// once.
    runners_noted: Mutex<std::collections::BTreeMap<usize, String>>,
    /// What `f` froze in a run with no state file (the demo, most tests): kept for the run, so
    /// that freezing and unfreezing work as they do with a file.
    frozen_in_memory: Mutex<BTreeSet<String>>,
    /// How many times the freeze state was read for an update (the core's look at the `y` and the
    /// shell's before the spawn), for tests.
    freeze_reads: AtomicUsize,
    /// The fleet's update locks this run holds, by the core's request id.
    locks: Mutex<HashMap<RequestId, FleetLock>>,
    /// Nodes auspex cordoned and has not given back (see [`crate::cordon`]).
    cordons: Arc<Cordons>,
    /// Action-log rows held open for the machines of an update of all, by the core's run number:
    /// a machine's row is closed when its run ends, with how it ended (drain, update, wait).
    rows: Mutex<HashMap<u64, RowSlot>>,
    /// Cancelled when the loop thread has panicked: every row still open closes as interrupted,
    /// saying `left_lines` ([`Shell::record_left`]).
    left: CancellationToken,
    left_lines: OnceLock<Vec<String>>,
    /// How many rows' tasks are not done with the log yet.
    at_the_log: Arc<AtomicUsize>,
    /// Every task that writes the action log, for the second wait of [`Shell::shutdown`].
    log_tasks: TaskTracker,
    /// How long a quit waits for the log's writes ([`REAP_GRACE`]; tests lengthen it).
    log_grace: Mutex<Duration>,
    /// The id of each deploy's row, by [`DeployedNote::action`], sent once the row is finished:
    /// where what the deploy made is written ([`Shell::record_deployed`]).
    /// With the row's entry in `unwritten`.
    made: Mutex<HashMap<RequestId, (u64, oneshot::Receiver<ActionId>)>>,
    /// The log's writes that have not landed, for the exit to say.
    unwritten: Arc<Unwritten>,
    /// Held by the one ssh a view (`J`, `H`) has running: the next starts when it has been
    /// killed and reaped, so two never ask for an approval at once.
    view_ssh: Semaphore,
    /// `:journal`'s queries, one machine each: [`MAX_UNIT_JOURNALS`] at a time, so that a slow
    /// or dead machine holds one place and nobody else.
    unit_journals: Arc<Semaphore>,
    /// What the exit found still cordoned or left cordoned: said loudly after the terminal is back.
    exit_report: Mutex<Vec<String>>,
    /// The last resort ran (once per shell: a second [`Shell::shutdown`] has nothing to add).
    gave_back: AtomicBool,
    /// How long one last-resort `kubectl uncordon` may take ([`LAST_RESORT_BOUND`]; tests shorten it).
    last_resort_bound: Mutex<Duration>,
    /// The thread that runs the TUI loop, once it is known ([`Shell::set_loop_thread`]).
    loop_thread: OnceLock<ThreadId>,
    /// A call into the core panicked on a thread other than the loop's: the core is not used again.
    core_failed: Arc<AtomicBool>,
    /// The last view the core gave, for the screen of a run whose core has failed.
    last_view: Mutex<ViewModel>,
    /// A test makes the next call into the core panic ([`Shell::fault_next_core_call`]).
    core_fault: AtomicBool,
}

impl Shell {
    /// A shell over `backend`, logging to `log`.
    #[must_use]
    pub fn new(backend: Backend, log: Log, settle: Duration) -> Arc<Self> {
        let core = Core::new();
        let first_view = core.view();
        Arc::new(Self {
            core,
            backend,
            tokens: Mutex::new(HashMap::new()),
            inspector: Mutex::new(None),
            root: CancellationToken::new(),
            tasks: TaskTracker::new(),
            log: Arc::new(log),
            notifier: Notifier::default(),
            changed: Notify::new(),
            settle,
            preview_grace: Mutex::new(None),
            deadline: Mutex::new(None),
            configured: Mutex::new((BTreeSet::new(), false)),
            limit: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            previews: Arc::new(Semaphore::new(MAX_PREVIEW_QUERIES)),
            behinds: Arc::new(Semaphore::new(MAX_BEHIND_LOOKUPS)),
            vars: Arc::new(Semaphore::new(1)),
            approvals: AtomicUsize::new(0),
            approval_noted: AtomicBool::new(false),
            output: Output::default(),
            action_log_params: Mutex::new(None),
            action_log: OnceCell::new(),
            warning: Mutex::new(None),
            handoff: Mutex::new(None),
            freeze_store: Mutex::new(None),
            ci_noted: Mutex::new(None),
            runners_noted: Mutex::new(std::collections::BTreeMap::new()),
            frozen_in_memory: Mutex::new(BTreeSet::new()),
            freeze_reads: AtomicUsize::new(0),
            locks: Mutex::new(HashMap::new()),
            cordons: Arc::new(Cordons::default()),
            rows: Mutex::new(HashMap::new()),
            left: CancellationToken::new(),
            left_lines: OnceLock::new(),
            at_the_log: Arc::default(),
            log_tasks: TaskTracker::new(),
            log_grace: Mutex::new(REAP_GRACE),
            made: Mutex::new(HashMap::new()),
            unwritten: Arc::default(),
            view_ssh: Semaphore::new(1),
            unit_journals: Arc::new(Semaphore::new(MAX_UNIT_JOURNALS)),
            exit_report: Mutex::new(Vec::new()),
            gave_back: AtomicBool::new(false),
            last_resort_bound: Mutex::new(LAST_RESORT_BOUND),
            loop_thread: OnceLock::new(),
            core_failed: Arc::new(AtomicBool::new(false)),
            last_view: Mutex::new(first_view),
            core_fault: AtomicBool::new(false),
        })
    }

    /// The machine names the config has settings for. When the first machine list arrives,
    /// any name it lacks is reported once in the log: a typo there silently drops an override.
    pub fn expect_machines(&self, names: BTreeSet<String>) {
        *lock(&self.configured) = (names, false);
    }

    fn check_configured(&self, listed: &[auspex_domain::fleet::Machine]) {
        let mut configured = lock(&self.configured);
        if configured.1 {
            return;
        }
        configured.1 = true;
        for name in &configured.0 {
            if !listed.iter().any(|m| &m.name == name) {
                self.log.line(&format!(
                    "config: `machines.{name}` names no machine in the fleet, so its settings are unused"
                ));
            }
        }
    }

    /// What to draw.
    #[must_use]
    pub fn view(&self) -> ViewModel {
        self.core_call(Core::view).map_or_else(
            || lock(&self.last_view).clone(),
            |view| {
                *lock(&self.last_view) = view.clone();
                view
            },
        )
    }

    /// The thread that runs the TUI loop. Call it once, from that thread, before anything runs.
    ///
    /// A panic on any other thread inside a call into the core (an adapter's answer is delivered
    /// by a task, which runs the core's update) marks the core **failed** ([`Shell::core_failed`]) at
    /// the moment of the panic, through the hook ([`panics::while_in_core`]). The loop, which would
    /// otherwise panic at its next look at a core whose lock that panic poisoned, ends the run in
    /// order without it. A panic on the loop thread is the loop's own.
    pub fn set_loop_thread(&self, thread: ThreadId) {
        let _ = self.loop_thread.set(thread);
    }

    /// A call into the core panicked in a task: the core is not asked again, [`Shell::view`] is the
    /// last view it gave, and the roll cannot be stopped by it.
    #[must_use]
    pub fn core_failed(&self) -> bool {
        self.core_failed.load(Ordering::SeqCst)
    }

    /// For tests: the next call into the core **from a task** panics, as a bug in the core's update
    /// would when it reacts to an adapter's answer.
    pub fn fault_next_core_call(&self) {
        self.core_fault.store(true, Ordering::SeqCst);
    }

    /// Every call into the core goes through here. `None`: the core has failed (before, or in this
    /// call, on a thread other than the loop's).
    fn core_call<T>(&self, call: impl FnOnce(&Core<Auspex>) -> T) -> Option<T> {
        if self.core_failed() {
            return None;
        }
        let on_loop = self
            .loop_thread
            .get()
            .is_none_or(|t| *t == std::thread::current().id());
        let run = |core: &Core<Auspex>| {
            // A test's fault is for a task's call: the loop's own would be the loop's panic.
            assert!(
                on_loop || !self.core_fault.swap(false, Ordering::SeqCst),
                "fault injected by a test: the core panicked"
            );
            call(core)
        };
        if on_loop {
            return Some(run(&self.core));
        }
        // A panic here is a task's: the panic hook (which runs before the unwind) is told which flag to
        // set, so the core is marked failed before the unwind poisons its lock and the loop never
        // looks at it afterwards. The task then unwinds like any task that panics.
        Some(panics::while_in_core(&self.core_failed, || run(&self.core)))
    }

    /// Writes why the CI badge is `unknown` (or `not_pushed`) to the log, once per reason: the
    /// status bar has no room for it, and `--json` has it only in a report nobody reads while the
    /// TUI runs. Called with each frame the TUI draws, and once by headless mode when it settles.
    pub fn note_ci(&self, view: &ViewModel) {
        let ci = &view.report.fleet_ci;
        if view.refresh.ci_checking {
            return;
        }
        let mut last = lock(&self.ci_noted);
        let Some(reason) = ci.reason.as_deref() else {
            // A success (or none, or off) in between: the next failure is news again.
            *last = None;
            return;
        };
        if last.as_deref() == Some(reason) {
            return;
        }
        *last = Some(reason.to_owned());
        drop(last);
        self.log
            .line(&format!("CI badge: {}: {reason}", ci.state.label()));
    }

    /// Writes why a runners forge entry could not be read (or its queue could not) to the log, once
    /// per entry and reason, as [`Self::note_ci`] does for the badge: the tab and the status bar
    /// have no room for it, and `--json` has it only in a report nobody reads while the TUI runs.
    pub fn note_runners(&self, view: &ViewModel) {
        let mut noted = lock(&self.runners_noted);
        let mut lines = Vec::new();
        // By position, not by name: the entries are in config order, and a name is only a label.
        for (i, f) in view.report.runner_forges.iter().enumerate() {
            let reason = f
                .error
                .clone()
                .or_else(|| f.queue_error.as_ref().map(|q| format!("queue: {q}")));
            match reason {
                // Answered well since: the next failure is news again.
                None => {
                    noted.remove(&i);
                }
                Some(_) if f.checking => {}
                Some(reason) => {
                    if noted.get(&i) != Some(&reason) {
                        lines.push(format!("Runners: {}: {reason}", f.forge));
                        noted.insert(i, reason);
                    }
                }
            }
        }
        drop(noted);
        for line in lines {
            self.log.line(&line);
        }
    }

    /// Draws the core view together with the current shell-only connection count.
    pub fn draw(
        &self,
        frame: &mut ratatui::Frame<'_>,
        ui: &mut crate::ui::Ui,
        ctx: &crate::ui::Context<'_>,
    ) {
        ui.approvals = self.approvals();
        ui.warning = self.warning();
        let view = self.view();
        self.note_ci(&view);
        self.note_runners(&view);
        crate::ui::draw(frame, &view, ui, ctx);
    }

    /// Probes currently connecting/authenticating, outside the core's report contract.
    #[must_use]
    pub fn approvals(&self) -> usize {
        self.approvals.load(Ordering::Relaxed)
    }

    fn approval(self: &Arc<Self>, waiting: bool) {
        if waiting {
            self.approvals.fetch_add(1, Ordering::Relaxed);
            if !self.approval_noted.swap(true, Ordering::Relaxed) {
                // One note for the whole round, naming how many hosts are connecting. Every
                // host's phase is counted as it starts, so the count is only the fleet's
                // after a beat; and a connection that is over in that beat needs no note.
                let shell = Arc::clone(self);
                self.tasks.spawn(async move {
                    loop {
                        tokio::select! {
                            () = shell.root.cancelled() => return,
                            () = tokio::time::sleep(APPROVAL_NOTE_DELAY) => {}
                        }
                        match shell.approvals() {
                            0 => {
                                // Nothing to say, and the next round may need a note. A phase
                                // that began between the count and this store saw the flag
                                // still set and spawned no task, so look again: if one is
                                // there and nobody else has taken the note, it is ours.
                                shell.approval_noted.store(false, Ordering::Relaxed);
                                if shell.approvals() == 0
                                    || shell.approval_noted.swap(true, Ordering::Relaxed)
                                {
                                    return;
                                }
                            }
                            1 => {
                                shell.log.line(
                                    "ssh: connecting to 1 host (ssh agent approval may be needed)",
                                );
                                return;
                            }
                            n => {
                                shell.log.line(&format!(
                                    "ssh: connecting to {n} hosts (ssh agent approval may be \
                                     needed; the agent shows prompts one at a time)"
                                ));
                                return;
                            }
                        }
                    }
                });
            }
        } else {
            self.approvals.fetch_sub(1, Ordering::Relaxed);
        }
        self.changed.notify_one();
    }

    /// Where notifications go from now on.
    pub fn set_notifier(&self, sink: Sink) {
        self.notifier.set(sink);
    }

    /// How many things a notification may still be about are being timed.
    #[must_use]
    pub fn clocks(&self) -> usize {
        self.notifier.clocks()
    }

    /// What the terminal said about its focus (`None`: it has not, or ssh has it).
    pub fn set_focus(&self, focused: Option<bool>) {
        self.notifier.set_focus(focused);
    }

    /// Sends `event` to the core and fulfils whatever it asks for.
    pub fn send(self: &Arc<Self>, event: Event) {
        // From the `y` to `q`'s question on, what the log cannot write is for the exit to say:
        // the screen that shows a warning is about to go.
        let leaving = match event {
            Event::Terminate => true,
            Event::ConfirmAnswer(true) => self
                .view()
                .confirm
                .is_some_and(|c| c.kind == ConfirmKind::Quit),
            _ => false,
        };
        if leaving {
            self.unwritten.quit();
        }
        if let Some(effects) = self.core_call(|core| core.process_event(event)) {
            self.fulfil_all(effects);
        }
        self.changed.notify_one();
    }

    /// Waits until something changed since the last call (or returns at once if it did).
    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    /// Cancels every request in flight and waits (at most [`REAP_GRACE`]) for the adapters to
    /// kill and reap what they started. Used on quit, after the core has already emitted its
    /// own cancels, and on a signal.
    ///
    /// **Nodes are given back before the rows are closed.** What is still registered as cordoned
    /// by auspex before its update started is uncordoned here ([`Cordons::last_resort`]), so the
    /// row of a machine whose run never ended names only the nodes that really stay cordoned: a row
    /// closed first said "nodes still cordoned: luna" about a node the next line uncordoned.
    pub async fn shutdown(&self) {
        self.unwritten.quit();
        // Before anything is cancelled: the core may still be ending its machines, and a machine it
        // ends after a cancel says "may still be cordoned" about a node the uncordon below is about
        // to give back. (A drain still running meanwhile is killed a moment later, below, and it
        // does not cordon again.)
        let mut report = Vec::new();
        if !self.gave_back.swap(true, Ordering::SeqCst) {
            let cordons = Arc::clone(&self.cordons);
            let bound = *lock(&self.last_resort_bound);
            report = tokio::task::spawn_blocking(move || cordons.last_resort(bound))
                .await
                .unwrap_or_default();
            for line in &report {
                self.log.line(line);
            }
            lock(&self.exit_report).extend(report.iter().cloned());
        }
        // A row held open for a machine whose run never ended (auspex is leaving) is closed now,
        // saying so, so it does not stay "running" in the log.
        let held: Vec<(u64, RowSlot)> = lock(&self.rows).drain().collect();
        let nodes = self.cordons.held();
        for (_, slot) in held {
            let mut detail = slot.notes;
            detail.push("auspex left before this was over".to_owned());
            if !nodes.is_empty() {
                detail.push(format!(
                    "nodes still cordoned by auspex: {}",
                    nodes.join(", ")
                ));
                // With the commands, last: a detail too long keeps its end. The terminal may
                // never show them (AUS-55).
                detail.extend(report.iter().cloned());
            }
            let _ = slot.sender.send(Outcome {
                result: LoggedResult::Interrupted,
                exit_code: slot.exit_code,
                detail: Some(detail.join(" | ")),
            });
        }
        self.root.cancel();
        self.tasks.close();
        if tokio::time::timeout(REAP_GRACE, self.tasks.wait())
            .await
            .is_err()
        {
            self.log
                .line("some adapter calls did not finish within the grace period");
        }
        // Nothing with the product's grace, which the wait above has used up.
        let more = lock(&self.log_grace).saturating_sub(REAP_GRACE);
        if !more.is_zero() {
            self.log_tasks.close();
            let _ = tokio::time::timeout(more, self.log_tasks.wait()).await;
        }
        // After the rest: an action's end may have sent one just now.
        self.notifier.drain().await;
        // Last, so that what lands while leaving is not named; and after the cordon lines, which
        // matter more.
        let missing = self.unwritten.take_lines();
        for line in &missing {
            self.log.line(line);
        }
        lock(&self.exit_report).extend(missing);
    }

    fn fulfil_all(self: &Arc<Self>, effects: Vec<Effect>) {
        for effect in effects {
            self.fulfil(effect);
        }
    }

    /// The mapping, exhaustively.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per effect: the exhaustive match is the point"
    )]
    fn fulfil(self: &Arc<Self>, effect: Effect) {
        match effect {
            // The TUI's frame timer repaints; headless mode waits on `changed`.
            Effect::Render(_) => {}
            Effect::Inventory(request) => self.inventory(request),
            Effect::Probe(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                let gate = self.gate(&token);
                self.one_shot(op.id, request, async move {
                    let _permit = gate.await?;
                    shell
                        .backend
                        .probe(&op, &token, &|waiting| shell.approval(waiting))
                        .await
                });
            }
            Effect::Evaluate(request) => self.evaluate(request),
            Effect::Prometheus(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.prometheus(&op, &token).await
                });
            }
            Effect::Alerts(request) => {
                let id = request.operation.id;
                let token = self.open(id);
                let shell = Arc::clone(self);
                self.one_shot(
                    id,
                    request,
                    async move { shell.backend.alerts(&token).await },
                );
            }
            Effect::ForgeHead(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.forge_head(&op, &token).await
                });
            }
            Effect::Behind(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                let gate = self.behind_gate(&token);
                self.one_shot(op.id, request, async move {
                    let _permit = gate.await?;
                    shell.backend.commits_behind(&op, &token).await
                });
            }
            // No pool: the core asks for one machine at a time.
            Effect::Files(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.commits_touching_files(&op, &token).await
                });
            }
            Effect::ForgeStatus(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.forge_status(&op, &token).await
                });
            }
            Effect::Runners(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.runners(&op, &token).await
                });
            }
            Effect::CacheLookup(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                let gate = self.gate(&token);
                self.one_shot(op.id, request, async move {
                    let _permit = gate.await?;
                    shell.backend.cache_lookup(&op, &token).await
                });
            }
            Effect::ResolveAddresses(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.resolve(&op, &token).await
                });
            }
            Effect::DeployedClosure(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    // The wait for a slot is bounded by the core's backstop, not by
                    // `timeouts.diff`, which starts once the query holds one.
                    let _permit = shell.preview_gate(&token).await?;
                    shell.send(Event::PreviewStarted {
                        generation: op.generation,
                        id: op.id,
                    });
                    let timeout = Duration::from_secs(op.timeout_seconds);
                    within(&token, timeout, "deployed closure query", |token| {
                        let shell = Arc::clone(&shell);
                        let op = op.clone();
                        async move {
                            shell
                                .backend
                                .deployed_closure(&op, &token, &|waiting| shell.approval(waiting))
                                .await
                        }
                    })
                    .await
                });
            }
            Effect::PendingClosure(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    let _permit = shell.preview_gate(&token).await?;
                    shell.send(Event::PreviewStarted {
                        generation: op.generation,
                        id: op.id,
                    });
                    let timeout = Duration::from_secs(op.timeout_seconds);
                    within(&token, timeout, "pending closure query", |token| {
                        let shell = Arc::clone(&shell);
                        let op = op.clone();
                        async move { shell.backend.pending_closure(&op, &token).await }
                    })
                    .await
                });
            }
            // No slot either: one dialog or one view asks at a time.
            Effect::Access(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.access(&op, &token).await
                });
            }
            // One local file: no slot to wait for.
            Effect::Inputs(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.inputs(&op, &token).await
                });
            }
            // No slot to wait for: there is only ever one, and the operator is looking at it.
            Effect::Journal(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.journal_answer(&op, &token).await
                });
            }
            Effect::UnitJournal(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                let gate = Self::acquire(Arc::clone(&self.unit_journals), &token);
                self.one_shot(op.id, request, async move {
                    let _permit = gate.await?;
                    shell.unit_journal_answer(&op, &token).await
                });
            }
            Effect::Timeline(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.timeline_answer(&op, &token).await
                });
            }
            Effect::Generations(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.generations_answer(&op, &token).await
                });
            }
            Effect::Deployed(request) => self.record_deployed(request.operation),
            Effect::Vars(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                let gate = Self::acquire(Arc::clone(&self.vars), &token);
                self.one_shot(op.id, request, async move {
                    let _permit = gate.await?;
                    shell.backend.vars(&op, &token).await
                });
            }
            Effect::Preflight(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.preflight(&op, &token).await
                });
            }
            Effect::RunAction(request) => self.run_action(request),
            Effect::Watch(request) => self.watch(request),
            Effect::Baseline(request) => self.baseline(request),
            Effect::OpenShell(request) => self.open_shell(request),
            Effect::SaveFreeze(request) => self.save_freeze(request),
            Effect::LoadFreezes(request) => self.load_freezes(request),
            Effect::Kube(request) => self.kube(request),
            Effect::FleetLock(mut request) => {
                let op = request.operation.clone();
                let answer = self.take_lock(op.id, &op.what);
                let shell = Arc::clone(self);
                self.tasks.spawn(async move {
                    shell.resolve(&mut request, answer);
                });
            }
            Effect::FleetUnlock(request) => {
                lock(&self.locks).remove(&request.operation.id);
            }
            Effect::Tree(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                self.one_shot(op.id, request, async move {
                    shell.backend.tree(&op, &token).await
                });
            }
            Effect::Inspect(request) => self.inspect(request),
            Effect::Await(request) => {
                let op = request.operation.clone();
                let token = self.open(op.id);
                let shell = Arc::clone(self);
                let key = op.log.map(|k| k.0);
                self.one_shot(op.id, request, async move {
                    shell
                        .backend
                        .await_healthy(&op, &token, &|stream, text| {
                            shell.output.push_to(key, stream, text);
                        })
                        .await
                });
            }
            Effect::Log(request) => self.log_run(request.operation),
            Effect::Cancel(request) => self.cancel(request.operation.id),
            Effect::Notify(request) => self.notifier.tell(&request.operation, &self.log),
        }
    }

    /// The machine list, which also arms the global deadline for its refresh.
    fn inventory(self: &Arc<Self>, request: Request<auspex_core::effects::InventoryRequest>) {
        let op = request.operation.clone();
        self.arm_deadline(op.generation);
        let token = self.open(op.id);
        let shell = Arc::clone(self);
        self.one_shot(op.id, request, async move {
            let answer = shell.backend.inventory(&op, &token).await;
            if let Ok(Ok(machines)) = &answer {
                shell.check_configured(machines);
            }
            answer
        });
    }

    /// `Effect::Journal`'s answer. Bounded by the request's timeout from here too, since
    /// ssh's approval phase counts. The time starts once it is this query's turn
    /// ([`Shell::view_ssh`]): one that waited behind another ssh has not had any yet.
    async fn journal_answer(
        self: &Arc<Self>,
        op: &JournalRequest,
        token: &CancellationToken,
    ) -> Result<JournalAnswer, Cancelled> {
        let _turn = self.view_turn(token).await?;
        let timeout = Duration::from_secs(op.timeout_seconds);
        within(token, timeout, "journal query", |token| {
            let shell = Arc::clone(self);
            let op = op.clone();
            async move {
                shell
                    .backend
                    .journal(&op, &token, &|waiting| shell.approval(waiting))
                    .await
            }
        })
        .await
    }

    /// `Effect::UnitJournal`'s answer, once it has its turn. The adapter bounds the whole of
    /// it by the request's timeout, both queries and ssh's approval: only it knows what the
    /// first query saw when the second runs out.
    async fn unit_journal_answer(
        self: &Arc<Self>,
        op: &UnitJournalRequest,
        token: &CancellationToken,
    ) -> Result<UnitJournalAnswer, Cancelled> {
        self.backend
            .unit_journal(op, token, &|waiting| self.approval(waiting))
            .await
    }

    /// `Effect::Timeline`'s answer: the demo's script, or this computer's log. A log that
    /// does not exist yet has no rows, and is not made by looking.
    async fn timeline_answer(
        self: &Arc<Self>,
        op: &TimelineRequest,
        token: &CancellationToken,
    ) -> Result<TimelineAnswer, Cancelled> {
        let timeout = Duration::from_secs(op.timeout_seconds);
        within(token, timeout, "reading the log", |token| {
            let shell = Arc::clone(self);
            let machine = op.machine.clone();
            async move {
                if let Backend::Demo(demo) = &shell.backend {
                    return demo.timeline(&machine, &token).await;
                }
                tokio::select! {
                    () = token.cancelled() => Err(Cancelled),
                    answer = shell.logged_timeline(&machine) => Ok(answer),
                }
            }
        })
        .await
    }

    async fn logged_timeline(&self, machine: &str) -> TimelineAnswer {
        let Some(path) = lock(&self.action_log_params)
            .as_ref()
            .map(|p| p.path.clone())
        else {
            return Err("no usable state directory, so nothing is logged".to_owned());
        };
        // An error other than "not there" is the open's to report.
        if matches!(tokio::fs::try_exists(&path).await, Ok(false)) {
            return Ok(Timeline {
                entries: Vec::new(),
                older: false,
            });
        }
        let Some(log) = self.action_log().await else {
            return Err("the action log could not be opened (see the Log tab)".to_owned());
        };
        history::timeline(&log, machine).await
    }

    /// The turn to run a view's ssh ([`Shell::view_ssh`]).
    async fn view_turn(
        &self,
        token: &CancellationToken,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, Cancelled> {
        tokio::select! {
            () = token.cancelled() => Err(Cancelled),
            // Never closed.
            turn = self.view_ssh.acquire() => turn.map_err(|_| Cancelled),
        }
    }

    /// `Effect::Generations`' answer. The request's timeout is the query's; the configured
    /// time for an ssh approval comes on top, so that bound is not what cuts an approval.
    async fn generations_answer(
        self: &Arc<Self>,
        op: &GenerationsRequest,
        token: &CancellationToken,
    ) -> Result<GenerationsAnswer, Cancelled> {
        let timeout = Duration::from_secs(op.timeout_seconds)
            .saturating_add(self.backend.approval_deadline());
        within(token, timeout, "generations query", |token| {
            let shell = Arc::clone(self);
            let op = op.clone();
            async move {
                let _turn = shell.view_turn(&token).await?;
                shell
                    .backend
                    .generations(&op, &token, &|waiting| shell.approval(waiting))
                    .await
            }
        })
        .await
    }

    /// `Effect::Deployed`: writes what the machine says it runs on the row of the deploy that
    /// just ended, then, if that system is in this store, its closure size. A task of its own,
    /// like every log call: nothing waits for it, and a failure is a warning.
    fn record_deployed(self: &Arc<Self>, note: DeployedNote) {
        let Some((row_entry, row)) = lock(&self.made).remove(&note.action) else {
            return;
        };
        let entry = self.note_write(
            LoggedKind::Deploy,
            &note.machine,
            Stage::Made { row: row_entry },
        );
        let shell = Arc::clone(self);
        self.spawn_log_task(async move {
            // No row (not logged) sends nothing.
            let Ok(id) = row.await else {
                shell.unwritten.done(entry);
                return;
            };
            let Some(log) = shell.action_log().await else {
                shell.unwritten.unopened(entry);
                return;
            };
            let revision = note.revision.as_deref();
            let clean = revision.map(|r| r.strip_suffix("-dirty").unwrap_or(r));
            let (commit, dirty) = (
                clean.map(str::to_owned),
                revision.map(|r| r.ends_with("-dirty")),
            );
            let mut made = Made {
                system_path: note.system.as_str().to_owned(),
                fleet_commit: commit,
                fleet_dirty: dirty,
                closure_bytes: None,
            };
            // Written before the size is asked for, so a quit does not lose it.
            if let Err(e) = log.record_made(id, made.clone()).await {
                let why = format!("the log could not be written: {e}");
                shell.unwritten.failed(entry, &why);
                shell.warn(&format!(
                    "action log: what the deploy made was not logged: {e}"
                ));
                return;
            }
            shell.unwritten.stage(entry, Stage::Size);
            let token = shell.root.child_token();
            made.closure_bytes = shell.backend.closure_bytes(&note.system, &token).await;
            if made.closure_bytes.is_none() {
                // Not in this store, and so never known; or the quit stopped the question.
                if token.is_cancelled() {
                    shell
                        .unwritten
                        .failed(entry, "auspex quit before the size was known");
                } else {
                    shell.unwritten.done(entry);
                }
            } else if let Err(e) = log.record_made(id, made).await {
                let why = format!("the log could not be written: {e}");
                shell.unwritten.failed(entry, &why);
                shell.warn(&format!("action log: the closure size was not logged: {e}"));
            } else {
                shell.unwritten.done(entry);
            }
        });
    }

    fn open(&self, id: RequestId) -> CancellationToken {
        let token = self.root.child_token();
        self.lock_tokens().insert(id, token.clone());
        token
    }

    fn forget(&self, id: RequestId) {
        self.lock_tokens().remove(&id);
    }

    fn cancel(&self, id: RequestId) {
        let token = self.lock_tokens().remove(&id);
        if let Some(token) = token {
            token.cancel();
        }
    }

    fn lock_tokens(&self) -> std::sync::MutexGuard<'_, HashMap<RequestId, CancellationToken>> {
        self.tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The number of tasks still running (adapter calls and deadline timers), for tests.
    #[must_use]
    pub fn tasks(&self) -> usize {
        self.tasks.len()
    }

    /// The number of requests with a live token, for tests.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.lock_tokens().len()
    }

    fn resolve<Op: Operation>(self: &Arc<Self>, request: &mut Request<Op>, output: Op::Output) {
        match self.core_call(|core| core.resolve(request, output)) {
            Some(Ok(effects)) => self.fulfil_all(effects),
            // Only a request that cannot be resolved again (a one-shot resolved twice) gets
            // here, which this shell never does; say so rather than hide it.
            Some(Err(e)) => self.log.line(&format!(
                "internal: an answer could not be delivered: {e:?}"
            )),
            // The core has failed: there is nothing to deliver the answer to.
            None => {}
        }
        self.changed.notify_one();
    }

    /// Runs `work` for a one-shot request and resolves it, unless it was cancelled.
    fn one_shot<Op>(
        self: &Arc<Self>,
        id: RequestId,
        mut request: Request<Op>,
        work: impl Future<Output = Result<Op::Output, Cancelled>> + Send + 'static,
    ) where
        Op: Operation,
        Op::Output: Send + Internal,
    {
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            // A panic in the adapter's call is answered as a failure: the request is held here,
            // outside the call, so it survives, and the core is not left waiting for it.
            let answer = match guarded(work).await {
                Ok(answer) => answer,
                Err(Panicked(why)) => Ok(Op::Output::internal(&why)),
            };
            shell.forget(id);
            if let Ok(answer) = answer {
                shell.resolve(&mut request, answer);
            }
            // Cancelled: the request is dropped here, unanswered.
        });
    }

    fn evaluate(self: &Arc<Self>, mut request: Request<auspex_core::effects::EvalRequest>) {
        let op = request.operation.clone();
        let id = op.id;
        let token = self.open(id);
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            let (tx, mut rx) = unbounded_channel();
            let work = guarded(shell.backend.evaluate(&op, &token, tx));
            tokio::pin!(work);
            let mut outcome = None;
            let mut finished = false;
            loop {
                tokio::select! {
                    item = rx.recv() => match item {
                        Some(EvalItem::Machine { machine, outcome, from_cache }) => {
                            if from_cache {
                                shell.log.line(&format!("eval cache hit: {machine}"));
                            }
                            shell.resolve(&mut request, EvalAnswer::Machine { machine, outcome });
                        }
                        Some(EvalItem::Note(note)) => shell.log.line(&note),
                        Some(EvalItem::Finished { error }) => {
                            finished = true;
                            shell.resolve(&mut request, EvalAnswer::Finished { error });
                        }
                        // Every sender is gone, so the call is over and nothing is queued.
                        None => break,
                    },
                    r = &mut work, if outcome.is_none() => outcome = Some(r),
                }
            }
            let outcome = match outcome {
                Some(o) => o,
                None => work.await,
            };
            shell.forget(id);
            match outcome {
                // The evaluator's call panicked: the stream is finished with the reason, so the
                // machines still waiting for a result get their error now.
                Err(Panicked(why)) if !finished => shell.resolve(
                    &mut request,
                    EvalAnswer::Finished {
                        error: Some(internal_error(&why)),
                    },
                ),
                Ok(Ok(())) if !finished => shell.resolve(
                    &mut request,
                    EvalAnswer::Finished {
                        error: Some("the evaluator stopped without a final answer".to_owned()),
                    },
                ),
                _ => {}
            }
            // The stream is over (or cancelled): the request is dropped here.
        });
    }

    /// `timeouts.settle` after a refresh starts, its deadline. The previous refresh's timer
    /// is cancelled (the core would ignore it anyway), so holding `r` does not leave a timer
    /// per press alive for `settle` seconds; the root token stops the last one on shutdown.
    fn arm_deadline(self: &Arc<Self>, generation: Generation) {
        let shell = Arc::clone(self);
        let root = self.root.child_token();
        let old = lock(&self.deadline).replace(root.clone());
        if let Some(old) = old {
            old.cancel();
        }
        let settle = self.settle;
        let grace = *lock(&self.preview_grace);
        self.tasks.spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(settle) => shell.send(Event::DeadlinePassed { generation }),
                () = root.cancelled() => return,
            }
            // The core's own backstop for the previews, which the global deadline leaves
            // running: `timeouts.diff` after it, whatever is still out is failed.
            if let Some(grace) = grace {
                tokio::select! {
                    () = tokio::time::sleep(grace) => {
                        shell.send(Event::PreviewDeadlinePassed { generation });
                    }
                    () = root.cancelled() => {}
                }
            }
        });
    }

    /// Turns on the previews' backstop deadline: `timeouts.settle + grace` after a refresh
    /// starts the core fails any preview still out. `grace` is `timeouts.diff`. Call before
    /// the first refresh; without it the previews are bounded by `within` alone.
    pub fn set_preview_grace(&self, grace: Duration) {
        *lock(&self.preview_grace) = Some(grace);
    }
}

/// Runs `work` under `timeout`, answering with a failure when it passes.
///
/// `timeouts.diff` bounds one preview query once it holds a slot: ssh's approval phase and
/// the query itself, not only the query's own deadline. (The wait for a slot is not counted:
/// the core's backstop at `settle + diff` bounds it.) `work` gets a
/// child of `token`; on the timeout that child is cancelled, which makes the adapter kill and
/// reap its process group and return `Cancelled`, and that is then answered as the timeout it
/// was. A cancellation from the core (a refresh, a quit) cancels `token` itself, and stays a
/// cancellation: `Err(Cancelled)`, no answer.
async fn within<T, Fut>(
    token: &CancellationToken,
    timeout: Duration,
    what: &str,
    work: impl FnOnce(CancellationToken) -> Fut,
) -> Result<Result<T, String>, Cancelled>
where
    Fut: Future<Output = Result<Result<T, String>, Cancelled>>,
{
    let inner = token.child_token();
    let work = work(inner.clone());
    tokio::pin!(work);
    tokio::select! {
        answer = &mut work => answer,
        () = tokio::time::sleep(timeout) => {
            inner.cancel();
            match work.await {
                Err(Cancelled) if !token.is_cancelled() => {
                    Ok(Err(format!("{what} timed out after {timeout:?}")))
                }
                finished_anyway => finished_anyway,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Actions: `u` and `b`
// ---------------------------------------------------------------------------------------

/// How many of the last lines the ssh explanation reads.
const EXPLAIN_LINES: usize = 40;

impl Shell {
    /// Where `s` asks for the terminal. The TUI loop is the only one that has a terminal to
    /// lend, so only it calls this, before the first key; without it `s` answers that there is
    /// none, which is the headless case and the one the core already refuses.
    pub fn set_handoff(&self, to: UnboundedSender<Handoff>) {
        *lock(&self.handoff) = Some(to);
    }

    /// `Effect::OpenShell`: asks the TUI loop to lend the terminal to ssh, and answers the core
    /// when the loop says ssh is over.
    ///
    /// Every refusal is an answer ([`ShellEnd::NotStarted`]), delivered from a task like every
    /// other answer: the core is told why nothing happened and the status bar says it. The
    /// request is not cancellable (see [`auspex_core::effects::ShellRequest`]); the only thing
    /// that cuts the wait short is the shell shutting down, which drops it unanswered as a
    /// cancelled request is.
    fn open_shell(self: &Arc<Self>, mut request: Request<ShellRequest>) {
        let op = request.operation.clone();
        let started = self.backend.shell_command(&op).and_then(|command| {
            let sender = lock(&self.handoff)
                .clone()
                .ok_or_else(|| "there is no terminal to give ssh in this run".to_owned())?;
            let (reply, answer) = oneshot::channel();
            let (program, args) = command;
            sender
                .send(Handoff {
                    program,
                    args,
                    reply,
                })
                .map_err(|_| "the terminal is gone".to_owned())?;
            Ok(answer)
        });
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            let end = match started {
                Err(reason) => ShellEnd::NotStarted { reason },
                Ok(answer) => tokio::select! {
                    ended = answer => ended.unwrap_or_else(|_| ShellEnd::NotStarted {
                        reason: "the terminal went away before ssh ended".to_owned(),
                    }),
                    () = shell.root.cancelled() => return,
                },
            };
            shell.resolve(&mut request, end);
        });
    }

    /// Where the action log is, and who is writing it. Call before the first action; without
    /// it actions are not recorded (the demo, most tests).
    pub fn set_action_log(&self, params: OpenParams) {
        *lock(&self.action_log_params) = Some(params);
    }

    /// The last warning about something auspex could not do besides the action itself (the
    /// action log failed). Shown in the status bar; never the action's result.
    #[must_use]
    pub fn warning(&self) -> Option<String> {
        lock(&self.warning).clone()
    }

    /// Puts `text` in the log and in the status bar (see [`Shell::warning`]).
    pub fn warn(&self, text: &str) {
        self.log.line(text);
        *lock(&self.warning) = Some(text.to_owned());
        self.changed.notify_one();
    }

    /// How many times the freeze state was read on the way to an update, for tests: two for
    /// an update that went through (the core's look at the `y`, the shell's before the spawn).
    #[must_use]
    pub fn freeze_reads(&self) -> usize {
        self.freeze_reads.load(Ordering::SeqCst)
    }

    /// The streamed output of updates and builds, for the Log tab.
    #[must_use]
    pub const fn output(&self) -> &Output {
        &self.output
    }

    /// A termination signal, or the end of the run: asks the core to stop whatever runs and
    /// quit (without a question: nobody can answer one), then waits for the adapters to kill
    /// and reap what they started and for the action log to be written. The caller exits
    /// after this returns, so a process group is never left behind by a quit.
    pub async fn terminate(self: &Arc<Self>) {
        self.terminate_with(std::future::pending()).await;
    }

    /// [`Shell::terminate`] that stops waiting when `interrupt` completes (a second signal).
    ///
    /// **What leaving means for a roll.** The core is told to stop and given up to
    /// [`TERMINATE_BOUND`] to do it (the `clan` processes killed and reaped, a drain in progress
    /// cancelled and its node uncordoned): the loop does not end the moment a signal arrives. Then
    /// ([`Shell::shutdown`]) whatever is still registered as cordoned by auspex before its update
    /// started is uncordoned here with a plain bounded `kubectl`, the rows still open are closed
    /// with what is left, and everything is cancelled, so a signal, a second `q` and a forced quit
    /// all give nodes back. What could not be, and what was left on purpose, is
    /// in [`Shell::exit_report`], for the caller to say after the terminal is restored.
    pub async fn terminate_with(self: &Arc<Self>, interrupt: impl Future<Output = ()>) {
        self.unwritten.quit();
        self.send(Event::Terminate);
        let stopped = async {
            while !self.core_failed() && !self.view().quit {
                tokio::select! {
                    () = self.changed() => {}
                    () = tokio::time::sleep(Duration::from_millis(25)) => {}
                }
            }
        };
        tokio::select! {
            () = stopped => {}
            () = tokio::time::sleep(TERMINATE_BOUND) => {
                self.log.line("stopping took longer than the bound; cancelling everything");
            }
            () = interrupt => {}
        }
        if self.core_failed() {
            // Said with the rest of what the exit has to say, after the terminal is back.
            let line = "a panic in a task took the core down, so it could not stop the roll itself: auspex \
                        cancelled what was running and gave back what it holds"
                .to_owned();
            self.log.line(&line);
            lock(&self.exit_report).push(line);
        }
        self.shutdown().await;
    }

    /// Shortens (for a test) how long one last-resort `kubectl uncordon` may take at exit.
    pub fn set_last_resort_bound(&self, bound: Duration) {
        *lock(&self.last_resort_bound) = bound;
    }

    /// Lengthens (for a test) how long a quit waits for the action log's writes, in
    /// [`Shell::shutdown`] and [`Shell::record_left`]: a stalled disk must not fail a test that
    /// is not about that bound. The wait for the adapters stays [`REAP_GRACE`].
    pub fn set_log_grace(&self, grace: Duration) {
        *lock(&self.log_grace) = grace;
    }

    /// Nodes auspex could not give back, and nodes it left cordoned on purpose, each with the
    /// command that uncordons it, then what the action log may be missing: what the caller says
    /// loudly on the way out.
    #[must_use]
    pub fn exit_report(&self) -> Vec<String> {
        lock(&self.exit_report).clone()
    }

    /// The record of cordoned nodes, for a panic hook (which has no runtime to ask).
    #[must_use]
    pub fn cordons(&self) -> Arc<Cordons> {
        Arc::clone(&self.cordons)
    }

    /// The action log, opened on first use. `None` when none was configured or it could not be
    /// opened (said once as a warning: the action itself goes ahead regardless).
    async fn action_log(&self) -> Option<ActionLog> {
        self.action_log
            .get_or_try_init(|| async {
                let Some(params) = lock(&self.action_log_params).clone() else {
                    return Ok(None);
                };
                match ActionLog::open(params).await {
                    Ok(log) => Ok(Some(log)),
                    Err(e) => {
                        self.unwritten.open_failed(&e.to_string());
                        self.warn(&format!("action log: not logging: {e}"));
                        // A lock somebody holds is let go of: the next call tries again.
                        if e.is_busy() { Err(()) } else { Ok(None) }
                    }
                }
            })
            .await
            .ok()
            .cloned()
            .flatten()
    }

    /// Spawns a task that writes the action log: in `tasks`, so that a quit waits for it, and in
    /// `log_tasks`, for a test's longer wait. Every such task goes through here.
    fn spawn_log_task(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(self.log_tasks.track_future(task));
    }

    /// Notes a write of the log that is about to be made, so that an exit that comes before it
    /// lands says so. Nothing is noted for a log that is off, or that could not be opened and
    /// was warned about while auspex ran.
    fn note_write(&self, kind: LoggedKind, machine: &str, stage: Stage) -> u64 {
        let id = self.unwritten.id();
        let unusable =
            matches!(self.action_log.get(), Some(None)) && !self.unwritten.open_failed_late();
        if lock(&self.action_log_params).is_some() && !unusable {
            self.unwritten.add(id, kind, machine, stage);
        }
        id
    }

    /// At startup: closes, as interrupted, the rows an earlier auspex left open (it crashed, was
    /// killed, or quit while a log write was still waiting), so they do not read as running for
    /// ever to whatever reads the file without looking at processes. The log decides which
    /// (`ActionLog::close_interrupted`): only rows whose writer is gone, never one of a live
    /// auspex, this one or another. Only when the file exists: a run that does nothing creates
    /// no log. A task of its own, like every log call; a failure is a warning.
    pub fn close_interrupted_rows(self: &Arc<Self>) {
        let Some(path) = lock(&self.action_log_params)
            .as_ref()
            .map(|p| p.path.clone())
        else {
            return;
        };
        let shell = Arc::clone(self);
        self.spawn_log_task(async move {
            if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
                return;
            }
            let Some(log) = shell.action_log().await else {
                return;
            };
            if log.is_read_only() {
                return;
            }
            match log.close_interrupted().await {
                Ok(0) => {}
                Ok(n) => shell.log.line(&format!(
                    "action log: {n} row(s) an earlier auspex left open closed as interrupted"
                )),
                Err(e) => shell.warn(&format!(
                    "action log: the rows an earlier auspex left open were not closed: {e}"
                )),
            }
        });
    }

    /// Starts the row for an action beside it, and returns where to send how it ended.
    ///
    /// **Off the action's path** (the rule in `deploylog`'s documentation): the row is
    /// written by a task of its own, the action never waits for it, and a failure is a warning,
    /// never the action's result. The task is tracked, so a quit waits for the row to be
    /// finished (`cancelled`) before the process exits.
    fn log_action(self: &Arc<Self>, op: &auspex_core::effects::ActionRequest) -> RowSender {
        self.log_row(
            NewAction {
                kind: match op.kind {
                    ActionKind::Update => LoggedKind::Deploy,
                    // A preview's row says "preview" in the detail.
                    ActionKind::Build | ActionKind::Preview => LoggedKind::Build,
                    ActionKind::Reboot => LoggedKind::Reboot,
                    ActionKind::Rollback => LoggedKind::Rollback,
                },
                machine: op.machine.clone(),
                fleet_commit: None,
                fleet_dirty: None,
            },
            (op.kind == ActionKind::Update).then(|| op.log.unwrap_or(op.id)),
        )
    }

    /// The row for `new`, written beside whatever it records: see [`Shell::log_action`], whose
    /// rules every caller follows (a task of its own, a failure is a warning, never the
    /// action's result, tracked so a quit waits for it).
    ///
    /// `deploy` is what a later [`DeployedNote`] names this row by.
    fn log_row(self: &Arc<Self>, new: NewAction, deploy: Option<RequestId>) -> RowSender {
        let (done, outcome) = oneshot::channel();
        let shell = Arc::clone(self);
        let (written, row) = oneshot::channel();
        let entry = self.note_write(new.kind, &new.machine, Stage::NoRow);
        if let Some(deploy) = deploy {
            lock(&self.made).insert(deploy, (entry, row));
        }
        let at_the_log = AtTheLog::new(&self.at_the_log);
        self.spawn_log_task(async move {
            let _at_the_log = at_the_log;
            let Some(log) = shell.action_log().await else {
                shell.unwritten.unopened(entry);
                return;
            };
            let id = match log.start(new).await {
                Ok(id) => {
                    shell.unwritten.stage(entry, Stage::Open);
                    id
                }
                Err(e) => {
                    let why = format!("the log could not be written: {e}");
                    shell.unwritten.failed(entry, &why);
                    shell.warn(&format!("action log: this action is not logged: {e}"));
                    return;
                }
            };
            // The sender is dropped without a result only if the action's task is gone
            // (a panic): the row then says so rather than staying "running". A result that is
            // there counts before the loop's panic does.
            let outcome = tokio::select! {
                biased;
                outcome = outcome => outcome.unwrap_or(Outcome {
                    result: LoggedResult::Interrupted,
                    exit_code: None,
                    detail: None,
                }),
                () = shell.left.cancelled() => Outcome {
                    result: LoggedResult::Interrupted,
                    exit_code: None,
                    detail: Some(left_detail(
                        Vec::new(),
                        shell.left_lines.get().map_or(&[], Vec::as_slice),
                    )),
                },
            };
            match log.finish(id, outcome).await {
                // Nobody waits unless the machine says what it runs.
                Ok(()) => {
                    shell.unwritten.done(entry);
                    let _ = written.send(id);
                }
                Err(e) => {
                    let why = format!("the log could not be written: {e}");
                    shell.unwritten.failed(entry, &why);
                    shell.warn(&format!("action log: the result was not logged: {e}"));
                }
            }
        });
        RowSender {
            sender: done,
            unwritten: Arc::clone(&self.unwritten),
            id: entry,
        }
    }

    /// The loop thread panicked and auspex is going, with no way out that closes rows: closes
    /// every open one now, naming what is still cordoned with the commands (`lines`), and waits
    /// for them to be written, at most [`REAP_GRACE`]. Called from the panic hook, so no wait
    /// here is without a limit. Returns what the log may then be missing, for the hook to say.
    pub fn record_left(&self, lines: &[String]) -> Vec<String> {
        self.unwritten.quit();
        // Tried again and again: a task holds this lock for a moment. Where the panicking thread
        // holds it itself (a panic inside `open_row`) no try gets it: those rows still close,
        // below, with `lines`, but without their notes (the drain, the update's summary) and
        // exit code.
        let until = std::time::Instant::now() + ROWS_LOCK_WAIT;
        let held = loop {
            match self.rows.try_lock() {
                Ok(mut rows) => break std::mem::take(&mut *rows),
                Err(TryLockError::Poisoned(rows)) => break std::mem::take(&mut *rows.into_inner()),
                Err(TryLockError::WouldBlock) if std::time::Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => break HashMap::new(),
            }
        };
        for slot in held.into_values() {
            // Past the wrapper, which would wait for a lock to note a result there is not.
            let _ = slot.sender.sender.send(Outcome {
                result: LoggedResult::Interrupted,
                exit_code: slot.exit_code,
                detail: Some(left_detail(slot.notes, lines)),
            });
        }
        // After the sends above, which the rows' tasks then see first.
        let _ = self.left_lines.set(lines.to_vec());
        self.left.cancel();
        let until = std::time::Instant::now() + *lock(&self.log_grace);
        while self.at_the_log.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.unwritten.try_take_lines(ROWS_LOCK_WAIT)
    }

    /// Where `f` keeps freezes: call before the first one. Without it a freeze lasts for the run
    /// (the demo, most tests).
    pub fn set_freeze_store(&self, store: FreezeStore) {
        *lock(&self.freeze_store) = Some(store);
    }

    /// `Effect::SaveFreeze`: one machine's freeze or unfreeze, kept in the state file, and a row
    /// in the action log beside it (kind `freeze` or `unfreeze`).
    ///
    /// The row follows the log's rules (see [`Shell::log_action`]): written by a task of its own,
    /// a failure of the log is a warning and never the freeze's result, and the freeze never
    /// waits for it. The save itself is tracked, so a quit waits for it.
    fn save_freeze(
        self: &Arc<Self>,
        mut request: Request<auspex_core::effects::SaveFreezeRequest>,
    ) {
        let op = request.operation.clone();
        let logged = self.log_row(
            NewAction {
                kind: if op.frozen {
                    LoggedKind::Freeze
                } else {
                    LoggedKind::Unfreeze
                },
                machine: op.machine.clone(),
                fleet_commit: None,
                fleet_dirty: None,
            },
            None,
        );
        let store = lock(&self.freeze_store).clone();
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            let answer: SaveFreezeAnswer = if let Some(store) = store {
                match guarded(store.set_with(&op.machine, op.frozen, &op.also_frozen)).await {
                    Ok(saved) => saved.map_err(|e| e.to_string()),
                    Err(Panicked(why)) => Err(internal_error(&why)),
                }
            } else {
                let mut set = lock(&shell.frozen_in_memory);
                set.extend(op.also_frozen.iter().cloned());
                if op.frozen {
                    set.insert(op.machine.clone());
                } else {
                    set.remove(&op.machine);
                }
                Ok(set.clone())
            };
            let _ = logged.send(match &answer {
                Ok(_) => Outcome {
                    result: LoggedResult::Succeeded,
                    exit_code: None,
                    detail: Some(if op.frozen { "frozen" } else { "unfrozen" }.to_owned()),
                },
                Err(why) => Outcome {
                    result: LoggedResult::Failed,
                    exit_code: None,
                    detail: Some(why.clone()),
                },
            });
            shell.resolve(&mut request, answer);
        });
    }

    /// The state file as it is now, or why it cannot be read: with no file configured, what this
    /// run froze in memory.
    async fn read_freezes(&self) -> LoadFreezesAnswer {
        self.freeze_reads.fetch_add(1, Ordering::SeqCst);
        // A test's fault: reading the file panics (an update of all reads it only at the last look).
        assert!(
            self.backend.fault() != Some(&crate::demo::Fault::FreezeGate),
            "fault injected by a test: reading the freeze file panics"
        );
        let store = lock(&self.freeze_store).clone();
        match store {
            Some(store) => store.load().await.map_err(|e| e.to_string()),
            None => Ok(lock(&self.frozen_in_memory).clone()),
        }
    }

    /// `Effect::LoadFreezes`: the last look at the file before the core requests an update.
    fn load_freezes(
        self: &Arc<Self>,
        mut request: Request<auspex_core::effects::LoadFreezesRequest>,
    ) {
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            let answer = match guarded(shell.read_freezes()).await {
                Ok(answer) => answer,
                Err(Panicked(why)) => Err(internal_error(&why)),
            };
            shell.resolve(&mut request, answer);
        });
    }

    /// The last look before `clan` is started: the file is read once more, and a machine frozen
    /// in it, or a file that cannot be read, ends the update here, unstarted. The core looked at
    /// the file at the `y`; this closes the gap between that and the spawn.
    ///
    /// # Errors
    ///
    /// Why the update must not start: the machine is frozen, or the state cannot be read.
    pub async fn freeze_gate(&self, machine: &str) -> Result<(), String> {
        self.frozen_gate(machine, "updating").await
    }

    /// [`Self::freeze_gate`], saying what is not being done.
    async fn frozen_gate(&self, machine: &str, doing: &str) -> Result<(), String> {
        match self.read_freezes().await {
            Ok(set) if set.contains(machine) => Err(format!("{machine} is frozen; not {doing} it")),
            Ok(_) => Ok(()),
            Err(why) => Err(format!(
                "could not read which machines are frozen ({why}); not {doing} {machine}"
            )),
        }
    }

    /// A call to the cluster. **Answered on cancellation too**, with [`KubeReply::Cancelled`],
    /// after `kubectl` has been killed and reaped: the core uncordons a node a cancelled drain
    /// cordoned only once it knows the drain is over.
    fn kube(self: &Arc<Self>, mut request: Request<KubeRequest>) {
        let op = request.operation.clone();
        let token = self.open(op.id);
        let shell = Arc::clone(self);
        let key = op.log.map(|k| k.0);
        // A drain cordons first and leaves the node cordoned when it fails or is killed: the node is
        // auspex's from this moment, whatever happens to the core, and the machine's action-log row
        // opens with it (a drained machine whose update never starts has one too).
        if let KubeOp::Drain { node, .. } = &op.op {
            if let Some((kubectl, kubeconfig)) = self.backend.kubectl_target() {
                self.cordons
                    .register(node, kubectl, kubeconfig, op.context.clone());
            }
            if let Some(key) = key {
                self.open_row(key, node, Some("drained first (kubectl drain)"));
            }
        }
        self.tasks.spawn(async move {
            // A panic in the call is a failed call: a drain's node was registered above, so the
            // core's answer to the failure (an uncordon) and the last resort both have it.
            let answer = match guarded(shell.backend.kube(&op, &token, &|stream, text| {
                shell.output.push_to(key, stream, text);
            }))
            .await
            {
                Ok(answer) => answer.unwrap_or(Ok(KubeReply::Cancelled)),
                Err(Panicked(why)) => Err(internal_error(&why)),
            };
            shell.forget(op.id);
            if let (KubeOp::Uncordon { node }, Ok(KubeReply::Done)) = (&op.op, &answer) {
                shell.cordons.release(node);
            }
            shell.resolve(&mut request, answer);
        });
    }

    /// The core's words for the Log tab. Sanitised here: they carry machine names, tags and what
    /// `kubectl` said.
    fn log_run(&self, op: LogRequest) {
        use auspex_domain::text::sanitize_line;
        let key = Some(op.run.0);
        match op.op {
            LogOp::Begin { title, group } => {
                if group {
                    self.notifier.started(op.run);
                }
                self.output.begin_run(key, &sanitize_line(&title), group);
            }
            LogOp::Line { text } => self
                .output
                .push_to(key, Stream::Note, &sanitize_line(&text)),
            LogOp::End { text, result } => {
                // Whatever was to be told about the run has been by now.
                self.notifier.forget(op.run);
                let text = sanitize_line(&text);
                self.output.finish_run(key, &text);
                if let Some(key) = key {
                    self.close_row(key, &text, result);
                }
            }
        }
        self.changed.notify_one();
    }

    /// Takes the fleet's update lock for the request `id`, or says why not. A run with no state
    /// directory has none to take: its freezes are unknown, so it cannot update anything anyway.
    fn take_lock(&self, id: RequestId, what: &str) -> Result<(), String> {
        let Some(store) = lock(&self.freeze_store).clone() else {
            return Ok(());
        };
        let Some(dir) = store.path().parent() else {
            return Err(
                "the state file has no directory, so the update lock cannot be kept".to_owned(),
            );
        };
        let holder = format!("pid {}: {what}", std::process::id());
        let held = fleetlock::acquire(dir, store.fleet(), &holder)?;
        lock(&self.locks).insert(id, held);
        Ok(())
    }

    /// Opens the action-log row of a machine of an update of all (at its drain, or at its update,
    /// whichever comes first), keyed by the core's run number, and adds `note` to what it will say.
    fn open_row(self: &Arc<Self>, key: u64, machine: &str, note: Option<&str>) {
        let mut held = lock(&self.rows);
        let slot = held.entry(key).or_insert_with(|| {
            let row = NewAction {
                kind: LoggedKind::Deploy,
                machine: machine.to_owned(),
                fleet_commit: None,
                fleet_dirty: None,
            };
            RowSlot {
                sender: self.log_row(row, Some(RequestId(key))),
                exit_code: None,
                notes: Vec::new(),
            }
        });
        if let Some(note) = note {
            slot.notes.push(note.to_owned());
        }
        drop(held);
    }

    /// The machine's run is over: its row says how, in the words of the Log tab.
    fn close_row(&self, key: u64, text: &str, result: EndResult) {
        let Some(slot) = lock(&self.rows).remove(&key) else {
            return;
        };
        let mut detail = slot.notes;
        detail.push(text.to_owned());
        let _ = slot.sender.send(Outcome {
            result: match result {
                EndResult::Done => LoggedResult::Succeeded,
                EndResult::Cancelled => LoggedResult::Cancelled,
                EndResult::Refused | EndResult::Failed | EndResult::Skipped => LoggedResult::Failed,
            },
            exit_code: slot.exit_code,
            detail: Some(detail.join(" | ")),
        });
    }

    /// `Effect::Baseline`: one read of a machine that is about to be updated, over the ssh
    /// connection the checks use, if there is one.
    fn baseline(self: &Arc<Self>, mut request: Request<BaselineRequest>) {
        let op = request.operation.clone();
        let token = self.open(op.id);
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            let probe = ProbeRequest {
                id: op.id,
                generation: Generation::default(),
                machine: op.machine,
                class: op.class,
                target: op.target,
            };
            let outcome = match guarded(shell.backend.probe_if_connected(&probe, &token)).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(Cancelled)) => return,
                Err(Panicked(why)) => {
                    shell.warn(&internal_error(&why));
                    None
                }
            };
            shell.forget(op.id);
            shell.resolve(&mut request, outcome);
        });
    }

    /// `Effect::Watch`: [`watch_machine`] over the real probe, which never connects. Read-only.
    fn watch(self: &Arc<Self>, mut request: Request<WatchRequest>) {
        let op = request.operation.clone();
        let token = self.open(op.id);
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            let probe = ProbeRequest {
                id: op.id,
                generation: Generation::default(),
                machine: op.machine.clone(),
                class: op.class,
                target: op.target.clone(),
            };
            let look = || async {
                match guarded(shell.backend.probe_if_connected(&probe, &token)).await {
                    Ok(Ok(outcome)) => Some(outcome),
                    Ok(Err(Cancelled)) => None,
                    Err(Panicked(why)) => {
                        shell.warn(&internal_error(&why));
                        None
                    }
                }
            };
            watch_machine(&op, &token, look, |answer| {
                shell.resolve(&mut request, answer);
            })
            .await;
            if token.is_cancelled() {
                return;
            }
            shell.forget(op.id);
            shell.resolve(&mut request, WatchAnswer::Over);
        });
    }

    fn run_action(self: &Arc<Self>, mut request: Request<auspex_core::effects::ActionRequest>) {
        let op = request.operation.clone();
        // Answered on cancellation too: quitting waits for this.
        self.start_action(op, move |shell, end| shell.resolve(&mut request, end));
    }

    /// The reboot's ssh and wait, each step of it a line of the Log tab.
    async fn reboot(
        &self,
        op: &auspex_core::effects::ActionRequest,
        token: &CancellationToken,
        key: Option<u64>,
    ) -> RebootEnd {
        self.backend
            .reboot(op, token, &|text| {
                let text = auspex_domain::text::sanitize_line(text);
                self.output.push_to(key, Stream::Note, &text);
            })
            .await
    }

    /// Runs `op` and hands its end to `answer`: `Shell::run_action` without the core's
    /// request, so a test can ask for an update directly, as a core that is behind the file
    /// would.
    #[expect(clippy::too_many_lines, reason = "one branch per kind")]
    pub fn start_action(
        self: &Arc<Self>,
        op: auspex_core::effects::ActionRequest,
        answer: impl FnOnce(&Arc<Self>, ActionEnd) + Send + 'static,
    ) {
        let token = self.open(op.id);
        // A machine of an update of all writes into the run the core began for it; a lone `u` or
        // `b` begins (and ends) its own.
        let key = op.log.map(|k| k.0);
        if key.is_none() {
            self.notifier.started(op.id);
            self.output
                .begin(&format!("{} {}", op.kind.label(), op.machine));
        }
        // The action's first line, before clan's: where it builds. Auspex's own words (Note),
        // not clan's output.
        self.output.push_to(key, Stream::Note, &op.start_note());
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            // What changes a machine can lift nothing a freeze holds: asked again, here.
            let gate = if matches!(op.kind, ActionKind::Build | ActionKind::Preview) {
                Ok(())
            } else {
                // A panic reading the file is a refusal (nothing was done), not a lost answer.
                let doing = match op.kind {
                    ActionKind::Reboot => "rebooting",
                    ActionKind::Rollback => "rolling back",
                    ActionKind::Update | ActionKind::Build | ActionKind::Preview => "updating",
                };
                match guarded(shell.frozen_gate(&op.machine, doing)).await {
                    Ok(gate) => gate,
                    Err(Panicked(why)) => Err(internal_error(&why)),
                }
            };
            // The row is written only for an action that starts: a refused one is not a deploy
            // that was tried.
            let gate_refused = gate.is_err();
            let started = AtomicBool::new(false);
            let may_hold = AtomicBool::new(false);
            let (logged, ran) = if let Err(reason) = gate {
                (None, Ok(Did::Ran(Ok(Err(reason)))))
            } else if op.kind == ActionKind::Reboot {
                let logged = Some(shell.log_action(&op));
                let ran = guarded(shell.reboot(&op, &token, key)).await;
                (logged, ran.map(Did::Reboot))
            } else if op.kind == ActionKind::Preview {
                // Logged: it builds and copies. As a `build`, which the log's schema and an
                // older auspex sharing the file already know.
                let logged = Some(shell.log_action(&op));
                let say = |stream, text: &str| shell.output.push_to(key, stream, text);
                let ran = guarded(shell.backend.dry_run(&op, &may_hold, &token, &say)).await;
                (logged, ran.map(Did::Preview))
            } else if op.kind == ActionKind::Rollback {
                let logged = Some(shell.log_action(&op));
                let ran = guarded(shell.backend.rollback(&op, &token, &|stream, text| {
                    shell.output.push_to(key, stream, text);
                }))
                .await;
                (logged, ran.map(Did::Rollback))
            } else {
                // A machine of an update of all has its row open already when it was drained, and
                // closes it when its run ends (with the wait, the uncordon); a lone `u` or `b` has
                // one that ends with it.
                let logged = if let (Some(key), ActionKind::Update) = (key, op.kind) {
                    shell.open_row(key, &op.machine, None);
                    None
                } else {
                    Some(shell.log_action(&op))
                };
                // `clan` is about to be spawned (not before: resolving the pinned one can take
                // minutes, and a quit then has done nothing to the machine): a node drained for
                // it is not auspex's to put back if auspex goes away (the machine may be half
                // updated), only to say.
                let ran = guarded(shell.backend.run_action(
                    &op,
                    &token,
                    &|stream, text| {
                        shell.output.push_to(key, stream, text);
                    },
                    &|| {
                        started.store(true, Ordering::SeqCst);
                        shell.cordons.commit(&op.machine);
                    },
                ))
                .await;
                (logged, ran.map(Did::Ran))
            };
            shell.forget(op.id);
            let started = started.load(Ordering::SeqCst);
            // The switch runs in a unit of its own on the machine and goes on without auspex, which
            // only stops a rollback on its way out.
            let left_switching = matches!(
                ran,
                Ok(Did::Rollback(RollbackEnd::Cancelled { sent: true }))
            );
            let mut end = match ran {
                Ok(Did::Ran(ran)) => {
                    action_end(&shell.output, key, &op, gate_refused, started, ran)
                }
                Ok(Did::Reboot(end)) => reboot_end(&shell.output, key, end),
                Ok(Did::Preview(ran)) => preview_end(&shell.output, key, &op.machine, ran),
                Ok(Did::Rollback(end)) => rollback_end(&shell.output, key, &op, end),
                Err(why) => panicked_end(&shell.output, key, &op, gate_refused, started, &why),
            };
            if left_switching {
                let machine = auspex_domain::text::sanitize_line(&op.machine);
                lock(&shell.exit_report).push(format!("{machine}: {}", end.summary.join(" | ")));
            }
            if may_hold.load(Ordering::SeqCst) {
                end.switch_lock = Some(switch_lock_until());
            }
            if key.is_none() {
                shell.output.finish(&ended_line(&end));
            }
            // A machine of an update of all keeps its row open: what the process did is stored
            // in it, and the row closes when the machine's run does.
            if let (None, Some(key), false) = (&logged, key, gate_refused)
                && op.kind == ActionKind::Update
                && let Some(slot) = lock(&shell.rows).get_mut(&key)
            {
                slot.exit_code = end.exit_code;
                if !end.summary.is_empty() {
                    slot.notes.push(end.summary.join(" | "));
                }
            }
            // The result is the action's. The row is a record of it: a closed receiver (the
            // log task gave up) is not an error here.
            if let Some(logged) = logged {
                let _ = logged.send(outcome_of(op.kind, &end));
            }
            if matches!(end.result, ActionResult::Cancelled | ActionResult::Refused) {
                shell.notifier.forget(op.id);
            }
            let held = end.switch_lock.is_some();
            answer(&shell, end);
            if held {
                shell.release_switch_lock(op.machine.clone(), op.id);
            }
        });
    }

    /// Tells the core, once a switch lock a preview may have left behind must be free.
    fn release_switch_lock(self: &Arc<Self>, machine: String, id: RequestId) {
        let shell = Arc::clone(self);
        self.tasks.spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(LOCK_SECONDS)) => {
                    shell.send(Event::SwitchLockFree { machine, id });
                }
                () = shell.root.cancelled() => {}
            }
        });
    }
}

/// How a row of the action log ends. A preview is logged as a `build`, so its detail says
/// what it was.
fn outcome_of(kind: ActionKind, end: &ActionEnd) -> Outcome {
    let said = end.summary.join(" | ");
    let said = if kind == ActionKind::Preview && end.result != ActionResult::Succeeded {
        format!("preview: {said}")
    } else {
        said
    };
    Outcome {
        result: match end.result {
            ActionResult::Succeeded => LoggedResult::Succeeded,
            // A refused action is never logged (it has no row); `Failed` is only what this
            // match needs to say.
            ActionResult::Failed | ActionResult::Refused => LoggedResult::Failed,
            ActionResult::TimedOut => LoggedResult::TimedOut,
            ActionResult::Cancelled => LoggedResult::Cancelled,
        },
        exit_code: end.exit_code,
        detail: (!end.summary.is_empty()).then_some(said),
    }
}

/// The end of an action whose call panicked. Before `clan` was started that is a refusal like any
/// other (nothing was done to the machine); after, the machine may be half updated, so it is a
/// failure, whatever kind of action it was, and the node stays cordoned. A reboot's script may
/// have been sent, and nothing here can tell.
fn panicked_end(
    output: &Output,
    key: Option<u64>,
    op: &auspex_core::effects::ActionRequest,
    refused: bool,
    started: bool,
    Panicked(why): &Panicked,
) -> ActionEnd {
    let reboot = op.kind == ActionKind::Reboot;
    let rollback = op.kind == ActionKind::Rollback;
    if !started && !reboot && !rollback {
        let ran = Ok(Err(internal_error(why)));
        return action_end(output, key, op, refused, started, ran);
    }
    let mut end = ActionEnd::internal(why);
    if reboot {
        end.summary
            .push("the machine may be rebooting, so check it".to_owned());
    }
    if rollback {
        end.summary
            .push("a switch may be under way on the machine, so check it".to_owned());
    }
    output.push_to(key, Stream::Note, &end.summary.join(" "));
    end
}

/// What an action's task got back.
enum Did {
    /// A program that ran, or did not.
    Ran(Result<Result<ClanRun, String>, Cancelled>),
    Reboot(RebootEnd),
    /// What the dry run printed, or why there is none.
    Preview(Result<Result<Vec<String>, String>, Cancelled>),
    Rollback(RollbackEnd),
}

/// How a preview ended. Why there is none is said in the Log tab and in the status bar.
fn preview_end(
    output: &Output,
    key: Option<u64>,
    machine: &str,
    ran: Result<Result<Vec<String>, String>, Cancelled>,
) -> ActionEnd {
    let (result, summary, preview) = match ran {
        Ok(Ok(lines)) => (
            ActionResult::Succeeded,
            format!("preview: copied to {machine}, dry run as root"),
            Some(lines),
        ),
        Ok(Err(why)) => {
            output.push_to(key, Stream::Note, &why);
            (ActionResult::Failed, why, None)
        }
        Err(Cancelled) => (ActionResult::Cancelled, "cancelled".to_owned(), None),
    };
    ActionEnd {
        result,
        exit_code: None,
        summary: vec![summary],
        explanation: None,
        preview,
        switch_lock: None,
    }
}

/// When a switch lock left behind now must be free, rounded up to the minute shown.
fn switch_lock_until() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    auspex_domain::history::utc(i64::try_from(now + LOCK_SECONDS + 59).unwrap_or(i64::MAX))
}

/// Looks at a watched machine every `poll_seconds` for `timeout_seconds` and says what each look
/// found. `look` answers `None` when the watch is to stop, and `Some(None)` when there was no
/// connection to look over.
async fn watch_machine<L, F>(
    op: &WatchRequest,
    token: &CancellationToken,
    look: L,
    mut say: impl FnMut(WatchAnswer),
) where
    L: Fn() -> F,
    F: Future<Output = Option<Option<ProbeOutcome>>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(op.timeout_seconds);
    let poll = Duration::from_secs(op.poll_seconds.max(1));
    // Whether the machine is known to have the update: it succeeded, or was seen there.
    let mut reached = !op.only_if_deployed;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::select! {
            biased;
            () = token.cancelled() => return,
            () = tokio::time::sleep(poll.min(left)) => {}
        }
        let Some(outcome) = look().await else {
            return;
        };
        if let Some(seen) = watched(op, outcome.as_ref(), &mut reached) {
            let over = seen == WatchAnswer::NotDeployed;
            say(seen);
            if over {
                return;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
    }
}

/// What one look at a watched machine says; `None` when it says nothing either way.
fn watched(
    op: &WatchRequest,
    outcome: Option<&ProbeOutcome>,
    reached: &mut bool,
) -> Option<WatchAnswer> {
    match outcome {
        None => Some(WatchAnswer::NotLooked),
        Some(ProbeOutcome::Unreachable { .. }) => Some(if *reached {
            WatchAnswer::Unreachable
        } else {
            WatchAnswer::Unconfirmed
        }),
        // It answered and the probe went wrong.
        Some(ProbeOutcome::Failed { .. }) => None,
        Some(ProbeOutcome::Observed(observed)) => {
            if op.only_if_deployed && observed.current_system.as_ref() != Some(&op.expect) {
                return Some(WatchAnswer::NotDeployed);
            }
            *reached = true;
            // Darwin has no units to read, and an unreadable list is not an empty one.
            let failed = match &observed.failed_units {
                Some(failed) => failed,
                None if op.class == MachineClass::Darwin => return Some(WatchAnswer::Well),
                None => return None,
            };
            let units: Vec<String> = failed
                .iter()
                .filter(|u| op.baseline.as_ref().is_none_or(|b| !b.contains(u)))
                .cloned()
                .collect();
            Some(if units.is_empty() {
                WatchAnswer::Well
            } else {
                WatchAnswer::Failed { units }
            })
        }
    }
}

/// What a machine that did not end up on generation `number` (`store`) is in.
fn left_in(state: Option<&MachineState>, number: u64, store: &str) -> String {
    let Some(state) = state else {
        return "it does not answer: check it at the console or choose a generation in the boot \
                menu"
            .to_owned();
    };
    let profile = state.profile.map_or_else(
        || "the profile is unknown".to_owned(),
        |n| format!("the profile is at generation {n}"),
    );
    let running = match &state.current {
        Some(current) if current.as_str() == store => format!("it runs generation {number}"),
        Some(current) => format!("it runs {current}"),
        None => "what it runs is unknown".to_owned(),
    };
    let still = if state.switching {
        ", and a switch may still be running"
    } else {
        ""
    };
    format!("{profile} and {running}{still}")
}

/// What is to be said of the next boot when a switch to `store` did not end well: the profile
/// is moved, and `switch-to-configuration` installs the boot loader only after its checks.
fn next_boot(number: u64, store: &str) -> String {
    format!(
        "what boots next is not known: the boot loader may still start the system that ran before. \
         To boot generation {number} anyway (as when critical components changed): \
         {store}/bin/switch-to-configuration boot, then reboot"
    )
}

/// How a rollback ended, in the words of the status bar, the Log tab and the action log. Every
/// line names the generation.
#[expect(clippy::too_many_lines, reason = "one arm and its words per ending")]
fn rollback_end(
    output: &Output,
    key: Option<u64>,
    op: &auspex_core::effects::ActionRequest,
    end: RollbackEnd,
) -> ActionEnd {
    let (number, store) = op
        .rollback
        .as_ref()
        .map_or_else(|| (0, String::new()), |c| (c.number, c.store.to_string()));
    let described = |state: &Option<MachineState>| left_in(state.as_ref(), number, &store);
    let boots = next_boot(number, &store);
    let (result, exit_code, why) = match end {
        RollbackEnd::Done { lost } => (
            ActionResult::Succeeded,
            None,
            if lost {
                format!(
                    "rolled back: it runs generation {number}; the connection was lost during \
                     the switch, and the switch ended with success"
                )
            } else {
                format!("rolled back: it runs generation {number}")
            },
        ),
        RollbackEnd::Refused(why) => {
            let by_hand = if why == Refusal::Inhibited {
                format!(
                    ". By hand, on it: nix-env -p /nix/var/nix/profiles/system \
                     --switch-generation {number} && {store}/bin/switch-to-configuration boot, \
                     then reboot"
                )
            } else {
                String::new()
            };
            (
                ActionResult::Failed,
                None,
                format!("{}{by_hand}", why.words(number)),
            )
        }
        RollbackEnd::ProfileFailed(why) => (
            ActionResult::Failed,
            None,
            format!(
                "nix-env could not set the profile to generation {number}: {why}; the switch was \
                 not run"
            ),
        ),
        RollbackEnd::SwitchNotStarted { why, state } => (
            ActionResult::Failed,
            None,
            format!(
                "the switch to generation {number} did not run or left no result ({why}); {}; {boots}",
                described(&state)
            ),
        ),
        RollbackEnd::SwitchFailed { status, state } => {
            // 100: the boot loader is installed, and only a reboot can bring the system up.
            // 4: units failed to start, after the boot loader was installed and the system
            // activated.
            let runs_it = state
                .as_ref()
                .and_then(|s| s.current.as_ref())
                .is_some_and(|current| current.as_str() == store);
            let next = if status == 4 && runs_it {
                format!("the boot loader has generation {number} too; look at the failed units")
            } else if status == 100 {
                format!("the boot loader has generation {number}: a reboot runs it")
            } else {
                boots
            };
            (
                ActionResult::Failed,
                Some(status),
                format!(
                    "switch-to-configuration to generation {number} failed (status {status}); {}; \
                     {next}",
                    described(&state)
                ),
            )
        }
        RollbackEnd::NotRunning(state) => (
            ActionResult::Failed,
            None,
            format!(
                "the switch reported success, but generation {number} is not what runs: {}; {boots}",
                described(&state)
            ),
        ),
        RollbackEnd::Unknown { why, state } => (
            ActionResult::TimedOut,
            None,
            format!(
                "it is not known how the switch to generation {number} ended ({why}); {}. Look \
                 with: journalctl -u nixos-rebuild-switch-to-configuration",
                described(&state)
            ),
        ),
        RollbackEnd::NotStarted(why) => (
            ActionResult::Failed,
            None,
            format!("the rollback to generation {number} was not started: {why}"),
        ),
        RollbackEnd::Cancelled { sent } => (
            ActionResult::Cancelled,
            None,
            if sent {
                format!(
                    "stopped waiting: a switch to generation {number} may go on on the machine. \
                     Look with: journalctl -u nixos-rebuild-switch-to-configuration"
                )
            } else {
                format!("cancelled: nothing was sent for generation {number}")
            },
        ),
    };
    let why = auspex_domain::text::sanitize_line(&why);
    output.push_to(key, Stream::Note, &why);
    ActionEnd {
        result,
        exit_code,
        summary: vec![why],
        explanation: None,
        preview: None,
        switch_lock: None,
    }
}

/// How a reboot ended, in the words of the status bar, the Log tab and the action log.
fn reboot_end(output: &Output, key: Option<u64>, end: RebootEnd) -> ActionEnd {
    let (result, exit_code, why) = match end {
        RebootEnd::Rebooted => (
            ActionResult::Succeeded,
            None,
            "rebooted: it answers with a new boot id".to_owned(),
        ),
        RebootEnd::NotBack(why) => (
            ActionResult::TimedOut,
            None,
            format!("the reboot was asked for, and it is not back: {why}"),
        ),
        RebootEnd::MayHaveBeenAsked(why) => (
            ActionResult::TimedOut,
            None,
            format!(
                "the reboot may or may not have been asked for, and no new boot id was seen, so \
                 check it: {why}"
            ),
        ),
        RebootEnd::Errored { code, why } => (
            ActionResult::Failed,
            Some(code),
            format!(
                "sudo or systemctl reported an error (exit {code}): {why}; if a shutdown was \
                 already under way the machine may still reboot, so check it"
            ),
        ),
        RebootEnd::Refused { code, why } => (
            ActionResult::Failed,
            Some(code),
            format!(
                "sudo or systemctl could not be run (exit {code}), so nothing was asked: {why}"
            ),
        ),
        RebootEnd::NotAsked(why) => (
            ActionResult::Failed,
            None,
            format!("the reboot was not asked for: {why}"),
        ),
        RebootEnd::Cancelled(asked) => (
            ActionResult::Cancelled,
            None,
            match asked {
                Asked::No => "cancelled: the reboot was not asked for",
                Asked::Unknown => "cancelled: the machine may or may not reboot, so check it",
                Asked::Yes => {
                    "stopped waiting: the reboot was asked for and goes ahead all the same"
                }
            }
            .to_owned(),
        ),
    };
    let why = auspex_domain::text::sanitize_line(&why);
    output.push_to(key, Stream::Note, &why);
    ActionEnd {
        result,
        exit_code,
        summary: vec![why],
        explanation: None,
        preview: None,
        switch_lock: None,
    }
}

/// How an action ended, from what the backend said and what it printed.
///
/// The summary is the last few lines (stderr's when there are any), never the output; a
/// failed update also gets the plain words for an ssh failure when its output shows one.
fn action_end(
    output: &Output,
    key: Option<u64>,
    op: &auspex_core::effects::ActionRequest,
    refused: bool,
    started: bool,
    ran: Result<Result<ClanRun, String>, Cancelled>,
) -> ActionEnd {
    let summary = || {
        auspex_domain::act::summary_lines(
            &output.tail_of(key, Stream::Stderr, 8),
            &output.tail_of(key, Stream::Stdout, 8),
        )
    };
    match ran {
        // Nothing was started (the freeze file's last look said no, or no `clan` could be found or
        // run): a refusal and not a failure of the machine, which an update of all skips, and
        // puts a drained node back for. A build that did not start stays a failure.
        Ok(Err(reason)) if refused || op.kind == ActionKind::Update => {
            output.push_to(key, Stream::Note, &reason);
            ActionEnd {
                result: ActionResult::Refused,
                exit_code: None,
                summary: vec![reason],
                explanation: None,
                preview: None,
                switch_lock: None,
            }
        }
        // Stopped before `clan` was spawned (while the pinned one was being resolved), in a roll:
        // nothing was done to the machine, so a drained node is given back, as for a refusal.
        Err(Cancelled) if !started && key.is_some() && op.kind == ActionKind::Update => {
            let reason =
                "cancelled before clan was started: nothing was done to the machine".to_owned();
            output.push_to(key, Stream::Note, &reason);
            ActionEnd {
                result: ActionResult::Refused,
                exit_code: None,
                summary: vec![reason],
                explanation: None,
                preview: None,
                switch_lock: None,
            }
        }
        Err(Cancelled) => ActionEnd {
            result: ActionResult::Cancelled,
            exit_code: None,
            summary: summary(),
            explanation: None,
            preview: None,
            switch_lock: None,
        },
        Ok(Err(reason)) => {
            output.push_to(key, Stream::Note, &reason);
            ActionEnd {
                result: ActionResult::Failed,
                exit_code: None,
                summary: vec![reason],
                explanation: None,
                preview: None,
                switch_lock: None,
            }
        }
        Ok(Ok(run)) => {
            let (result, exit_code) = match run.end {
                RunEnd::Exited { code: Some(0), .. } => (ActionResult::Succeeded, Some(0)),
                RunEnd::Exited { code, .. } => (ActionResult::Failed, code),
                RunEnd::TimedOut => (ActionResult::TimedOut, None),
            };
            let ok = result == ActionResult::Succeeded;
            ActionEnd {
                result,
                exit_code,
                // Fixed text, not a line of output: an activation script prints whatever it
                // prints, and the action log holds summaries, never output. The Log tab has the
                // lines.
                summary: if ok {
                    let n = output.printed_lines_of(key);
                    vec![format!(
                        "exit 0, {n} {}",
                        if n == 1 { "line" } else { "lines" }
                    )]
                } else {
                    summary()
                },
                explanation: (!ok && op.kind == ActionKind::Update)
                    .then(|| output.last_lines_of(key, EXPLAIN_LINES))
                    .and_then(|lines| auspex_domain::act::explain_ssh_failure(&lines))
                    .map(|e| e.line()),
                preview: None,
                switch_lock: None,
            }
        }
    }
}

/// The line under an action's output.
fn ended_line(end: &ActionEnd) -> String {
    let mut line = end.result.label().to_owned();
    if let Some(code) = end.exit_code {
        let _ = write!(line, ", exit {code}");
    }
    if let Some(why) = &end.explanation {
        let _ = write!(line, ". {why}");
    }
    line
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shell {
    /// Waits for a per-machine permit, or for `token` to be cancelled first (a request
    /// cancelled while queued never starts).
    fn gate(
        &self,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<OwnedSemaphorePermit, Cancelled>> + Send + 'static {
        Self::acquire(Arc::clone(&self.limit), token)
    }

    /// [`Self::gate`] for a package-preview query: the preview pool, not the shared one.
    fn preview_gate(
        &self,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<OwnedSemaphorePermit, Cancelled>> + Send + 'static {
        Self::acquire(Arc::clone(&self.previews), token)
    }

    /// [`Self::gate`] for a count of commits behind: its own pool.
    fn behind_gate(
        &self,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<OwnedSemaphorePermit, Cancelled>> + Send + 'static {
        Self::acquire(Arc::clone(&self.behinds), token)
    }

    fn acquire(
        limit: Arc<Semaphore>,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<OwnedSemaphorePermit, Cancelled>> + Send + 'static {
        let token = token.clone();
        async move {
            tokio::select! {
                biased;
                () = token.cancelled() => Err(Cancelled),
                p = limit.acquire_owned() => p.map_err(|_| Cancelled),
            }
        }
    }

    /// Per-machine calls running now, for tests.
    #[must_use]
    pub fn running_per_machine(&self) -> usize {
        MAX_CONCURRENT - self.limit.available_permits()
    }

    /// Counts of commits behind holding a permit now, for tests.
    #[must_use]
    pub fn running_behinds(&self) -> usize {
        MAX_BEHIND_LOOKUPS - self.behinds.available_permits()
    }

    /// Preview queries holding a permit now, for tests.
    #[must_use]
    pub fn running_previews(&self) -> usize {
        MAX_PREVIEW_QUERIES - self.previews.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use auspex_effects::deploylog::Identity;

    use super::*;

    #[test]
    fn a_watch_counts_only_new_units_of_the_system_it_is_for() {
        let path = |n: u8| {
            auspex_domain::observe::StorePath::new(format!(
                "/nix/store/0123456789abcdfghijklmnpqrsvwxy{n}-nixos-system-luna"
            ))
            .unwrap()
        };
        let op = WatchRequest {
            id: RequestId(1),
            machine: "luna".to_owned(),
            class: MachineClass::Nixos,
            target: auspex_domain::fleet::Target::parse("root@luna").unwrap(),
            expect: path(1),
            only_if_deployed: false,
            baseline: Some(vec!["old.service".to_owned()]),
            timeout_seconds: 8,
            poll_seconds: 2,
        };
        let answered = |current: u8, units: &str| {
            auspex_domain::observe::parse_probe(
                &format!(
                    "auspex_probe=1\nprobe=nixos\ncurrent_system={}\nsystem_state=running\n\
                     failed_units=[{units}]\nuptime_seconds=100\nload=0.5 0.25 0.125\n\
                     root_disk_kb=1000 400 600\nauspex_end=1\n",
                    path(current)
                ),
                "",
                auspex_domain::observe::ProbeExit::Code(0),
            )
        };
        let watched = |op: &WatchRequest, outcome: &ProbeOutcome| {
            let mut reached = !op.only_if_deployed;
            watched(op, Some(outcome), &mut reached)
        };
        let old = r#"{"unit":"old.service"}"#;
        let both = r#"{"unit":"old.service"},{"unit":"new.service"}"#;
        assert_eq!(watched(&op, &answered(1, old)), Some(WatchAnswer::Well));
        assert_eq!(
            watched(&op, &answered(1, both)),
            Some(WatchAnswer::Failed {
                units: vec!["new.service".to_owned()]
            })
        );
        // After a failed update the machine has to run the new system to be watched.
        let failed = WatchRequest {
            only_if_deployed: true,
            ..op
        };
        assert_eq!(
            watched(&failed, &answered(2, both)),
            Some(WatchAnswer::NotDeployed)
        );
        assert_eq!(
            watched(
                &failed,
                &ProbeOutcome::Unreachable {
                    reason: "no route".to_owned()
                }
            ),
            Some(WatchAnswer::Unconfirmed),
            "never seen on the new system"
        );
    }

    fn watch_op(only_if_deployed: bool) -> WatchRequest {
        WatchRequest {
            id: RequestId(1),
            machine: "luna".to_owned(),
            class: MachineClass::Nixos,
            target: auspex_domain::fleet::Target::parse("root@luna").unwrap(),
            expect: auspex_domain::observe::StorePath::new(
                "/nix/store/0123456789abcdfghijklmnpqrsvwxy1-nixos-system-luna",
            )
            .unwrap(),
            only_if_deployed,
            baseline: None,
            timeout_seconds: 120,
            poll_seconds: 30,
        }
    }

    /// Runs a watch whose looks answer `looks` in order; the last repeats. Returns what was
    /// said, and at which second each look came.
    async fn run_watch(
        op: &WatchRequest,
        looks: Vec<Option<ProbeOutcome>>,
        cancel_at: Option<usize>,
    ) -> (Vec<WatchAnswer>, Vec<u64>) {
        let start = tokio::time::Instant::now();
        let token = CancellationToken::new();
        let at = std::sync::Mutex::new(Vec::new());
        let mut said = Vec::new();
        let look = || {
            let n = {
                let mut at = lock(&at);
                at.push(start.elapsed().as_secs());
                at.len() - 1
            };
            if cancel_at == Some(n) {
                token.cancel();
            }
            let outcome = looks.get(n).or_else(|| looks.last()).cloned().flatten();
            std::future::ready(Some(outcome))
        };
        watch_machine(op, &token, look, |a| said.push(a)).await;
        let at = lock(&at).clone();
        (said, at)
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_looks_four_times_and_says_every_answer() {
        let gone = Some(ProbeOutcome::Unreachable {
            reason: "no route".to_owned(),
        });
        let (said, at) = run_watch(&watch_op(false), vec![gone.clone()], None).await;
        assert_eq!(at, [30, 60, 90, 120]);
        // Repeated: the core may have cleared the line on a refresh in between.
        assert_eq!(said, vec![WatchAnswer::Unreachable; 4]);

        let (said, _) = run_watch(&watch_op(true), vec![None, gone], None).await;
        assert_eq!(said[0], WatchAnswer::NotLooked);
        assert_eq!(said[1..], vec![WatchAnswer::Unconfirmed; 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_watch_looks_no_more() {
        let (said, at) = run_watch(&watch_op(false), vec![None], Some(1)).await;
        assert_eq!(at, [30, 60]);
        assert_eq!(said.len(), 2);
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one walk through every ending")]
    fn only_a_switch_that_is_known_to_have_worked_is_a_success() {
        let store = auspex_domain::observe::StorePath::new(
            "/nix/store/0123456789abcdfghijklmnpqrsvwxy1-nixos-system-luna",
        )
        .unwrap();
        let op = auspex_core::effects::ActionRequest {
            wait_seconds: 1,
            poll_seconds: 1,
            id: RequestId(1),
            kind: ActionKind::Rollback,
            machine: "luna".to_owned(),
            class: MachineClass::Nixos,
            system: None,
            flake: "/fleet".to_owned(),
            build_host: None,
            target: Some("root@luna".to_owned()),
            log: None,
            preview: None,
            rollback: Some(auspex_core::Chosen {
                number: 57,
                store: store.clone(),
                shown: store.clone(),
                profile: 58,
                profile_store: store.clone(),
            }),
        };
        let shell = Shell::new(
            Backend::Demo(crate::demo::Demo::default()),
            Log::memory(),
            Duration::from_secs(1),
        );
        let end = |end| rollback_end(&shell.output, None, &op, end);
        for lost in [false, true] {
            let done = end(RollbackEnd::Done { lost });
            assert_eq!(done.result, ActionResult::Succeeded);
        }
        let unknown = end(RollbackEnd::Unknown {
            why: "cut".to_owned(),
            state: None,
        });
        assert_eq!(unknown.result, ActionResult::TimedOut);
        assert!(unknown.summary[0].contains("journalctl -u"), "{unknown:?}");
        let boot = format!("{store}/bin/switch-to-configuration boot");
        for bad in [
            end(RollbackEnd::SwitchFailed {
                status: 1,
                state: None,
            }),
            end(RollbackEnd::NotRunning(None)),
            end(RollbackEnd::SwitchNotStarted {
                why: "taken".to_owned(),
                state: None,
            }),
        ] {
            assert_eq!(bad.result, ActionResult::Failed, "{bad:?}");
            assert!(
                bad.summary[0].contains("what boots next is not known"),
                "{bad:?}"
            );
            assert!(bad.summary[0].contains(&boot), "{bad:?}");
        }
        let init = end(RollbackEnd::SwitchFailed {
            status: 100,
            state: None,
        });
        assert!(init.summary[0].contains("a reboot runs it"), "{init:?}");
        let inhibited = end(RollbackEnd::Refused(Refusal::Inhibited));
        assert_eq!(inhibited.result, ActionResult::Failed);
        assert!(inhibited.summary[0].contains("nothing was changed"));
        assert!(inhibited.summary[0].contains(&boot), "{inhibited:?}");
        for sent in [true, false] {
            let cancelled = end(RollbackEnd::Cancelled { sent });
            assert_eq!(cancelled.result, ActionResult::Cancelled);
            assert_eq!(
                cancelled.summary[0].contains("journalctl -u"),
                sent,
                "{cancelled:?}"
            );
        }
        let state = |current: &str, switching| {
            Some(MachineState {
                current: auspex_domain::observe::StorePath::new(current).ok(),
                profile: Some(57),
                switching,
                result: None,
            })
        };
        let other = "/nix/store/0123456789abcdfghijklmnpqrsvwxy2-nixos-system-luna";
        let units = end(RollbackEnd::SwitchFailed {
            status: 4,
            state: state(store.as_str(), false),
        });
        assert!(
            units.summary[0].contains("has generation 57 too"),
            "{units:?}"
        );
        assert!(!units.summary[0].contains("not known"), "{units:?}");
        let units = end(RollbackEnd::SwitchFailed {
            status: 4,
            state: state(other, false),
        });
        assert!(units.summary[0].contains("not known"), "{units:?}");
        for switching in [true, false] {
            let after = end(RollbackEnd::NotRunning(state(other, switching)));
            assert_eq!(
                after.summary[0].contains("a switch may still be running"),
                switching,
                "{after:?}"
            );
        }
        for refused in [
            end(RollbackEnd::ProfileFailed("no".to_owned())),
            end(RollbackEnd::NotStarted("no".to_owned())),
        ] {
            assert_eq!(refused.result, ActionResult::Failed);
        }
    }

    /// An executable `sh` script, written by another process so that no descriptor of ours is
    /// open on it when it is run.
    #[cfg(unix)]
    fn script(dir: &std::path::Path, body: &str) -> std::ffi::OsString {
        let path = dir.join("ssh");
        let status = std::process::Command::new("sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\n%s\n' "$1" > "$2" && chmod 700 "$2""#,
                "sh",
            ])
            .arg(body)
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path.into_os_string()
    }

    /// A shell over the real adapters with `body` as ssh, and a journal request allowed one
    /// second.
    #[cfg(unix)]
    fn journal_over(
        dir: &std::path::Path,
        body: &str,
    ) -> (Arc<Shell>, auspex_core::effects::JournalRequest) {
        let real = crate::backend::Real::for_actions("nix".into(), None)
            .with_ssh(script(dir, body), &dir.join("c"));
        let shell = Shell::new(
            Backend::Real(Box::new(real)),
            Log::memory(),
            Duration::from_secs(1),
        );
        let op = auspex_core::effects::JournalRequest {
            id: RequestId(1),
            generation: auspex_core::effects::Generation::default(),
            machine: "luna".to_owned(),
            target: auspex_domain::fleet::Target::parse("h").unwrap(),
            unit: auspex_domain::journal::UnitName::parse("a.service").unwrap(),
            timeout_seconds: 1,
        };
        (shell, op)
    }

    /// As below, for one machine of `:journal`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_unit_journal_query_stuck_at_approval_ends_at_its_own_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, op) = journal_over(
            dir.path(),
            r#"for a; do case "$a" in -O) exit 255;; true) exec sleep 30;; esac; done"#,
        );
        let op = UnitJournalRequest {
            id: op.id,
            machine: op.machine,
            target: op.target,
            unit: op.unit,
            since: auspex_domain::journals::Since::DEFAULT,
            timeout_seconds: op.timeout_seconds,
        };
        let got = tokio::time::timeout(
            Duration::from_secs(20),
            shell.unit_journal_answer(&op, &CancellationToken::new()),
        )
        .await
        .expect("not bounded by the request's timeout");
        assert_eq!(got, Ok(Err("journal query timed out after 1s".to_owned())));
    }

    /// The request's timeout bounds the whole call, the wait for ssh's approval included, which
    /// the adapter allows far longer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_journal_query_stuck_at_approval_ends_at_its_own_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, op) = journal_over(
            dir.path(),
            r#"for a; do case "$a" in -O) exit 255;; true) exec sleep 30;; esac; done"#,
        );
        let answer = tokio::time::timeout(
            Duration::from_secs(20),
            shell.journal_answer(&op, &CancellationToken::new()),
        )
        .await
        .expect("bounded by the request");
        assert_eq!(
            answer,
            Ok(Err("journal query timed out after 1s".to_owned()))
        );
    }

    /// Waiting for another view's ssh is not the query's time, and can still be cancelled.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_wait_for_the_turn_is_not_the_journals_time() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let (shell, mut op) = journal_over(
            dir.path(),
            &format!(
                r#"for a; do [ "$a" = -O ] && exit 0; done; : > '{}'; cat >/dev/null; exit 2"#,
                ran.display()
            ),
        );
        op.timeout_seconds = 5;
        let held = shell.view_ssh.acquire().await.unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(shell.journal_answer(&op, &cancel).await, Err(Cancelled));
        let waiting = tokio::spawn({
            let shell = Arc::clone(&shell);
            let op = op.clone();
            async move { shell.journal_answer(&op, &CancellationToken::new()).await }
        });
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(!waiting.is_finished() && !ran.exists());
        drop(held);
        let answer = tokio::time::timeout(Duration::from_secs(60), waiting)
            .await
            .expect("answered")
            .unwrap()
            .unwrap();
        assert!(ran.exists(), "{answer:?}");
        assert!(!format!("{answer:?}").contains("timed out"), "{answer:?}");
    }

    /// The adapter is given the request's timeout as the query's deadline.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_backend_gives_the_journal_query_the_requests_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, op) = journal_over(
            dir.path(),
            r#"for a; do [ "$a" = -O ] && exit 0; done; exec sleep 30"#,
        );
        let cancel = CancellationToken::new();
        let answer = tokio::time::timeout(
            Duration::from_secs(20),
            shell.backend.journal(&op, &cancel, &|_| {}),
        )
        .await
        .expect("bounded by the request")
        .unwrap();
        let why = answer.unwrap_err();
        assert!(why.starts_with("journal query timed out after 1s"), "{why}");
    }

    /// The log's limits for a test that is not about them: a stalled disk holds SQLite's lock
    /// past the product's (AUS-61). The integration tests' `common::log_params`.
    fn patient(params: OpenParams) -> OpenParams {
        OpenParams {
            busy_timeout: PATIENT,
            call_timeout: PATIENT,
            ..params
        }
    }
    const PATIENT: Duration = Duration::from_secs(300);

    /// [`Shell::set_action_log`], and a quit that waits as long for the rows.
    fn use_log(shell: &Shell, params: &OpenParams) {
        shell.set_log_grace(PATIENT);
        shell.set_action_log(params.clone());
    }

    // What a quit owes the log (AUS-61). The integration tests lengthen the wait, so that a
    // stalled disk does not fail them; these hold the product to its own, with no disk.

    /// A shell as the product makes it, as far as the log's tasks go.
    fn bare_shell() -> Arc<Shell> {
        Shell::new(
            Backend::Demo(crate::demo::Demo::default()),
            Log::memory(),
            Duration::from_secs(1),
        )
    }

    #[test]
    fn a_new_shell_waits_for_the_log_as_long_as_for_the_adapters() {
        assert_eq!(*lock(&bare_shell().log_grace), REAP_GRACE);
    }

    /// The tasks a quit waits for, and those among them that write the log. Nothing has been
    /// awaited since the spawn, so none of them has run.
    fn counted(shell: &Shell) -> (usize, usize) {
        (shell.tasks.len(), shell.log_tasks.len())
    }

    #[tokio::test]
    async fn the_task_of_a_row_is_one_a_quit_waits_for() {
        let shell = bare_shell();
        let _sender = shell.log_row(
            NewAction {
                kind: LoggedKind::Reboot,
                machine: "luna".to_owned(),
                fleet_commit: None,
                fleet_dirty: None,
            },
            None,
        );
        assert_eq!(counted(&shell), (1, 1));
        assert_eq!(shell.at_the_log.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_task_of_what_a_deploy_made_is_one_a_quit_waits_for() {
        let shell = bare_shell();
        let (_written, row) = oneshot::channel();
        lock(&shell.made).insert(RequestId(1), (0, row));
        shell.record_deployed(DeployedNote {
            action: RequestId(1),
            machine: "luna".to_owned(),
            system: auspex_domain::observe::StorePath::new(MADE).unwrap(),
            revision: None,
        });
        assert_eq!(counted(&shell), (1, 1));
    }

    #[tokio::test]
    async fn the_task_that_closes_old_rows_is_one_a_quit_waits_for() {
        let shell = bare_shell();
        shell.set_action_log(OpenParams::new(
            std::path::PathBuf::from("/nonexistent-auspex-test/log.sqlite"),
            Identity::current("test"),
            std::path::PathBuf::from("/nonexistent-auspex-test-fleet"),
        ));
        shell.close_interrupted_rows();
        assert_eq!(counted(&shell), (1, 1));
    }

    /// A quit with a log task that takes `takes`: how long the quit took, and whether the task
    /// had ended by then. On tokio's paused clock.
    async fn quit_beside_a_log_task(takes: Duration) -> (Duration, bool) {
        let shell = bare_shell();
        let ended = Arc::new(AtomicBool::new(false));
        let end = Arc::clone(&ended);
        shell.spawn_log_task(async move {
            tokio::time::sleep(takes).await;
            end.store(true, Ordering::SeqCst);
        });
        let began = tokio::time::Instant::now();
        shell.shutdown().await;
        (began.elapsed(), ended.load(Ordering::SeqCst))
    }

    #[tokio::test(start_paused = true)]
    async fn a_quit_waits_for_a_log_task_that_ends_within_the_grace() {
        let (_, ended) = quit_beside_a_log_task(REAP_GRACE * 4 / 5).await;
        assert!(ended);
    }

    #[tokio::test(start_paused = true)]
    async fn a_quit_gives_up_on_a_log_task_at_the_grace() {
        let (took, ended) = quit_beside_a_log_task(REAP_GRACE * 1000).await;
        assert!(!ended);
        assert!(
            took >= REAP_GRACE && took < REAP_GRACE + Duration::from_secs(1),
            "{took:?}"
        );
    }

    /// The panic hook's wait, for a row that is still being written: a task holds its count of
    /// `at_the_log` until it is done, as a row's task does (above).
    #[tokio::test]
    async fn a_loop_panic_waits_for_a_row_that_is_still_being_written() {
        let shell = bare_shell();
        let writing = AtTheLog::new(&shell.at_the_log);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(writing);
        });

        shell.record_left(&[]);

        assert_eq!(shell.at_the_log.load(Ordering::SeqCst), 0);
        writer.join().unwrap();
    }

    /// A shell over the real adapters, with `ssh` as the fake and a log in `dir`.
    #[cfg(unix)]
    fn history_over(dir: &std::path::Path, ssh: &str, nix: &str) -> Arc<Shell> {
        let nix_dir = dir.join("nix");
        std::fs::create_dir_all(&nix_dir).unwrap();
        let real = crate::backend::Real::for_actions(script(&nix_dir, nix), None)
            .with_ssh(script(dir, ssh), &dir.join("c"));
        let shell = Shell::new(
            Backend::Real(Box::new(real)),
            Log::memory(),
            Duration::from_secs(1),
        );
        use_log(
            &shell,
            &patient(OpenParams::new(
                dir.join("state/log.sqlite"),
                auspex_effects::deploylog::Identity::current("test"),
                std::path::PathBuf::from("/nonexistent-auspex-test-fleet"),
            )),
        );
        shell
    }

    fn timeline_request() -> TimelineRequest {
        TimelineRequest {
            id: RequestId(1),
            generation: auspex_core::effects::Generation::default(),
            machine: "luna".to_owned(),
            timeout_seconds: 20,
        }
    }

    fn generations_request() -> GenerationsRequest {
        GenerationsRequest {
            id: RequestId(2),
            generation: auspex_core::effects::Generation::default(),
            machine: "luna".to_owned(),
            target: auspex_domain::fleet::Target::parse("h").unwrap(),
            timeout_seconds: 20,
        }
    }

    const MADE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-luna";

    #[cfg(unix)]
    #[tokio::test]
    async fn a_deploys_row_gets_the_system_the_commit_and_the_local_size() {
        let dir = tempfile::tempdir().unwrap();
        let nix = format!("printf '{MADE}\\t1000\\n'");
        let shell = history_over(dir.path(), "exit 1", &nix);
        let token = CancellationToken::new();
        let empty = shell.timeline_answer(&timeline_request(), &token).await;
        assert_eq!(empty.unwrap().unwrap().entries, []);
        assert!(!dir.path().join("state").exists(), "looking makes no log");

        let done = shell.log_row(
            NewAction {
                kind: LoggedKind::Deploy,
                machine: "luna".to_owned(),
                fleet_commit: None,
                fleet_dirty: None,
            },
            Some(RequestId(7)),
        );
        let _ = done.send(Outcome {
            result: LoggedResult::Succeeded,
            exit_code: Some(0),
            detail: None,
        });
        // A note of a deploy nobody logged is dropped.
        shell.record_deployed(DeployedNote {
            action: RequestId(8),
            machine: "luna".to_owned(),
            system: auspex_domain::observe::StorePath::new(MADE).unwrap(),
            revision: None,
        });
        // A second deploy of the machine begins before the first one's probe has landed.
        let second = shell.log_row(
            NewAction {
                kind: LoggedKind::Deploy,
                machine: "luna".to_owned(),
                fleet_commit: None,
                fleet_dirty: None,
            },
            Some(RequestId(9)),
        );
        let _ = second.send(Outcome {
            result: LoggedResult::Failed,
            exit_code: Some(1),
            detail: None,
        });
        shell.record_deployed(DeployedNote {
            action: RequestId(7),
            machine: "luna".to_owned(),
            system: auspex_domain::observe::StorePath::new(MADE).unwrap(),
            revision: Some("abc1234-dirty".to_owned()),
        });
        shell.tasks.close();
        tokio::time::timeout(Duration::from_secs(20), shell.tasks.wait())
            .await
            .unwrap();
        let read = shell
            .timeline_answer(&timeline_request(), &token)
            .await
            .unwrap()
            .unwrap();
        // The first deploy's row (the one that succeeded) has it, the second's has not. The rows
        // are written by tasks of their own, so their order is not told apart here.
        assert_eq!(read.entries.len(), 2);
        let (done, failed): (Vec<_>, Vec<_>) = read
            .entries
            .iter()
            .partition(|e| e.result == Some(auspex_domain::history::Ended::Succeeded));
        assert_eq!(failed[0].system, None);
        let row = done[0];
        assert_eq!(
            row.system
                .as_ref()
                .map(auspex_domain::observe::StorePath::as_str),
            Some(MADE)
        );
        assert_eq!(row.commit.as_deref(), Some("abc1234"));
        assert_eq!(row.dirty, Some(true));
        assert_eq!(row.closure_bytes, Some(1000));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_log_that_cannot_be_opened_is_said() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("state")).unwrap();
        std::fs::write(
            dir.path().join("state/log.sqlite"),
            "not a database, at all",
        )
        .unwrap();
        let shell = history_over(dir.path(), "exit 1", "exit 1");
        let why = shell
            .timeline_answer(&timeline_request(), &CancellationToken::new())
            .await
            .unwrap()
            .unwrap_err();
        assert!(why.contains("could not be opened"), "{why}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_generations_come_over_ssh_and_a_torn_answer_is_an_error() {
        let ask = async |ssh: &str| {
            let dir = tempfile::tempdir().unwrap();
            let shell = history_over(dir.path(), ssh, "exit 1");
            shell
                .generations_answer(&generations_request(), &CancellationToken::new())
                .await
                .unwrap()
        };
        let whole = r#"for a; do [ "$a" = -O ] && exit 0; done
case "$(cat)" in *auspex_generations=1*) ;; *) exit 3;; esac
printf 'auspex_generations=1\nnow=0\ntotal=1\ng=4\t1\t\t\t\t\t\t1\nauspex_end=1\n'"#;
        let read = ask(whole).await.unwrap();
        assert_eq!(read.list[0].number, 4);
        assert!(
            read.clock_ahead.is_some_and(|d| d < 0),
            "the machine says 1970"
        );
        let torn = ask(&whole.replace(r"\nauspex_end=1", ""))
            .await
            .unwrap_err();
        assert!(torn.contains("incomplete"), "{torn}");
        let failed =
            ask(r#"for a; do [ "$a" = -O ] && exit 0; done; cat >/dev/null; exit 2"#).await;
        assert!(failed.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_generations_query_is_not_answered() {
        let dir = tempfile::tempdir().unwrap();
        let shell = history_over(
            dir.path(),
            r#"for a; do [ "$a" = -O ] && exit 0; done; exec sleep 30"#,
            "exit 1",
        );
        let token = CancellationToken::new();
        let cancel = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        });
        let answer = tokio::time::timeout(
            Duration::from_secs(10),
            shell.generations_answer(&generations_request(), &token),
        )
        .await
        .expect("cancelled");
        assert_eq!(answer, Err(Cancelled));
    }

    /// Answers the connection check, then a generations script with one generation.
    const ONE_GENERATION: &str = r"cat >/dev/null
printf 'auspex_generations=1\nnow=0\ntotal=1\ng=4\t1\t\t\t\t\t\t1\nauspex_end=1\n'";

    #[cfg(unix)]
    #[tokio::test]
    async fn an_approval_longer_than_the_requests_timeout_is_not_cut() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = format!(
            r#"for a; do case "$a" in -O) exit 255;; true) sleep 2; exit 0;; esac; done
{ONE_GENERATION}"#
        );
        let shell = history_over(dir.path(), &ssh, "exit 1");
        let request = GenerationsRequest {
            timeout_seconds: 1,
            ..generations_request()
        };
        let read = shell
            .generations_answer(&request, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(read.map(|r| r.list.len()), Ok(1));
    }

    /// The second query's ssh does not start while the first one's runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn one_views_ssh_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        let ssh = format!(
            r#"for a; do [ "$a" = -O ] && exit 0; done
if [ ! -e '{first}' ]; then : > '{first}'; exec sleep 300; fi
: > '{second}'
{ONE_GENERATION}"#,
            first = first.display(),
            second = second.display(),
        );
        let shell = history_over(dir.path(), &ssh, "exit 1");
        let ask = |token: CancellationToken| {
            let shell = Arc::clone(&shell);
            tokio::spawn(async move {
                shell
                    .generations_answer(&generations_request(), &token)
                    .await
            })
        };
        let token = CancellationToken::new();
        let old = ask(token.clone());
        tokio::time::timeout(Duration::from_secs(60), async {
            while !first.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first ssh runs");
        let new = ask(CancellationToken::new());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!second.exists(), "two ssh at once");
        token.cancel();
        assert_eq!(old.await.unwrap(), Err(Cancelled));
        let read = tokio::time::timeout(Duration::from_secs(60), new)
            .await
            .expect("its turn")
            .unwrap()
            .unwrap();
        assert!(read.is_ok(), "{read:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_log_that_was_locked_is_opened_at_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let shell = history_over(dir.path(), "exit 1", "exit 1");
        std::fs::create_dir_all(dir.path().join("state")).unwrap();
        // What the log requires of its directory, so that the lock is what refuses it.
        std::fs::set_permissions(
            dir.path().join("state"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let path = dir.path().join("state/log.sqlite");
        let holder = rusqlite::Connection::open(&path).unwrap();
        holder
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; CREATE TABLE t (a);")
            .unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        lock(&shell.action_log_params)
            .as_mut()
            .unwrap()
            .busy_timeout = Duration::from_millis(100);
        assert!(shell.action_log().await.is_none());
        let why = lock(&shell.warning).clone().expect("said");
        assert!(why.contains("locked") || why.contains("busy"), "{why}");
        holder.execute_batch("ROLLBACK").unwrap();
        drop(holder);
        assert!(shell.action_log().await.is_some());
    }

    /// Work that runs until its token is cancelled, then reports having been cancelled.
    async fn until_cancelled(token: CancellationToken) -> Result<Result<u32, String>, Cancelled> {
        token.cancelled().await;
        Err(Cancelled)
    }

    #[tokio::test(start_paused = true)]
    async fn work_that_outlives_timeouts_diff_is_cancelled_and_answered_as_a_timeout() {
        let outer = CancellationToken::new();
        // Bounded from outside too, so a `within` that never times out fails this test
        // instead of hanging it.
        let answer = tokio::time::timeout(
            Duration::from_secs(1000),
            within(
                &outer,
                Duration::from_secs(90),
                "deployed closure query",
                until_cancelled,
            ),
        )
        .await
        .expect("within returns once timeouts.diff has passed");
        assert_eq!(
            answer,
            Ok(Err("deployed closure query timed out after 90s".to_owned()))
        );
        assert!(
            !outer.is_cancelled(),
            "the timeout cancels the work, not the request's token"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancellation_from_the_core_stays_a_cancellation() {
        let outer = CancellationToken::new();
        let canceller = outer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            canceller.cancel();
        });
        let answer = within(&outer, Duration::from_secs(90), "q", until_cancelled).await;
        assert_eq!(
            answer,
            Err(Cancelled),
            "no answer: the core dropped the request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn work_that_finishes_in_time_is_answered_as_it_is() {
        let outer = CancellationToken::new();
        let answer = within(&outer, Duration::from_secs(90), "q", |_| async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(Ok(7))
        })
        .await;
        assert_eq!(answer, Ok(Ok(7)));
        let failed = within(&outer, Duration::from_secs(90), "q", |_| async {
            Ok::<Result<u32, String>, Cancelled>(Err("no".to_owned()))
        })
        .await;
        assert_eq!(failed, Ok(Err("no".to_owned())));
    }

    /// The bound covers the whole request, not only the adapter's own deadline: work that is
    /// still waiting (for a permit, or ssh's approval) when `timeouts.diff` passes is cut.
    #[tokio::test(start_paused = true)]
    async fn the_bound_covers_waiting_as_well_as_running() {
        let outer = CancellationToken::new();
        let semaphore = Arc::new(Semaphore::new(0));
        let waiting = Arc::clone(&semaphore);
        let answer = tokio::time::timeout(
            Duration::from_secs(1000),
            within(
                &outer,
                Duration::from_secs(10),
                "q",
                move |token| async move {
                    tokio::select! {
                        () = token.cancelled() => Err(Cancelled),
                        _ = waiting.acquire_owned() => Ok(Ok(1u32)),
                    }
                },
            ),
        )
        .await
        .expect("within returns once timeouts.diff has passed");
        assert_eq!(answer, Ok(Err("q timed out after 10s".to_owned())));
    }

    /// What the core writes for the Log tab can carry what `kubectl` said and what a machine
    /// printed: terminal escapes and control characters never reach the screen.
    #[test]
    fn the_cores_words_for_the_log_tab_are_sanitised() {
        let shell = Shell::new(
            Backend::Demo(crate::demo::Demo::default()),
            Log::memory(),
            Duration::from_secs(1),
        );
        let run = RequestId(7);
        let say = |op| {
            shell.log_run(LogRequest { run, op });
        };
        say(LogOp::Begin {
            title: "update \u{1b}[2Jluna".to_owned(),
            group: true,
        });
        say(LogOp::Line {
            text: "node \u{1b}[31mluna\u{1b}[0m\u{202e} said\u{7} no".to_owned(),
        });
        say(LogOp::End {
            text: "failed: \u{1b}]0;title\u{7}boom".to_owned(),
            result: EndResult::Failed,
        });
        let shown: Vec<String> = shell
            .output()
            .window(0, 10)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            shown,
            [
                "── update luna ──",
                "node luna said no",
                "── failed: boom ──"
            ]
        );
    }

    /// A stop that comes before `clan` was spawned (while the pinned one is being resolved, which
    /// can take minutes) has done nothing to the machine: in a roll it is a refusal, so the
    /// drained node is given back. After the spawn it is a cancellation, and the node stays
    /// cordoned; and a lone `u` or a build has no node to give back and says what happened.
    #[test]
    fn a_previews_row_says_that_it_was_a_preview() {
        let ran = Ok(Ok(Vec::new()));
        let done = preview_end(&Output::default(), None, "luna", ran);
        let row = outcome_of(ActionKind::Preview, &done);
        assert_eq!(
            row.detail.as_deref(),
            Some("preview: copied to luna, dry run as root")
        );
        let failed = preview_end(&Output::default(), None, "luna", Ok(Err("no".to_owned())));
        let row = outcome_of(ActionKind::Preview, &failed);
        assert_eq!(row.detail.as_deref(), Some("preview: no"));
    }

    #[test]
    fn a_cancelled_preview_is_told_as_cancelled_and_not_as_failed() {
        let end = preview_end(&Output::default(), None, "luna", Err(Cancelled));
        assert_eq!(end.result, ActionResult::Cancelled);
    }

    #[test]
    fn a_stop_before_clan_was_spawned_is_a_refusal_only_in_a_roll() {
        let request = |kind, log| auspex_core::effects::ActionRequest {
            rollback: None,
            wait_seconds: 0,
            poll_seconds: 0,
            id: RequestId(1),
            kind,
            machine: "luna".to_owned(),
            class: auspex_domain::fleet::MachineClass::Nixos,
            system: None,
            flake: "/f".to_owned(),
            build_host: None,
            target: None,
            log,
            preview: None,
        };
        let end = |kind, log: Option<RequestId>, started| {
            action_end(
                &Output::default(),
                log.map(|r| r.0),
                &request(kind, log),
                false,
                started,
                Err(Cancelled),
            )
            .result
        };
        let run = Some(RequestId(5));
        assert_eq!(end(ActionKind::Update, run, false), ActionResult::Refused);
        assert_eq!(end(ActionKind::Update, run, true), ActionResult::Cancelled);
        assert_eq!(
            end(ActionKind::Update, None, false),
            ActionResult::Cancelled
        );
        assert_eq!(end(ActionKind::Build, run, false), ActionResult::Cancelled);
    }

    fn logged_shell(dir: &std::path::Path) -> (Arc<Shell>, OpenParams) {
        let params = patient(OpenParams::new(
            dir.join("state").join("log.sqlite"),
            Identity {
                who: "tester".to_owned(),
                host: "testhost".to_owned(),
                auspex_version: "0.0.0-test".to_owned(),
            },
            // Not the log's own place: the log refuses to live in the fleet's repository.
            dir.join("fleet"),
        ));
        let shell = Shell::new(
            Backend::Demo(crate::demo::Demo::default()),
            Log::memory(),
            Duration::from_secs(1),
        );
        use_log(&shell, &params);
        (shell, params)
    }

    async fn only_detail(params: OpenParams) -> String {
        let log = ActionLog::open(params).await.unwrap();
        let rows = log.recent("luna", 10).await.unwrap();
        log.close().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows[0].detail.clone().unwrap_or_default()
    }

    /// A lone `u`, `b` or `R` and a freeze: the row's sender is its task's alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_loop_panic_closes_a_row_that_is_not_held_by_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, params) = logged_shell(dir.path());
        let sender = shell.log_row(
            NewAction {
                kind: LoggedKind::Reboot,
                machine: "luna".to_owned(),
                fleet_commit: None,
                fleet_dirty: None,
            },
            None,
        );

        shell.record_left(&["give luna back".to_owned()]);

        assert_eq!(
            only_detail(params).await,
            "auspex panicked before this was over | give luna back"
        );
        drop(sender);
    }

    /// Another thread has the lock for a moment: waited for, so the row keeps its notes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_loop_panic_waits_a_little_for_the_held_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, params) = logged_shell(dir.path());
        shell.open_row(1, "luna", Some("drained"));
        let (locked, is_locked) = std::sync::mpsc::channel();
        let other = Arc::clone(&shell);
        let holder = std::thread::spawn(move || {
            let rows = lock(&other.rows);
            locked.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            drop(rows);
        });
        is_locked.recv().unwrap();

        shell.record_left(&[]);

        holder.join().unwrap();
        assert_eq!(
            only_detail(params).await,
            "drained | auspex panicked before this was over"
        );
    }

    /// The panicking thread has the lock itself: no wait gets it, and the row closes anyway.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_loop_panic_that_holds_the_rows_still_closes_them() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, params) = logged_shell(dir.path());
        shell.open_row(1, "luna", Some("drained"));
        let rows = lock(&shell.rows);

        shell.record_left(&["give luna back".to_owned()]);

        drop(rows);
        assert_eq!(
            only_detail(params).await,
            "auspex panicked before this was over | give luna back"
        );
    }

    /// A rollback of luna under way: the script was sent to a fake ssh that never answers it.
    #[cfg(unix)]
    async fn rolling_back(dir: &std::path::Path) -> (Arc<Shell>, OpenParams) {
        let sent = dir.join("sent");
        let ssh = script(
            dir,
            &format!(
                r#"case " $* " in *" -O "*) exit 0;; esac
[ -z "$(cat)" ] && exit 0
: > '{}'
exec sleep 60"#,
                sent.display()
            ),
        );
        let real =
            crate::backend::Real::for_actions("nix".into(), None).with_ssh(ssh, &dir.join("c"));
        let shell = Shell::new(
            Backend::Real(Box::new(real)),
            Log::memory(),
            Duration::from_secs(1),
        );
        let (_, params) = logged_shell(dir);
        use_log(&shell, &params);
        let store = auspex_domain::observe::StorePath::new(MADE).unwrap();
        let op = auspex_core::effects::ActionRequest {
            wait_seconds: 1,
            poll_seconds: 1,
            id: RequestId(1),
            kind: ActionKind::Rollback,
            machine: "luna".to_owned(),
            class: MachineClass::Nixos,
            system: None,
            flake: "/fleet".to_owned(),
            build_host: None,
            target: Some("root@luna".to_owned()),
            log: None,
            preview: None,
            rollback: Some(auspex_core::Chosen {
                number: 57,
                store: store.clone(),
                shown: store.clone(),
                profile: 58,
                profile_store: store,
            }),
        };
        shell.start_action(op, |_, _| {});
        let started = std::time::Instant::now();
        while !sent.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "the script was never sent: {:?}",
                shell.log.lines()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (shell, params)
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_loop_panic_closes_the_row_of_a_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, params) = rolling_back(dir.path()).await;

        shell.record_left(&[]);

        assert_eq!(
            only_detail(params).await,
            "auspex panicked before this was over"
        );
        shell.terminate().await;
    }

    /// A signal ends in [`Shell::terminate_with`]: the exit report says where to look.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn leaving_during_a_rollback_is_in_the_exit_report() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, _) = rolling_back(dir.path()).await;

        shell.terminate().await;

        assert_eq!(
            shell.exit_report(),
            [
                "luna: stopped waiting: a switch to generation 57 may go on on the machine. \
              Look with: journalctl -u nixos-rebuild-switch-to-configuration"
            ]
        );
    }

    mod exit_history;
}
