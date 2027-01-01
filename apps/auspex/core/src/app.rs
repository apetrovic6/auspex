//! The orchestration: what to ask for, in what order, and what each answer means.
//!
//! # One refresh
//!
//! 1. [`Event::Start`] or [`Event::Refresh`] cancels whatever is still outstanding, starts a
//!    new [`Generation`] and asks for the machine list. **Nothing else.** Probes landing
//!    before the list is one of the plan's known traps.
//! 2. When the list arrives, each machine's target is resolved
//!    ([`auspex_domain::fleet::resolve_target`]) and the core asks, all at once: one probe
//!    per machine whose target parsed, one evaluation of all machines, the Prometheus query
//!    and the Alertmanager one (each if configured, neither depending on the other), and
//!    address resolution for hostname targets. A refused target gets no
//!    probe and is unreachable with its reason, as the domain decides.
//! 3. Each answer updates its own machine and nothing else. One dead or slow host never
//!    delays or changes another row.
//!
//!    The CI badge (when `[forge]` is configured) is asked **with** step 1, not after it: it
//!    reads `HEAD` of the fleet checkout and, if that is pushed, asks the forge once. It needs
//!    nothing from the machine list and the list needs nothing from it, so a slow forge cannot
//!    delay a row and a dead host cannot delay the badge. It does hold the refresh unsettled
//!    (headless mode prints `fleet_ci` with its answer in it), bounded by the shell's own
//!    timeouts and, past them, by the global deadline, which makes it `unknown`.
//! 4. Once a machine's evaluated toplevel is known and differs from its current system, and
//!    a binary cache is configured, the core asks whether that path is cached.
//! 5. When the package preview is on ([`Config::diff`]) and the answer is
//!    [`NarCache::Cached`], the core asks for both closures at once: what the machine runs
//!    ([`DeployedClosureRequest`]) and what the update would run ([`PendingClosureRequest`]).
//!    When both are in, the domain's [`diff_closures`] makes the preview and the report
//!    carries it. Any other cache answer, or no cache, makes the preview `not_cached` without
//!    asking anything. A failure of either query makes it `failed` (and cancels the other);
//!    it never changes the machine's status, and never fails the scan.
//! 6. As a machine's probe lands with a deployed commit id, the core asks how far behind `HEAD`
//!    of the fleet checkout it is ([`BehindRequest`]). No revision, or text that is not a commit
//!    id, is answered by the core itself. The answer never changes a status.
//!
//! 7. Once the fleet has settled, one machine at a time, how many of those commits touch its
//!    files ([`FilesRequest`](crate::effects::FilesRequest), `app/files.rs`).
//!
//! # Settling
//!
//! [`Model::fleet_settled`] is what headless mode waits for. It always becomes true: every
//! request either answers or is cancelled by [`Event::DeadlinePassed`], which also marks
//! whatever is still pending as timed out, except the package previews' queries, which have
//! the later deadline described next.
//!
//! The package preview's closure queries are the exception to "cancelled by the deadline".
//! They are requested late (after a probe, an evaluation and a cache lookup), so the global
//! deadline may be nearly spent when they start; cancelling them there would make a slow
//! preview into a timed-out scan. Each carries its own deadline instead, `timeouts.diff`,
//! which the shell enforces by answering with a failure, so the fleet is settled when the
//! deadline has passed *and* the last preview has answered, at most `timeouts.diff` after it
//! was requested. A refresh or a quit still cancels them like everything else.
//!
//! The core does not rely on the shell for that. A shell that knows `timeouts.diff` also
//! sends [`Event::PreviewDeadlinePassed`] at `timeouts.settle + timeouts.diff`: the core then
//! cancels any preview still outstanding and marks it `failed` ("timed out"), so the fleet
//! settles even if an adapter task never answers. Headless worst case: `settle + diff`, then the shell's own
//! wait for the cached counts of files, ended by [`Event::FilesDeadlinePassed`].

mod access;
mod act;
mod files;
mod freeze;
mod history;
mod inputs;
mod inspect;
mod journal;
mod journals;
mod listing;
mod notify;
mod preview;
mod roll;
mod rollback;
mod vars;

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use auspex_domain::access::AccessConfig;
use auspex_domain::alerts::{Assigned, assign};
use auspex_domain::behind::{BehindUnknown, DeployedCommit};
use auspex_domain::ci::{FleetCi, Plan, plan};
use auspex_domain::closure::ClosurePaths;
use auspex_domain::diff::{DiffState, PackageDiff, diff_closures};
use auspex_domain::eval::{EvalFailure, EvalOutcome};
use auspex_domain::files::FilesAnswer;
use auspex_domain::fleet::{Machine, ResolveError, ResolvedTarget, resolve_target, shared_ips};
use auspex_domain::journal::UnitName;
use auspex_domain::journals::Since;
use auspex_domain::observe::{Health, ProbeOutcome, PromSample, StorePath, merge_health};
use auspex_domain::report::{
    FleetError, FleetErrorKind, FleetFacts, MachineReport, fleet_report, machine_report,
};
use auspex_domain::runners::{ForgeAnswer, ForgeSlot, MachineFacts as RunnerMachine};
use auspex_domain::status::{Badge, MachineFacts, NarCache, Outstanding, machine_status};
use crux_core::render::render;
use crux_core::{App, Command};
pub use history::{GENERATIONS_TIMEOUT_SECONDS, TIMELINE_TIMEOUT_SECONDS};
pub use inspect::InspectEvent;
pub use journal::JOURNAL_TIMEOUT_SECONDS;

use crate::config::{Config, SavedFreezes};
use crate::effects::{
    ActionEnd, AlertsAnswer, AlertsRequest, AwaitAnswer, BehindAnswer, BehindRequest, CacheRequest,
    CancelRequest, ClosureAnswer, DeployedClosureRequest, Effect, EvalAnswer, EvalMachine,
    EvalRequest, ForgeHeadAnswer, ForgeHeadRequest, ForgeStatusAnswer, ForgeStatusRequest,
    Generation, GenerationsAnswer, InputsAnswer, InventoryAnswer, InventoryRequest, JournalAnswer,
    KubeAnswer, LoadFreezesAnswer, PendingClosureRequest, PreflightAnswer, ProbeRequest,
    PrometheusAnswer, PrometheusRequest, RequestId, ResolveRequest, RunnersRequest,
    SaveFreezeAnswer, ShellEnd, TimelineAnswer, UnitJournalAnswer, VarsAnswer, WatchAnswer,
};
use crate::view::{FreezeView, Phase, RefreshView, SearchView, SourceStatus, ViewModel, ViewState};

/// The reason a probe still out at the global deadline is shown with.
pub const PROBE_TIMED_OUT: &str = "timed out: no answer from the probe before the global deadline";
/// The reason an evaluation still out at the global deadline is shown with.
pub const EVAL_TIMED_OUT: &str = "error: the evaluation did not finish before the global deadline";
/// The reason for a machine the evaluator finished without answering for.
pub const EVAL_MISSING: &str = "error: the evaluator finished without a result for this machine";
/// The Prometheus reason when the deadline passed first.
pub const PROMETHEUS_TIMED_OUT: &str = "no answer before the global deadline";
/// The Alertmanager reason when the deadline passed first.
pub const ALERTMANAGER_TIMED_OUT: &str = "no answer before the global deadline";
/// The reason of a `failed` preview whose cache lookup failed.
pub const CACHE_LOOKUP_FAILED: &str =
    "the cache lookup failed, so the pending packages are unknown";
/// The reason of a preview that never got a query slot before the backstop deadline.
pub const PREVIEW_NO_SLOT: &str =
    "no preview slot became free before timeouts.settle + timeouts.diff passed";
/// The reason a package preview still out at the backstop deadline is `failed` with.
pub const PREVIEW_TIMED_OUT: &str =
    "timed out: the package preview did not finish before timeouts.settle + timeouts.diff";
/// The reason of a commit count still out at the global deadline.
pub const BEHIND_TIMED_OUT: &str = "no answer before the global deadline";
/// The CI badge's `reason` while its request is out.
pub const CI_CHECKING: &str = "still being checked";
/// The CI badge's `reason` when the deadline passed first.
pub const CI_TIMED_OUT: &str = "no answer before the global deadline";
/// A runners forge entry's reason when the deadline passed first.
pub const RUNNERS_TIMED_OUT: &str = "forge: no answer before the global deadline";
/// The `inventory_timed_out` fleet error's reason.
pub const INVENTORY_TIMED_OUT: &str = "the machine list did not arrive before the global deadline";

/// Everything a shell can tell the core.
///
/// Three groups. The shell sends the first and last directly. The answers in the middle are
/// built by the core itself from a resolved request, stamped with that request's generation
/// and id; a shell never constructs one.
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "`Start` carries the whole `Config` and is sent once a run; boxing it would change \
              every shell and test that starts the core, to save moves that do not matter"
)]
pub enum Event {
    // --- lifecycle --------------------------------------------------------------------
    /// Configure and start the first refresh. Sent again, it replaces the configuration and
    /// refreshes.
    Start(Config),
    /// Start everything again: cancel what is outstanding, re-read the machine list. Ignored
    /// before [`Event::Start`].
    Refresh,
    /// The shell's global deadline for refresh `generation` passed (read the generation from
    /// [`RefreshView::generation`] when the refresh starts). Everything still outstanding is
    /// cancelled and marked as timed out, so the fleet settles, except the package previews'
    /// queries ([`Event::PreviewDeadlinePassed`]). A deadline for an older generation is
    /// ignored.
    DeadlinePassed {
        /// The refresh the deadline was started for.
        generation: Generation,
    },
    /// The backstop for the package previews: `timeouts.settle + timeouts.diff` after refresh
    /// `generation` started. Every preview still outstanding is cancelled and marked `failed`
    /// (timed out), whatever its query was doing, so the fleet settles without depending on
    /// the shell having answered every query. A shell that does not send it (the previews'
    /// own deadline, enforced by the shell, still applies) loses only that guarantee. A
    /// deadline for an older generation is ignored.
    PreviewDeadlinePassed {
        /// The refresh the deadline was started for.
        generation: Generation,
    },
    /// [`crate::effects::AccessRequest`] answered: the option diff of one machine.
    AccessAnswered {
        /// The request.
        id: RequestId,
        /// Both sides, or why they cannot be compared.
        answer: Result<(AccessConfig, AccessConfig, Option<String>), String>,
    },
    /// The diff view (`d`) was opened on the selected machine: the option diff is asked for.
    AccessViewOpened,
    /// The diff view was closed.
    AccessViewClosed,
    /// Tab in the update dialog: what would the update restart? Shows the preview there is,
    /// or asks whether to make one.
    PreviewAsked,
    /// The preview was closed.
    PreviewClosed,
    /// `u` in the preview: update the machine that was previewed, not the selected one.
    UpdatePreviewed {
        /// The preview's machine.
        machine: String,
    },
    /// The shell's time for a switch lock left behind by a preview is over.
    SwitchLockFree {
        /// The machine.
        machine: String,
        /// The preview's request.
        id: RequestId,
    },
    /// The shell's preview query `id` now holds a preview slot, so its `timeouts.diff` clock
    /// has started. A query that never gets here before [`Event::PreviewDeadlinePassed`] is
    /// failed as having had no slot, not as having timed out. Ignored when stale.
    PreviewStarted {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
    },

    // --- answers (built by the core) ---------------------------------------------------
    /// [`InventoryRequest`] answered.
    InventoryAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: InventoryAnswer,
    },
    /// [`ProbeRequest`] answered.
    ProbeAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        outcome: ProbeOutcome,
    },
    /// One item of the [`EvalRequest`] stream.
    EvalAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: EvalAnswer,
    },
    /// [`PrometheusRequest`] answered.
    PrometheusAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: PrometheusAnswer,
    },
    /// [`AlertsRequest`] answered.
    AlertsAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: AlertsAnswer,
    },
    /// [`ForgeHeadRequest`] answered.
    ForgeHeadAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: ForgeHeadAnswer,
    },
    /// [`BehindRequest`] answered.
    BehindAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: BehindAnswer,
    },
    /// A headless shell has waited as long as it will for the counts of commits touching
    /// files: what is still to be listed is "not computed".
    FilesDeadlinePassed {
        /// The refresh the wait belongs to.
        generation: Generation,
    },
    /// [`FilesRequest`](crate::effects::FilesRequest) answered. Built by the core.
    FilesAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: FilesAnswer,
    },
    /// [`ForgeStatusRequest`] answered.
    ForgeStatusAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: ForgeStatusAnswer,
    },
    /// [`RunnersRequest`] answered.
    RunnersAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What the forge listed.
        answer: ForgeAnswer,
    },
    /// [`CacheRequest`] answered.
    CacheAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        cache: NarCache,
    },
    /// [`ResolveRequest`] answered.
    AddressesResolved {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        addresses: BTreeMap<String, Vec<IpAddr>>,
    },

    /// [`DeployedClosureRequest`] answered.
    DeployedClosureAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: ClosureAnswer,
    },
    /// [`PendingClosureRequest`] answered.
    PendingClosureAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: ClosureAnswer,
    },

    /// [`JournalRequest`](crate::effects::JournalRequest) answered. Built by the core.
    JournalAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: JournalAnswer,
    },

    /// [`VarsRequest`](crate::effects::VarsRequest) answered. Built by the core.
    VarsAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: VarsAnswer,
    },

    // --- view state (the shell maps keys to these) -------------------------------------
    /// Open the vars tab on the selected machine, or ask again (`v`, and `r` in the tab).
    /// Read-only. See `app/vars.rs`.
    Vars,
    /// Close the vars tab, cancelling what it waits for.
    VarsClose,
    /// Show the journal of a failed unit of the selected machine (`J`); again while it is
    /// open, the machine's next failed unit. Read-only, so it needs no act mode. See
    /// `app/journal.rs`.
    Journal,
    /// Close the journal view, cancelling what it waits for.
    JournalClose,
    /// `:inputs`, and `r` in its view: read the flake's `flake.lock`. See `app/inputs.rs`.
    Inputs,
    /// Close the inputs view.
    InputsClose,
    /// [`InputsRequest`](crate::effects::InputsRequest) answered. Built by the core.
    InputsAnswered {
        /// The request.
        id: RequestId,
        /// The inputs, or why not.
        answer: InputsAnswer,
    },
    /// `:journal`: one unit's journal from every NixOS machine. See `app/journals.rs`.
    UnitJournal {
        /// The unit.
        unit: UnitName,
        /// How far back.
        since: Since,
    },
    /// Ask every machine again.
    UnitJournalAgain,
    /// Stop waiting for the machines that have not answered.
    UnitJournalStop,
    /// Close the view, cancelling what it waits for.
    UnitJournalClose,
    /// [`UnitJournalRequest`](crate::effects::UnitJournalRequest) answered. Built by the core.
    UnitJournalAnswered {
        /// The request.
        id: RequestId,
        /// What came back.
        answer: UnitJournalAnswer,
    },
    /// Show the selected machine's history (`H`): its timeline and its generations; again
    /// while it is open, read both again. See `app/history.rs`.
    History,
    /// Close the history view, cancelling what it waits for.
    HistoryClose,
    /// Move the history view's cursor over the generations: down, or up when negative.
    HistoryCursor(i64),
    /// The rollback key: ask about the generation under the history view's cursor, or about the
    /// one an offer names. It never acts. See `app/rollback.rs`.
    Rollback,
    /// [`BaselineRequest`](crate::effects::BaselineRequest) answered. Built by the core.
    BaselineAnswered {
        /// Its id.
        id: RequestId,
        /// The probe, when there was a connection to probe over.
        outcome: Option<ProbeOutcome>,
    },
    /// Drop one offer to roll back (`Esc`): the selected machine's, or the first shown.
    OfferDismiss,
    /// [`WatchRequest`](crate::effects::WatchRequest) said something. Built by the core.
    Watched {
        /// The request.
        id: RequestId,
        /// What it saw.
        answer: WatchAnswer,
    },
    /// The generations asked for an offer. Built by the core.
    OfferGenerations {
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: GenerationsAnswer,
    },
    /// [`TimelineRequest`](crate::effects::TimelineRequest) answered. Built by the core.
    TimelineAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: TimelineAnswer,
    },
    /// [`GenerationsRequest`](crate::effects::GenerationsRequest) answered. Built by the core.
    GenerationsAnswered {
        /// The request's generation.
        generation: Generation,
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: GenerationsAnswer,
    },
    /// The config inspector (`i`): see `app/inspect.rs`.
    Inspect(InspectEvent),
    /// Down `n` rows, clamped (`j`, `5j`). The shell sends 1 when no count was typed.
    MoveDown(usize),
    /// Up `n` rows, clamped (`k`, `5k`).
    MoveUp(usize),
    /// The first row (`gg`).
    MoveTop,
    /// The last row (`G`).
    MoveBottom,
    /// Down half of a page of `n` rows (`Ctrl-d`), at least one row.
    HalfPageDown(usize),
    /// Up half of a page of `n` rows (`Ctrl-u`), at least one row.
    HalfPageUp(usize),
    /// `:filter` and `/tag=…`: show only the machines with every one of these `tag=<name>`
    /// words; none clears the filter. An unknown tag is refused and nothing changes.
    Filter(Vec<String>),
    /// `:group`: list the machines under these tags, in this order; none ends it.
    Group(Vec<String>),
    /// Put the cursor on this machine, if it is shown (`/tag=…` gives back the cursor its
    /// typing moved).
    Select(String),
    /// Set the search query (`/`), and jump to the first match at or after the selection.
    /// An empty query clears the search.
    Search(String),
    /// The next match, wrapping (`n`).
    SearchNext,
    /// The previous match, wrapping (`N`).
    SearchPrevious,
    /// Open or close the help overlay (`?`).
    ToggleHelp,
    /// Close the help overlay (`Esc` while it is open).
    CloseHelp,
    /// Toggle act mode (`A`): turning it on asks first, turning it off does not.
    ToggleAct,
    /// Update the selected machine (`u`). Act mode only; asks "update luna to …? y/N" first.
    UpdateSelected,
    /// Update every machine with an update pending, rolling per tag (`U`). Act mode only; asks
    /// one question for the whole plan (the order, how many at once, what is skipped), and
    /// each machine is checked at its turn. See `app/roll.rs`.
    UpdateAll,
    /// The words after `:update` (`tag=<t>`…, `parallel=<n>`): [`Event::UpdateAll`] over the
    /// machines with every one of the tags. No word explains the command and does nothing.
    UpdateCommand(Vec<String>),
    /// Build the selected machine's pending system here (`b`). Changes nothing on any machine,
    /// so it needs no act mode; refused for another system's machine.
    BuildSelected,
    /// Open the operator's own ssh session to the selected machine (`s`). Act mode only; the
    /// shell suspends its UI for as long as ssh runs, and answers with [`Event::ShellEnded`].
    ShellSelected,
    /// Freeze the selected machine, or ask about unfreezing it (`f`). Freezing needs no act mode
    /// and no question; unfreezing asks "unfreeze luna? y/N". A machine frozen in `config.toml`
    /// cannot be unfrozen here.
    ToggleFreeze,
    /// [`LoadFreezesRequest`](crate::effects::LoadFreezesRequest) answered: what the state file
    /// says now, read as the last look before an update is requested. Built by the core.
    FreezesLoaded {
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: LoadFreezesAnswer,
    },
    /// The answer to the open question: `true` for `y`, `false` for anything else. For a
    /// question that asks for a typed name ([`crate::ConfirmKind::UpdateTyped`]) `true` is
    /// ignored: only [`Event::ConfirmSubmit`] with the exact name confirms, and `false`
    /// cancels. For a refusal either answer just closes it.
    ConfirmAnswer(bool),
    /// A character typed into a typed confirmation. Ignored unless one is open, and for
    /// anything a machine name cannot contain.
    ConfirmChar(char),
    /// Backspace in a typed confirmation.
    ConfirmBackspace,
    /// Enter in a typed confirmation: confirms only when the text is the machine's name,
    /// exactly.
    ConfirmSubmit,
    /// The operator wants to reboot the selected machine. Act mode only; asks for the machine's
    /// name, always.
    RebootSelected,
    /// [`PreflightRequest`](crate::effects::PreflightRequest) answered: the checks before an
    /// update have what they need from the shell. Built by the core; a shell never sends it.
    PreflightAnswered {
        /// The request.
        id: RequestId,
        /// What it found.
        answer: PreflightAnswer,
    },
    /// The operator wants to quit. Cancels everything outstanding and sets
    /// [`ViewModel::quit`], except while an action is running: then it asks, and quits once
    /// the action has been stopped, killed and reaped. A second quit while it is stopping
    /// forces.
    Quit,
    /// A termination signal, or the shell tearing down: as [`Event::Quit`] without the question.
    Terminate,

    // --- the action's answer (built by the core) ----------------------------------------
    /// [`ActionRequest`](crate::effects::ActionRequest) answered: the process is over.
    ActionEnded {
        /// The request.
        id: RequestId,
        /// How it ended.
        end: ActionEnd,
    },
    /// [`ShellRequest`](crate::effects::ShellRequest) answered: ssh is over and the terminal is
    /// back. Says so in the status bar.
    ShellEnded {
        /// The request.
        id: RequestId,
        /// How it ended.
        end: ShellEnd,
    },
    /// [`KubeRequest`](crate::effects::KubeRequest) answered. Built by the core.
    KubeAnswered {
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: KubeAnswer,
    },
    /// [`AwaitRequest`](crate::effects::AwaitRequest) answered: the updated machine is healthy, or
    /// was not by the deadline. Built by the core.
    AwaitAnswered {
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: AwaitAnswer,
    },
    /// [`TreeRequest`](crate::effects::TreeRequest) answered: the state of the fleet repository, for the
    /// plan of an update of all. Built by the core.
    TreeChecked {
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: Result<auspex_domain::preflight::TreeState, String>,
    },
    /// [`FleetLockRequest`](crate::effects::FleetLockRequest) answered: the update lock is held, or
    /// why not. Built by the core.
    FleetLockAnswered {
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: Result<(), String>,
    },

    // --- the freeze's answer (built by the core) ----------------------------------------
    /// [`SaveFreezeRequest`](crate::effects::SaveFreezeRequest) answered: the machines frozen
    /// now, or why the change was not kept.
    FreezeSaved {
        /// The request.
        id: RequestId,
        /// What it answered.
        answer: SaveFreezeAnswer,
    },
}

/// What a request id is waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Inventory,
    /// The probe for this machine.
    Probe(String),
    /// The evaluation stream; ends with [`EvalAnswer::Finished`].
    Eval,
    /// One machine's evaluation, asked for on its own after an update: a stream of its own, so
    /// its `Finished` can only mark that machine's row.
    EvalOne(String),
    Prometheus,
    Alerts,
    /// `HEAD` of the fleet checkout, for the CI badge.
    ForgeHead,
    /// The forge's combined status of this commit.
    ForgeStatus(String),
    /// The runners of the forge entry at this index of `RunnersSetup::forges`.
    Runners(usize),
    /// The cache lookup for this machine.
    Cache(String),
    /// How far behind `HEAD` this machine's deployed commit is.
    Behind(String),
    /// How many of those commits touch this machine's files. Beside the scan: it holds
    /// nothing unsettled and no deadline of the scan's cancels it.
    Files(String),
    /// Address resolution for exactly these machines: its answer may update no others, so
    /// an adapter answering for a name it was not asked about can neither invent a
    /// collision nor overwrite an IP-literal target's known address.
    Resolve(BTreeSet<String>),
    /// What this machine runs (the package preview's deployed side).
    Deployed(String),
    /// What this machine's pending toplevel would run (the preview's pending side).
    Update(String),
}

impl Pending {
    /// A package-preview query: bounded by `timeouts.diff`, not by the global deadline.
    const fn is_closure(&self) -> bool {
        matches!(self, Self::Deployed(_) | Self::Update(_))
    }

    /// The global deadline leaves it running: a preview has `timeouts.diff`, and a listing of
    /// a machine's files is not part of the scan.
    const fn outlives_deadline(&self) -> bool {
        self.is_closure() || matches!(self, Self::Files(_))
    }
}

/// Which side of the preview an answer is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Deployed,
    Pending,
}

/// One machine's package preview.
#[derive(Debug, Default)]
enum DiffSlot {
    /// Nothing asked: not an update-pending machine, the preview is off, or the cache
    /// question is still out. [`Model::package_diff`] decides what the report says.
    #[default]
    Idle,
    /// Both closure queries are out or one is back; held until both answer.
    Collecting {
        deployed: Option<ClosurePaths>,
        pending: Option<ClosurePaths>,
    },
    /// Settled: computed, or failed.
    Done(PackageDiff),
}

/// The CI badge of the current refresh.
#[derive(Debug, Clone, Default)]
enum CiSlot {
    /// `[forge]` is not configured: nothing is read or asked.
    #[default]
    Off,
    /// Asked, no answer yet; the commit when `HEAD` has been read.
    Checking { commit: Option<String> },
    /// Settled.
    Done(FleetCi),
}

impl CiSlot {
    /// What the report says now: while it is out, an `unknown` that says so.
    fn report(&self) -> FleetCi {
        match self {
            Self::Off => FleetCi::off(),
            Self::Checking { commit } => FleetCi::unknown(commit.as_deref(), CI_CHECKING),
            Self::Done(ci) => ci.clone(),
        }
    }

    const fn checking(&self) -> bool {
        matches!(self, Self::Checking { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Inventory {
    #[default]
    NotStarted,
    Pending,
    Loaded,
    /// Failed or timed out; the reason is in `fleet_errors`.
    Failed,
}

/// One machine of the current generation.
#[derive(Debug)]
struct Row {
    machine: Machine,
    target: Result<ResolvedTarget, ResolveError>,
    probe: Option<ProbeOutcome>,
    eval: Option<EvalOutcome>,
    cache: NarCache,
    diff: DiffSlot,
    /// Commits behind `HEAD`; `None` until a probe says the machine is installed.
    behind: Option<BehindAnswer>,
    /// Of those, how many touch its files; `None` until it is asked.
    files: Option<FilesAnswer>,
    /// The machine's own closure (what the package preview fetched), kept when it is consistent
    /// with what the probe saw: the disk check counts only the pending paths not in it.
    deployed_paths: Option<BTreeSet<StorePath>>,
}

impl Row {
    /// A scanned machine, for a test inside the crate.
    #[cfg(test)]
    const fn new(
        machine: Machine,
        target: Result<ResolvedTarget, ResolveError>,
        probe: ProbeOutcome,
        eval: EvalOutcome,
    ) -> Self {
        Self {
            machine,
            target,
            probe: Some(probe),
            eval: Some(eval),
            cache: NarCache::NotApplicable,
            diff: DiffSlot::Idle,
            behind: None,
            files: None,
            deployed_paths: None,
        }
    }

    /// The domain's facts for this row. `outstanding` says which fleet-wide queries that
    /// feed it (Prometheus, Alertmanager) are still out.
    const fn facts(&self, outstanding: Outstanding) -> MachineFacts<'_> {
        MachineFacts {
            probe: self.probe.as_ref(),
            eval: self.eval.as_ref(),
            cache: self.cache,
            // `view` sets it: whether a machine is frozen is the model's, not the row's.
            frozen: false,
            // `view` sets it, like `frozen`.
            alerts: None,
            outstanding,
            target_error: None, // machine_report derives it from `target`
        }
    }

    /// `report` with the count of commits behind: like the preview it never changes the status,
    /// only whether the row is settled.
    fn with_behind(&self, mut report: MachineReport) -> MachineReport {
        report.settled &= self.behind != Some(Err(BehindUnknown::Checking));
        match &self.behind {
            Some(behind) => report.with_commits_behind(behind),
            None => report,
        }
    }

    /// Whether the domain would show a spinner for this row.
    fn spinning(&self) -> bool {
        let error = self.target.as_ref().err().map(|e| e.error.to_string());
        let facts = MachineFacts {
            target_error: error.as_deref(),
            ..self.facts(Outstanding::default())
        };
        machine_status(&facts).badges.iter().any(|b| b.is_spinner())
    }
}

/// The app's whole state. Private fields: a shell sees [`ViewModel`].
#[derive(Debug, Default)]
pub struct Model {
    config: Option<Config>,
    generation: Generation,
    /// The next request id. Never reset, so ids are unique for the life of the core.
    next_id: u64,
    /// Every request issued and neither answered nor cancelled.
    outstanding: BTreeMap<RequestId, Pending>,
    inventory: Inventory,
    /// The current generation's machines, sorted by name.
    rows: Vec<Row>,
    prometheus: SourceStatus,
    alertmanager: SourceStatus,
    /// Each machine's firing alerts; `None` until Alertmanager has answered, and after it
    /// failed: unknown, never "none".
    alerts: Option<Assigned>,
    /// The CI badge (`[forge]`): `HEAD` of the fleet checkout and what the forge says of it.
    ci: CiSlot,
    /// What each `[[runners.forge]]` entry has answered this refresh, by index; `None` while out.
    runners: Vec<Option<ForgeAnswer>>,
    samples: BTreeMap<String, PromSample>,
    /// Each machine's known addresses: IP-literal targets at once, hostnames once resolved.
    addresses: BTreeMap<String, Vec<IpAddr>>,
    fleet_errors: Vec<FleetError>,
    /// The deadline passed for this generation.
    deadline_passed: bool,
    /// Closure requests whose query holds a preview slot (the shell said so with
    /// [`Event::PreviewStarted`]): the rest are still waiting for one.
    started: BTreeSet<RequestId>,
    /// ... with something still outstanding.
    timed_out: bool,
    view: ViewState,
    /// Act mode. Starts off, is never persisted, and can only be turned on when
    /// [`Config::allow_act`] is set.
    act: bool,
    /// The action in progress, or the last one to end. Not in `outstanding`: a refresh must not
    /// cancel it, and it must not hold the fleet unsettled.
    action: Option<act::Action>,
    /// The update of all (`U`) in progress, or the last one to end. Its requests are not in
    /// `outstanding` either: a refresh must not cancel them (and a refresh is refused while it
    /// runs).
    roll: Option<roll::Roll>,
    /// A `u` or a `U` that is waiting for the fleet's update lock (`app/roll.rs`).
    lock_wait: Option<roll::LockWait>,
    /// The ssh session open now: the shell has the terminal until it answers. Not in
    /// `outstanding`: nothing may cancel it (see [`ShellRequest`](crate::effects::ShellRequest)).
    shell: Option<(RequestId, String)>,
    /// The question waiting for y or N.
    confirm: Option<act::Confirm>,
    /// Counts the questions asked, so a shell can tell one question from the next (it may only
    /// accept an answer to a question it has drawn).
    confirm_serial: u64,
    /// The refresh whose address resolution was cut off at its settle deadline: it never
    /// answered. An update is refused while that is the current refresh (see `app/act.rs`); the
    /// next refresh is another generation, so it starts afresh (nothing resets it).
    resolution_timed_out: Option<Generation>,
    /// The inputs view, while it is open (`app/inputs.rs`).
    inputs: Option<inputs::Open>,
    /// The journal view, while it is open (`app/journal.rs`).
    journal: Option<journal::Open>,
    /// `:journal`'s view, while it is open (`app/journals.rs`).
    unit_journal: Option<journals::Open>,
    /// How many times `:journal` has asked.
    unit_journals_asked: u64,
    /// The history view, while it is open (`app/history.rs`).
    history: Option<history::Open>,
    /// Machines watched after an update, and what was found (`app/rollback.rs`).
    offers: BTreeMap<String, rollback::Offer>,
    /// What the machine of the last `u` question ran as its checks started.
    baseline: Option<rollback::Baseline>,
    /// Machines whose update succeeded and have not been probed since (`app/history.rs`).
    deployed: BTreeMap<String, history::Awaited>,
    /// The vars tab, while it is open (`app/vars.rs`).
    vars: Option<vars::Open>,
    /// The config inspector, while it is open (`app/inspect.rs`).
    inspect: Option<inspect::Open>,
    /// Which machines are frozen: the config's and the saved ones (`app/freeze.rs`). Set by
    /// [`Event::Start`]; kept across refreshes.
    freeze: freeze::Freezes,
    /// Which machines answered, for the "unreachable" notification (`app/notify.rs`). Kept
    /// across refreshes.
    watch: notify::State,
    /// The option diff: what was asked and what is kept of it (`app/access.rs`).
    access: access::Store,
    preview: Option<preview::Preview>,
    /// Machines whose switch lock a preview's dry run may still hold, until the shell says the
    /// time is over ([`Event::SwitchLockFree`]): the preview's request, and until when.
    holds: BTreeMap<String, (RequestId, String)>,
    /// Machines whose vars, when last read, had one missing.
    missing_vars: BTreeSet<String>,
}

impl Model {
    /// Whether the fleet has settled: what headless mode runs until.
    ///
    /// True once the global deadline has passed for this refresh; otherwise once the machine
    /// list has failed, or once it has loaded, no machine shows a spinner, and no request is
    /// outstanding. The last clause is stricter than "no spinner": it also waits for
    /// Prometheus, the cache question and address resolution, so `--json` never prints a
    /// health value from ssh only because Prometheus was a moment slower, or an empty
    /// shared-IP list only because resolution was.
    #[must_use]
    pub fn fleet_settled(&self) -> bool {
        if self.deadline_passed {
            // The deadline cancelled everything except the package previews, which answer
            // within `timeouts.diff` of being requested.
            return !self.closures_outstanding();
        }
        match self.inventory {
            Inventory::NotStarted | Inventory::Pending => false,
            // The machine list failed, but the badge is not the list's: `fleet_ci` is printed
            // with its answer in it, so it is waited for (bounded, like everything else).
            Inventory::Failed => !self.ci_outstanding() && !self.runners_outstanding(),
            Inventory::Loaded => {
                self.outstanding
                    .values()
                    .all(|p| matches!(p, Pending::Files(_)))
                    && !self.rows.iter().any(Row::spinning)
            }
        }
    }

    /// The CI badge's request is out.
    fn ci_outstanding(&self) -> bool {
        self.outstanding
            .values()
            .any(|p| matches!(p, Pending::ForgeHead | Pending::ForgeStatus(_)))
    }

    /// A forge's runners request is out.
    fn runners_outstanding(&self) -> bool {
        self.outstanding
            .values()
            .any(|p| matches!(p, Pending::Runners(_)))
    }

    /// A package-preview query is out.
    fn closures_outstanding(&self) -> bool {
        self.outstanding.values().any(Pending::is_closure)
    }

    /// The package preview the report carries for `row`, whose report entry is `report`.
    ///
    /// `None` while it is unknown (the preview is off, the machine is not update pending, the
    /// cache question or the closure queries are still out). A machine whose update is
    /// pending is `not_cached` when the cache said it does not hold the pending closure or
    /// there is no cache to ask, and `failed` ([`CACHE_LOOKUP_FAILED`]) when the lookup itself
    /// failed or the deadline cut it: nobody checked, so nobody may say the path is missing.
    /// Derived here, not stored, so every way the cache question can end says the same.
    fn package_diff(&self, row: &Row, update_pending: bool) -> Option<PackageDiff> {
        self.config.as_ref()?.diff?;
        match &row.diff {
            DiffSlot::Done(diff) => Some(diff.clone()),
            DiffSlot::Idle if !update_pending => None,
            // The lookup answered "no", or there is no cache to ask: the pending closure is
            // known not to be available.
            DiffSlot::Idle
                if matches!(row.cache, NarCache::NotCached | NarCache::NotApplicable) =>
            {
                Some(PackageDiff::not_cached())
            }
            // The lookup itself failed (or the deadline cut it): nobody knows whether the cache
            // has the path, so this is a failure, not "not cached".
            DiffSlot::Idle if row.cache == NarCache::Failed => {
                Some(PackageDiff::failed(CACHE_LOOKUP_FAILED))
            }
            DiffSlot::Collecting { .. } | DiffSlot::Idle => None,
        }
    }

    /// Prometheus and Alertmanager may be configured, but there are no machines to ask
    /// about this refresh.
    fn sources_not_asked(&mut self) {
        self.prometheus.not_asked();
        self.alertmanager.not_asked();
    }

    /// Every fleet-wide request is back: the machine list, the evaluator's `Finished`, the
    /// Prometheus and Alertmanager queries and address resolution. Per-machine answers (probes, cache
    /// lookups) are the rows' own business. After the deadline nothing is outstanding, so
    /// this is true and `timed_out` says why the report is not settled.
    fn scan_complete(&self) -> bool {
        matches!(self.inventory, Inventory::Loaded | Inventory::Failed)
            && !self.outstanding.values().any(|p| {
                matches!(
                    p,
                    Pending::Inventory
                        | Pending::Eval
                        | Pending::Prometheus
                        | Pending::Alerts
                        | Pending::ForgeHead
                        | Pending::ForgeStatus(_)
                        | Pending::Runners(_)
                        | Pending::Resolve(_)
                )
            })
    }

    /// The ssh target of `name`, when it has a usable one.
    fn target_of(&self, name: &str) -> Option<String> {
        self.rows
            .iter()
            .find(|r| r.machine.name == name)
            .and_then(|r| r.target.as_ref().ok())
            .map(|t| t.target.to_string())
    }

    fn names(&self) -> Vec<&str> {
        self.rows.iter().map(|r| r.machine.name.as_str()).collect()
    }

    fn row_mut(&mut self, name: &str) -> Option<&mut Row> {
        self.rows.iter_mut().find(|r| r.machine.name == name)
    }

    fn issue(&mut self, pending: Pending) -> RequestId {
        let id = RequestId(self.next_id);
        self.next_id += 1;
        self.outstanding.insert(id, pending);
        id
    }

    /// Takes `id` off the outstanding list if it belongs to the current generation and is
    /// waiting for what `is` accepts. Anything else is a stale or cancelled answer, and the
    /// caller drops it.
    fn accept(
        &mut self,
        generation: Generation,
        id: RequestId,
        is: impl Fn(&Pending) -> bool,
    ) -> Option<Pending> {
        if generation != self.generation || !self.outstanding.get(&id).is_some_and(is) {
            return None;
        }
        self.outstanding.remove(&id)
    }

    /// Cancels every outstanding request, in id order, and closes the views of one machine.
    fn cancel_all(&mut self) -> Vec<Command<Effect, Event>> {
        let mut commands = self.cancel_where(|_| true);
        commands.extend(self.close_views());
        commands
    }

    /// Closes the views of one machine (`J`, `H`, `v`, `i`; at most one is open), cancelling
    /// what they wait for.
    fn close_views(&mut self) -> Vec<Command<Effect, Event>> {
        let mut commands = journal::close_commands(self);
        commands.extend(history::close_commands(self));
        commands.extend(vars::close_commands(self));
        commands.extend(inspect::close_commands(self));
        commands.extend(journals::close_commands(self));
        commands.extend(inputs::close_commands(self));
        commands
    }

    /// Cancels, in id order, every outstanding request `which` accepts, and forgets it.
    fn cancel_where(&mut self, which: impl Fn(&Pending) -> bool) -> Vec<Command<Effect, Event>> {
        let ids: Vec<RequestId> = self
            .outstanding
            .iter()
            .filter(|(_, pending)| which(pending))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .map(|id| {
                self.outstanding.remove(&id);
                Command::notify_shell(CancelRequest { id }).into()
            })
            .collect()
    }

    fn health(&self, row: &Row) -> Health {
        let ssh = match &row.probe {
            Some(ProbeOutcome::Observed(o)) => Some(&o.ssh_health),
            _ => None,
        };
        let prom = self.config.as_ref().and_then(|c| c.prometheus.as_ref());
        let sample = prom.and_then(|p| self.samples.get(p.instance_for(&row.machine.name)));
        merge_health(ssh, sample, prom.map_or(0, |p| p.max_age_seconds))
    }
}

/// The app.
#[derive(Debug, Default)]
pub struct Auspex;

impl App for Auspex {
    type Event = Event;
    type Model = Model;
    type ViewModel = ViewModel;
    type Effect = Effect;

    fn update(&self, event: Event, model: &mut Model) -> Command<Effect, Event> {
        #[cfg(feature = "fault-injection")]
        crate::fault::check(model.config.as_ref().map(|c| c.flake.as_str()));
        let command = route(event, model);
        // After every event, as these depend on all of the state and not on one answer. A
        // comparison nobody is looking at any more is cancelled, and the vars tab gives way to
        // whoever holds `clan`; those cancels go out ahead of what the event asked for.
        let mut commands = access::reap(model);
        commands.extend(vars::yield_clan(model));
        preview::reap(model);
        preview::announce(model);
        // Whether to ask for, or give up, a count of the commits touching a machine's files.
        let mut later = files::schedule(model);
        // And any event may be the one that settles the refresh.
        later.extend(notify::after(model));
        if commands.is_empty() && later.is_empty() {
            return command;
        }
        commands.push(command);
        commands.extend(later);
        Command::all(commands)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one field of the view after another; split, it stops reading as the view"
    )]
    fn view(&self, model: &Model) -> ViewModel {
        let shared = shared_ips(&model.addresses);
        let prometheus_out = model
            .outstanding
            .values()
            .any(|p| *p == Pending::Prometheus);
        let alerts_out = model.outstanding.values().any(|p| *p == Pending::Alerts);
        let machines = model
            .rows
            .iter()
            .map(|r| {
                let mut report = machine_report(
                    &r.machine,
                    &r.target,
                    &MachineFacts {
                        frozen: model.freeze.is_frozen(&r.machine.name),
                        alerts: model
                            .alerts
                            .as_ref()
                            .and_then(|a| a.machines.get(&r.machine.name))
                            .map(Vec::as_slice),
                        ..r.facts(Outstanding {
                            prometheus: prometheus_out,
                            alerts: alerts_out,
                        })
                    },
                    model.health(r),
                    &shared,
                );
                // The preview never changes the status, the badges or whether the scan
                // succeeded; it only holds the machine unsettled while its closures are
                // being queried, so `--json` is not printed with the field still to come.
                report.settled &= !matches!(r.diff, DiffSlot::Collecting { .. });
                let report = r.with_files(r.with_behind(report), model.counts_files());
                match model.package_diff(r, report.status == Badge::UpdatePending) {
                    Some(diff) => report.with_package_diff(diff),
                    None => report,
                }
            })
            .collect();
        // The fleet errors and the timed-out flag go into the report, which is what `--json`
        // prints: a failed list must not read as a settled, empty fleet. `report.settled`
        // is the domain's ("the scan completed cleanly"); `refresh.settled` below is
        // "nothing more will change", which is what headless mode waits for.
        // Which machines were frozen with `f` is not known: the report says so in band, because
        // every `frozen: false` in it is then only what the config declares, and a reader that
        // updates "every machine whose `frozen` is false" would update the ones the operator froze.
        let mut errors = model.fleet_errors.clone();
        if let SavedFreezes::Unknown(why) = model.freeze.saved() {
            errors.push(FleetError::new(
                FleetErrorKind::FreezesUnknown,
                &format!(
                    "freezes made with f are unknown, so `frozen` is only what the config declares \
                     and nothing is updated: {why}"
                ),
            ));
        }
        let report = fleet_report(
            machines,
            shared,
            FleetFacts {
                scan_complete: model.scan_complete(),
                timed_out: model.timed_out,
                errors: errors.clone(),
                fleet_ci: model.ci.report(),
                runners: runners_report(model),
            },
        );
        let settled = model.fleet_settled();
        let (mode, action, confirm) = act::views(model);

        let names = model.names();
        let phase = match model.inventory {
            Inventory::NotStarted => Phase::NotStarted,
            _ if settled => Phase::Settled,
            Inventory::Pending => Phase::ListingMachines,
            Inventory::Loaded | Inventory::Failed => Phase::Scanning,
        };
        let list = listing::view(model, &report.machines);
        ViewModel {
            refresh: RefreshView {
                generation: model.generation,
                phase,
                pending_machines: model.rows.iter().filter(|r| r.spinning()).count(),
                diffs_pending: model
                    .rows
                    .iter()
                    .filter(|r| matches!(r.diff, DiffSlot::Collecting { .. }))
                    .count(),
                settled,
                timed_out: model.timed_out,
                ci_checking: model.ci.checking(),
                files_pending: model
                    .outstanding
                    .values()
                    .any(|p| matches!(p, Pending::Files(_))),
            },
            report,
            prometheus: model.prometheus.clone(),
            alertmanager: model.alertmanager.clone(),
            alerts_unmatched: model.alerts.as_ref().map_or(0, |a| a.unmatched),
            binary_cache: model.config.as_ref().is_some_and(|c| c.binary_cache),
            selected: model.view.index(&names),
            list,
            search: (!model.view.query.is_empty()).then(|| SearchView {
                query: model.view.query.clone(),
                matches: listing::matches(model, &names),
            }),
            help_open: model.view.help_open,
            inputs: inputs::view(model),
            journal: journal::view(model),
            unit_journal: journals::view(model),
            history: history::view(model),
            vars: vars::view(model),
            inspector: inspect::view(model),
            access: access::view(model),
            preview: preview::view(model),
            offers: rollback::views(model),
            quit: model.view.quit,
            mode,
            action,
            confirm,
            notice: model.view.notice.clone(),
            freeze: view_freeze(model),
            roll: model.roll.as_ref().map(roll::Roll::view),
        }
    }
}

/// The routing table: one event to what it changes and asks for.
#[expect(
    clippy::too_many_lines,
    reason = "one arm per event, in the order the events are declared; split, it stops reading as the routing table"
)]
fn route(event: Event, model: &mut Model) -> Command<Effect, Event> {
    match event {
        Event::Start(config) => {
            model.watch = notify::State::default();
            model.freeze = freeze::Freezes::new(&config.freeze);
            model.config = Some(config);
            refresh(model)
        }
        Event::Refresh if matches!(model.lock_wait, Some(roll::LockWait::Reboot { .. })) => {
            model.notice("a reboot is starting: refresh when it has started")
        }
        Event::Refresh if model.roll_active() || model.lock_wait.is_some() => {
            let text = format!(
                "{} is running: refresh when it has ended",
                model.run_called()
            );
            model.notice(text)
        }
        Event::Refresh if model.config.is_some() => refresh(model),
        Event::Refresh => Command::done(),
        Event::DeadlinePassed { generation } => deadline(model, generation),
        Event::PreviewDeadlinePassed { generation } => preview_deadline(model, generation),
        Event::PreviewStarted { generation, id } => preview_started(model, generation, id),
        Event::InventoryAnswered {
            generation,
            id,
            answer,
        } => match model.accept(generation, id, |p| *p == Pending::Inventory) {
            Some(_) => inventory_answered(model, answer),
            None => Command::done(),
        },
        Event::ProbeAnswered {
            generation,
            id,
            outcome,
        } => match model.accept(generation, id, |p| matches!(p, Pending::Probe(_))) {
            Some(Pending::Probe(name)) => probe_answered(model, &name, outcome),
            // The baseline probe of a machine of an update of all is not in `outstanding`.
            _ => roll::probed(model, id, &outcome).unwrap_or_else(Command::done),
        },
        Event::EvalAnswered {
            generation,
            id,
            answer,
        } => eval_answered(model, generation, id, answer),
        Event::PrometheusAnswered {
            generation,
            id,
            answer,
        } => prometheus_answered(model, generation, id, answer),
        Event::AlertsAnswered {
            generation,
            id,
            answer,
        } => alerts_answered(model, generation, id, answer),
        Event::ForgeHeadAnswered {
            generation,
            id,
            answer,
        } => forge_head_answered(model, generation, id, answer),
        Event::BehindAnswered {
            generation,
            id,
            answer,
        } => behind_answered(model, generation, id, answer),
        Event::FilesAnswered {
            generation,
            id,
            answer,
        } => files::answered(model, generation, id, answer),
        Event::FilesDeadlinePassed { generation } => files::deadline(model, generation),
        Event::ForgeStatusAnswered {
            generation,
            id,
            answer,
        } => forge_status_answered(model, generation, id, answer),
        Event::RunnersAnswered {
            generation,
            id,
            answer,
        } => runners_answered(model, generation, id, answer),
        Event::CacheAnswered {
            generation,
            id,
            cache,
        } => match model.accept(generation, id, |p| matches!(p, Pending::Cache(_))) {
            Some(Pending::Cache(name)) => {
                if let Some(row) = model.row_mut(&name) {
                    // `Pending` or `NotApplicable` from the shell is not an answer; read
                    // either as a failed lookup so the row cannot wait forever.
                    row.cache = match cache {
                        NarCache::Pending | NarCache::NotApplicable => NarCache::Failed,
                        answered => answered,
                    };
                }
                Command::all([ask_closures(model, &name), render()])
            }
            _ => Command::done(),
        },
        Event::DeployedClosureAnswered {
            generation,
            id,
            answer,
        } => closure_event(model, generation, id, Side::Deployed, answer),
        Event::PendingClosureAnswered {
            generation,
            id,
            answer,
        } => closure_event(model, generation, id, Side::Pending, answer),
        Event::AddressesResolved {
            generation,
            id,
            addresses,
        } => match model.accept(generation, id, |p| matches!(p, Pending::Resolve(_))) {
            Some(Pending::Resolve(asked)) => {
                for (name, ips) in addresses {
                    if asked.contains(&name) {
                        model.addresses.insert(name, ips);
                    }
                }
                render()
            }
            _ => Command::done(),
        },
        event @ (Event::Quit
        | Event::Terminate
        | Event::ToggleAct
        | Event::UpdateSelected
        | Event::RebootSelected
        | Event::PreviewAsked
        | Event::PreviewClosed
        | Event::UpdatePreviewed { .. }
        | Event::SwitchLockFree { .. }
        | Event::Rollback
        | Event::HistoryCursor(_)
        | Event::OfferDismiss
        | Event::BaselineAnswered { .. }
        | Event::Watched { .. }
        | Event::OfferGenerations { .. }
        | Event::UpdateAll
        | Event::UpdateCommand(_)
        | Event::KubeAnswered { .. }
        | Event::AwaitAnswered { .. }
        | Event::TreeChecked { .. }
        | Event::FleetLockAnswered { .. }
        | Event::BuildSelected
        | Event::ShellSelected
        | Event::ConfirmAnswer(_)
        | Event::ConfirmChar(_)
        | Event::ConfirmBackspace
        | Event::ConfirmSubmit
        | Event::PreflightAnswered { .. }
        | Event::ShellEnded { .. }
        | Event::ActionEnded { .. }) => act::event(model, event),
        Event::Journal => journal::press(model),
        Event::Inputs => inputs::open(model),
        Event::InputsClose => {
            let mut commands = inputs::close_commands(model);
            commands.push(render());
            Command::all(commands)
        }
        Event::InputsAnswered { id, answer } => inputs::answered(model, id, answer),
        Event::AccessAnswered { id, answer } => access::answered(model, id, answer),
        Event::AccessViewOpened => access::open_view(model),
        Event::AccessViewClosed => access::close_view(model),
        Event::UnitJournal { unit, since } => journals::open(model, unit, since),
        Event::UnitJournalAgain => journals::again(model),
        Event::UnitJournalStop => journals::stop(model),
        Event::UnitJournalClose => {
            let mut commands = journals::close_commands(model);
            commands.push(render());
            Command::all(commands)
        }
        Event::UnitJournalAnswered { id, answer } => journals::answered(model, id, answer),
        Event::JournalClose => {
            let mut commands = journal::close_commands(model);
            commands.push(render());
            Command::all(commands)
        }
        Event::JournalAnswered {
            generation,
            id,
            answer,
        } => journal::answered(model, generation, id, answer),
        Event::History => history::press(model),
        Event::HistoryClose => {
            let mut commands = history::close_commands(model);
            commands.push(render());
            Command::all(commands)
        }
        Event::TimelineAnswered {
            generation,
            id,
            answer,
        } => history::timeline_answered(model, generation, id, answer),
        Event::GenerationsAnswered {
            generation,
            id,
            answer,
        } => history::generations_answered(model, generation, id, answer),
        Event::Vars => vars::press(model),
        Event::VarsClose => {
            let mut commands = vars::close_commands(model);
            commands.push(render());
            Command::all(commands)
        }
        Event::VarsAnswered {
            generation,
            id,
            answer,
        } => vars::answered(model, generation, id, answer),
        Event::Inspect(event) => inspect::event(model, event),
        Event::ToggleFreeze => freeze::toggle(model),
        Event::FreezeSaved { id, answer } => freeze::saved(model, id, answer),
        Event::FreezesLoaded { id, answer } => freeze::loaded(model, id, answer),
        view_event => {
            view_update(model, view_event);
            let mut commands = journal::follow_selection(model);
            commands.extend(history::follow_selection(model));
            commands.extend(vars::follow_selection(model));
            commands.extend(inspect::follow_selection(model));
            commands.push(render());
            Command::all(commands)
        }
    }
}

/// Which machines are frozen, as the view says it (and as `U` asks it: [`FreezeView::frozen`]).
fn view_freeze(model: &Model) -> FreezeView {
    FreezeView {
        declared: model.freeze.declared().clone(),
        run_only: model.freeze.run_only().clone(),
        saved: match model.freeze.saved() {
            SavedFreezes::Known(s) => s.clone(),
            SavedFreezes::Unknown(_) => BTreeSet::new(),
        },
        unknown: match model.freeze.saved() {
            SavedFreezes::Unknown(why) => Some(why.clone()),
            SavedFreezes::Known(_) => None,
        },
        saving: model.freeze.saving(),
    }
}

/// Starts a new generation: cancel, reset, ask for the list and nothing else.
fn refresh(model: &mut Model) -> Command<Effect, Event> {
    let mut commands = model.cancel_all();
    commands.extend(access::refresh(model));
    model.generation = Generation(model.generation.0 + 1);
    model.inventory = Inventory::Pending;
    // The rows go: a row from the last generation would show a status nobody is checking.
    // The selection is kept by name and found again when the new list arrives.
    model.rows.clear();
    model.deployed.clear();
    model.samples.clear();
    model.addresses.clear();
    model.fleet_errors.clear();
    model.deadline_passed = false;
    model.started.clear();
    model.timed_out = false;
    model.ci = CiSlot::Off;
    model.runners = Vec::new();
    model.alerts = None;
    let config = model.config.as_ref();
    model.prometheus = SourceStatus::at_refresh(config.is_some_and(|c| c.prometheus.is_some()));
    model.alertmanager = SourceStatus::at_refresh(config.is_some_and(|c| c.alertmanager.is_some()));

    let generation = model.generation;
    let id = model.issue(Pending::Inventory);
    let flake = model
        .config
        .as_ref()
        .map(|c| c.flake.clone())
        .unwrap_or_default();
    commands.push(
        Command::request_from_shell(InventoryRequest {
            id,
            generation,
            flake,
        })
        .then_send(move |answer| Event::InventoryAnswered {
            generation,
            id,
            answer,
        }),
    );
    // Beside the list, not after it: the badge reads `HEAD` and asks the forge, which no row
    // depends on and which depends on no row.
    commands.extend(ask_forge_head(model));
    // Likewise the runners: one request per forge entry, beside the list and beside each other.
    commands.extend(ask_runners(model));
    commands.push(render());
    Command::all(commands)
}

fn inventory_answered(model: &mut Model, answer: InventoryAnswer) -> Command<Effect, Event> {
    let mut machines = match answer {
        Ok(machines) => machines,
        Err(reason) => {
            model.inventory = Inventory::Failed;
            model
                .fleet_errors
                .push(FleetError::new(FleetErrorKind::InventoryFailed, &reason));
            model.sources_not_asked();
            return render();
        }
    };
    model.inventory = Inventory::Loaded;
    // `parse_inventory` already sorts and cannot repeat a name, but the row order and
    // uniqueness are this crate's invariants, so they are not left to the adapter.
    machines.sort_by(|a, b| a.name.cmp(&b.name));
    machines.dedup_by(|a, b| a.name == b.name);

    let config = model.config.clone().unwrap_or_default();
    model.rows = machines
        .into_iter()
        .map(|machine| {
            let target = resolve_target(
                &machine,
                config
                    .target_overrides
                    .get(&machine.name)
                    .map(String::as_str),
            );
            Row {
                machine,
                target,
                probe: None,
                eval: None,
                cache: NarCache::NotApplicable,
                diff: DiffSlot::Idle,
                behind: None,
                files: None,
                deployed_paths: None,
            }
        })
        .collect();
    listing::settle(model);

    let mut commands = ask_probes(model);
    commands.extend(ask_evaluation(model, &config.flake));
    commands.extend(ask_prometheus(model, &config));
    commands.extend(ask_alerts(model, &config));
    commands.extend(ask_addresses(model));
    commands.push(render());
    Command::all(commands)
}

/// One probe per machine whose target parsed. A refused target is never probed: the domain
/// shows it unreachable with the reason.
fn ask_probes(model: &mut Model) -> Vec<Command<Effect, Event>> {
    let generation = model.generation;
    let probes: Vec<_> = model
        .rows
        .iter()
        .filter_map(|row| {
            let resolved = row.target.as_ref().ok()?;
            Some((
                row.machine.name.clone(),
                row.machine.class,
                resolved.target.clone(),
            ))
        })
        .collect();
    // Collected first: issuing an id borrows the model mutably.
    let mut commands = Vec::with_capacity(probes.len());
    for (machine, class, target) in probes {
        let id = model.issue(Pending::Probe(machine.clone()));
        commands.push(
            Command::request_from_shell(ProbeRequest {
                id,
                generation,
                machine,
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
    commands
}

/// One evaluation of every machine, refused targets included: evaluating needs no ssh.
fn ask_evaluation(model: &mut Model, flake: &str) -> Option<Command<Effect, Event>> {
    if model.rows.is_empty() {
        return None;
    }
    let generation = model.generation;
    let machines = model
        .rows
        .iter()
        .map(|r| EvalMachine {
            name: r.machine.name.clone(),
            class: r.machine.class,
        })
        .collect();
    let id = model.issue(Pending::Eval);
    Some(
        Command::stream_from_shell(EvalRequest {
            id,
            generation,
            flake: flake.to_owned(),
            machines,
        })
        .then_send(move |answer| Event::EvalAnswered {
            generation,
            id,
            answer,
        }),
    )
}

/// The fleet-wide Prometheus query, when Prometheus is configured.
fn ask_prometheus(model: &mut Model, config: &Config) -> Option<Command<Effect, Event>> {
    let prom = config.prometheus.as_ref()?;
    if model.rows.is_empty() {
        model.prometheus.not_asked();
        return None;
    }
    let generation = model.generation;
    let instances: BTreeSet<String> = model
        .rows
        .iter()
        .map(|r| prom.instance_for(&r.machine.name).to_owned())
        .collect();
    let id = model.issue(Pending::Prometheus);
    Some(
        Command::request_from_shell(PrometheusRequest {
            id,
            generation,
            instances: instances.into_iter().collect(),
        })
        .then_send(move |answer| Event::PrometheusAnswered {
            generation,
            id,
            answer,
        }),
    )
}

/// Every alert firing now, when Alertmanager is configured.
fn ask_alerts(model: &mut Model, config: &Config) -> Option<Command<Effect, Event>> {
    config.alertmanager.as_ref()?;
    if model.rows.is_empty() {
        model.alertmanager.not_asked();
        return None;
    }
    let generation = model.generation;
    let id = model.issue(Pending::Alerts);
    Some(
        Command::request_from_shell(AlertsRequest { id, generation }).then_send(move |answer| {
            Event::AlertsAnswered {
                generation,
                id,
                answer,
            }
        }),
    )
}

fn alerts_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: AlertsAnswer,
) -> Command<Effect, Event> {
    if model
        .accept(generation, id, |p| *p == Pending::Alerts)
        .is_none()
    {
        return Command::done();
    }
    let Some(am) = model.config.as_ref().and_then(|c| c.alertmanager.as_ref()) else {
        return Command::done();
    };
    match answer {
        Ok(fired) => {
            let labels = model
                .rows
                .iter()
                .map(|r| {
                    let name = r.machine.name.clone();
                    let label = am.instance_for(&name);
                    (name, label)
                })
                .collect();
            model.alerts = Some(assign(&fired, &labels));
            model.alertmanager = SourceStatus::Available;
        }
        Err(reason) => model.alertmanager = SourceStatus::Unavailable { reason },
    }
    render()
}

/// Asks for `HEAD` of the fleet checkout, when `[forge]` is configured.
fn ask_forge_head(model: &mut Model) -> Option<Command<Effect, Event>> {
    let config = model.config.as_ref()?;
    let forge = config.forge.as_ref()?;
    let (flake, want_origin) = (config.flake.clone(), forge.repo.is_none());
    let generation = model.generation;
    let id = model.issue(Pending::ForgeHead);
    model.ci = CiSlot::Checking { commit: None };
    Some(
        Command::request_from_shell(ForgeHeadRequest {
            id,
            generation,
            flake,
            want_origin,
        })
        .then_send(move |answer| Event::ForgeHeadAnswered {
            generation,
            id,
            answer,
        }),
    )
}

/// `HEAD` is read: the domain decides whether the forge is asked and about which repository, or
/// that the badge is already known (`not_pushed`, or `unknown` with the way to fix it).
fn forge_head_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: ForgeHeadAnswer,
) -> Command<Effect, Event> {
    if model
        .accept(generation, id, |p| *p == Pending::ForgeHead)
        .is_none()
    {
        return Command::done();
    }
    let Some(forge) = model.config.as_ref().and_then(|c| c.forge.clone()) else {
        return Command::done();
    };
    let head = match answer {
        Ok(head) => head,
        Err(why) => {
            model.ci = CiSlot::Done(FleetCi::unknown(None, &why));
            return render();
        }
    };
    match plan(&head, &forge.host, forge.repo.as_deref()) {
        Plan::Settled(ci) => {
            model.ci = CiSlot::Done(ci);
            render()
        }
        Plan::Ask { commit, repo } => {
            let id = model.issue(Pending::ForgeStatus(commit.clone()));
            model.ci = CiSlot::Checking {
                commit: Some(commit.clone()),
            };
            Command::all([
                Command::request_from_shell(ForgeStatusRequest {
                    id,
                    generation,
                    repo,
                    commit,
                })
                .then_send(move |answer| Event::ForgeStatusAnswered {
                    generation,
                    id,
                    answer,
                }),
                render(),
            ])
        }
    }
}

fn forge_status_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: ForgeStatusAnswer,
) -> Command<Effect, Event> {
    match model.accept(generation, id, |p| matches!(p, Pending::ForgeStatus(_))) {
        Some(Pending::ForgeStatus(commit)) => {
            model.ci = CiSlot::Done(FleetCi::from_answer(&commit, answer));
            render()
        }
        _ => Command::done(),
    }
}

fn prometheus_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: PrometheusAnswer,
) -> Command<Effect, Event> {
    if model
        .accept(generation, id, |p| *p == Pending::Prometheus)
        .is_none()
    {
        return Command::done();
    }
    match answer {
        Ok(samples) => {
            model.samples = samples;
            model.prometheus = SourceStatus::Available;
        }
        Err(reason) => model.prometheus = SourceStatus::Unavailable { reason },
    }
    render()
}

/// Records IP-literal targets' addresses, and asks to resolve the hostname ones.
fn ask_addresses(model: &mut Model) -> Option<Command<Effect, Event>> {
    let mut hostnames = BTreeMap::new();
    for row in &model.rows {
        let Ok(resolved) = &row.target else {
            continue;
        };
        match resolved.target.ip() {
            Some(ip) => {
                model.addresses.insert(row.machine.name.clone(), vec![ip]);
            }
            None => {
                hostnames.insert(row.machine.name.clone(), resolved.target.host().to_owned());
            }
        }
    }
    if hostnames.is_empty() {
        return None;
    }
    let generation = model.generation;
    let id = model.issue(Pending::Resolve(hostnames.keys().cloned().collect()));
    Some(
        Command::request_from_shell(ResolveRequest {
            id,
            generation,
            hosts: hostnames,
        })
        .then_send(move |addresses| Event::AddressesResolved {
            generation,
            id,
            addresses,
        }),
    )
}

fn probe_answered(model: &mut Model, name: &str, outcome: ProbeOutcome) -> Command<Effect, Event> {
    if let Some(row) = model.row_mut(name) {
        row.probe = Some(outcome);
    }
    let gone = Command::all(rollback::probed(model, name));
    Command::all([
        gone,
        history::probed(model, name),
        ask_cache(model, name),
        ask_behind(model, name),
        render(),
    ])
}

/// How far behind `HEAD` what `name` says it runs is, asked as its probe lands.
///
/// A machine that was not observed, or has no system installed, has no answer at all. One with
/// no revision, or with text that is not a commit id, is answered here and nothing is asked.
fn ask_behind(model: &mut Model, name: &str) -> Command<Effect, Event> {
    let Some(row) = model.row_mut(name) else {
        return Command::done();
    };
    let Some(ProbeOutcome::Observed(observed)) = &row.probe else {
        return Command::done();
    };
    if observed.current_system.is_none() {
        return Command::done();
    }
    let commit = observed
        .configuration_revision
        .as_deref()
        .map_or(Err(BehindUnknown::NoRevision), |text| {
            DeployedCommit::parse(text).ok_or(BehindUnknown::NotACommit)
        });
    let commit = match commit {
        Ok(commit) => commit,
        Err(why) => {
            row.behind = Some(Err(why));
            return Command::done();
        }
    };
    row.behind = Some(Err(BehindUnknown::Checking));
    let flake = model
        .config
        .as_ref()
        .map(|c| c.flake.clone())
        .unwrap_or_default();
    let generation = model.generation;
    let id = model.issue(Pending::Behind(name.to_owned()));
    Command::request_from_shell(BehindRequest {
        id,
        generation,
        machine: name.to_owned(),
        flake,
        commit,
    })
    .then_send(move |answer| Event::BehindAnswered {
        generation,
        id,
        answer,
    })
}

fn behind_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: BehindAnswer,
) -> Command<Effect, Event> {
    match model.accept(generation, id, |p| matches!(p, Pending::Behind(_))) {
        Some(Pending::Behind(name)) => {
            if let Some(row) = model.row_mut(&name) {
                row.behind = Some(answer);
            }
            render()
        }
        _ => Command::done(),
    }
}

fn eval_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: EvalAnswer,
) -> Command<Effect, Event> {
    // A stream: per-machine items leave the request outstanding, `Finished` ends it. The
    // fleet-wide stream answers for every machine; the one asked for after an update only for
    // its own, and its `Finished` marks no other row.
    let scope: Option<String> = match model.outstanding.get(&id) {
        Some(Pending::Eval) if generation == model.generation => None,
        Some(Pending::EvalOne(name)) if generation == model.generation => Some(name.clone()),
        _ => return Command::done(),
    };
    match answer {
        EvalAnswer::Machine { machine, outcome } => {
            if scope.as_ref().is_some_and(|s| *s != machine) {
                return Command::done(); // not the machine this stream was asked about
            }
            let Some(row) = model.row_mut(&machine) else {
                return Command::done(); // not a machine we asked about
            };
            if row.eval.is_some() {
                return Command::done(); // the first result for a machine stands
            }
            row.eval = Some(outcome);
            Command::all([ask_cache(model, &machine), render()])
        }
        EvalAnswer::Finished { error } => {
            model.outstanding.remove(&id);
            let reason = error.clone().unwrap_or_else(|| EVAL_MISSING.to_owned());
            for row in model
                .rows
                .iter_mut()
                .filter(|r| r.eval.is_none() && scope.as_ref().is_none_or(|s| *s == r.machine.name))
            {
                row.eval = Some(eval_error(&row.machine.name, &reason));
            }
            if let Some(reason) = error.filter(|_| scope.is_none()) {
                model
                    .fleet_errors
                    .push(FleetError::new(FleetErrorKind::EvaluationFailed, &reason));
            }
            render()
        }
    }
}

/// The cache question, when it applies to `name` now: a cache is configured, the toplevel
/// evaluated, and the machine runs something else.
///
/// Called when the probe or the evaluation lands. Each is accepted at most once per
/// generation (the probe's id leaves the outstanding table; the first eval result stands),
/// so exactly one of those calls sees both, and the question is asked at most once without a
/// flag to say so.
fn ask_cache(model: &mut Model, name: &str) -> Command<Effect, Event> {
    let binary_cache = model.config.as_ref().is_some_and(|c| c.binary_cache);
    let Some(row) = model.rows.iter_mut().find(|r| r.machine.name == name) else {
        return Command::done();
    };
    let (Some(EvalOutcome::Success(eval)), Some(ProbeOutcome::Observed(observed))) =
        (&row.eval, &row.probe)
    else {
        return Command::done();
    };
    let pending = observed
        .current_system
        .as_ref()
        .is_some_and(|current| *current != eval.out_path);
    if !binary_cache || !pending {
        return Command::done();
    }
    let store_path = eval.out_path.clone();
    // Outstanding until it answers: the domain keeps the row unsettled meanwhile.
    row.cache = NarCache::Pending;
    let generation = model.generation;
    let id = model.issue(Pending::Cache(name.to_owned()));
    Command::request_from_shell(CacheRequest {
        id,
        generation,
        machine: name.to_owned(),
        store_path,
    })
    .then_send(move |cache| Event::CacheAnswered {
        generation,
        id,
        cache,
    })
}

/// The package preview's two queries, when the cache has just said the pending toplevel is
/// there: what the machine runs, and what the update would run, both at once.
///
/// Called when the cache answer lands. Only a machine with an update pending was ever asked
/// the cache question, so `Cached` implies one; the probe supplies the target and the
/// evaluation the toplevel. Any other answer asks nothing: the preview is then `not_cached`
/// (see [`Model::package_diff`]), with no ssh and no network.
fn ask_closures(model: &mut Model, name: &str) -> Command<Effect, Event> {
    let Some(diff) = model.config.as_ref().and_then(|c| c.diff) else {
        return Command::done();
    };
    let generation = model.generation;
    let Some(row) = model.row_mut(name) else {
        return Command::done();
    };
    if row.cache != NarCache::Cached || !matches!(row.diff, DiffSlot::Idle) {
        return Command::done();
    }
    let (Ok(resolved), Some(EvalOutcome::Success(eval))) = (&row.target, &row.eval) else {
        return Command::done();
    };
    let target = resolved.target.clone();
    let store_path = eval.out_path.clone();
    row.diff = DiffSlot::Collecting {
        deployed: None,
        pending: None,
    };
    let timeout_seconds = diff.timeout_seconds;
    let deployed_id = model.issue(Pending::Deployed(name.to_owned()));
    let pending_id = model.issue(Pending::Update(name.to_owned()));
    Command::all([
        Command::request_from_shell(DeployedClosureRequest {
            id: deployed_id,
            generation,
            machine: name.to_owned(),
            target,
            timeout_seconds,
        })
        .then_send(move |answer| Event::DeployedClosureAnswered {
            generation,
            id: deployed_id,
            answer,
        }),
        Command::request_from_shell(PendingClosureRequest {
            id: pending_id,
            generation,
            machine: name.to_owned(),
            store_path,
            timeout_seconds,
        })
        .then_send(move |answer| Event::PendingClosureAnswered {
            generation,
            id: pending_id,
            answer,
        }),
    ])
}

/// A closure query's answer, if it is the one the core is waiting for (the right kind, the
/// current generation, not cancelled).
fn closure_event(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    side: Side,
    answer: ClosureAnswer,
) -> Command<Effect, Event> {
    let asked = |p: &Pending| {
        matches!(
            (side, p),
            (Side::Deployed, Pending::Deployed(_)) | (Side::Pending, Pending::Update(_))
        )
    };
    match model.accept(generation, id, asked) {
        Some(Pending::Deployed(name) | Pending::Update(name)) => {
            closure_answered(model, &name, side, answer)
        }
        _ => Command::done(),
    }
}

/// One side of a machine's preview has answered. The first failure ends the preview as
/// `failed` and cancels the other side (nobody is waiting for it any more); when both
/// sides are in, the domain compares them.
///
/// Nothing here touches the machine's status, badges or `timed_out`: a preview that could not
/// be had is information about the preview.
fn closure_answered(
    model: &mut Model,
    name: &str,
    side: Side,
    answer: ClosureAnswer,
) -> Command<Effect, Event> {
    let Some(row) = model.row_mut(name) else {
        return Command::done();
    };
    let DiffSlot::Collecting { deployed, pending } = &mut row.diff else {
        return Command::done();
    };
    let paths = match answer {
        Ok(paths) => paths,
        Err(reason) => {
            row.diff = DiffSlot::Done(PackageDiff::failed(&reason));
            // The other side's request, if it is still out: its answer would be dropped
            // anyway, but its ssh or nix process should not run on.
            let name = name.to_owned();
            let mut commands = model.cancel_where(|p| match p {
                Pending::Deployed(n) | Pending::Update(n) => *n == name,
                _ => false,
            });
            commands.push(render());
            return Command::all(commands);
        }
    };
    // The machine's own closure, for the disk check: only if it is the closure of the system
    // the probe saw (a machine that changed system in between is not the one that was asked).
    let own =
        (side == Side::Deployed).then(|| paths.paths.iter().cloned().collect::<BTreeSet<_>>());
    match side {
        Side::Deployed => *deployed = Some(paths),
        Side::Pending => *pending = Some(paths),
    }
    if let (Some(deployed), Some(pending)) = (deployed.as_ref(), pending.as_ref()) {
        let diff = compare(deployed, pending);
        let diff = verified(
            row.probe.as_ref(),
            row.eval.as_ref(),
            diff,
            deployed,
            pending,
        );
        row.diff = DiffSlot::Done(diff);
    }
    if let Some(own) = own {
        let consistent = matches!(
            &row.probe,
            Some(ProbeOutcome::Observed(o)) if o.current_system.as_ref().is_some_and(|c| own.contains(c))
        );
        row.deployed_paths = consistent.then_some(own);
    }
    render()
}

/// Why a closure's system is not the one the scan saw.
pub const SYSTEM_CHANGED: &str = "the machine changed system while it was being queried";
/// The pending side's equivalent: the cache's closure is not the evaluated toplevel's.
pub const PENDING_SYSTEM_MISMATCH: &str =
    "the pending closure is not the system the evaluation produced";

/// A computed preview is only a preview of *this* update if its two closures are the ones the
/// scan saw: the deployed closure must contain the probe's `current_system` and the pending
/// one the evaluation's out path.
///
/// Membership, not uniqueness of "the" system toplevel: a host closure routinely holds other
/// toplevels (a declarative container, a microvm, a specialisation), which the domain calls
/// ambiguous and leaves out of `deployed`/`pending`. Each closure is the closure *of* the
/// queried path, so it contains that path; a deploy or switch between the probe and the query
/// (seconds apart, an operator deploying with auspex open) breaks that, and would otherwise
/// show the diff of a different system, such as "packages unchanged" on a pending row. A
/// mismatch makes the preview `failed`. On success `deployed` and `pending` record the
/// toplevels that were checked.
fn verified(
    probe: Option<&ProbeOutcome>,
    eval: Option<&EvalOutcome>,
    mut diff: PackageDiff,
    deployed: &ClosurePaths,
    pending: &ClosurePaths,
) -> PackageDiff {
    if diff.state != DiffState::Computed {
        return diff;
    }
    let probed = match probe {
        Some(ProbeOutcome::Observed(o)) => o.current_system.as_ref(),
        _ => None,
    };
    let evaluated = match eval {
        Some(EvalOutcome::Success(s)) => Some(&s.out_path),
        _ => None,
    };
    let holds = |closure: &ClosurePaths, system: Option<&StorePath>| {
        system.is_some_and(|s| closure.paths.contains(s))
    };
    if !holds(deployed, probed) {
        return PackageDiff::failed(SYSTEM_CHANGED);
    }
    if !holds(pending, evaluated) {
        return PackageDiff::failed(PENDING_SYSTEM_MISMATCH);
    }
    diff.deployed = probed.map(ToString::to_string);
    diff.pending = evaluated.map(ToString::to_string);
    diff
}

/// The domain's comparison of two closures, with the lines the adapters dropped added to its
/// own count of paths it could not read.
fn compare(deployed: &ClosurePaths, pending: &ClosurePaths) -> PackageDiff {
    fn strings(closure: &ClosurePaths) -> Vec<&str> {
        closure.paths.iter().map(StorePath::as_str).collect()
    }
    match diff_closures(&strings(deployed), Some(&strings(pending))) {
        Ok(Some(mut diff)) => {
            diff.invalid.deployed += deployed.dropped;
            diff.invalid.pending += pending.dropped;
            diff
        }
        // Not reachable: the pending side is always given. Said rather than unwrapped.
        Ok(None) => PackageDiff::failed("the pending closure was not compared"),
        Err(e) => PackageDiff::failed(&format!("the closures are too large to compare: {e}")),
    }
}

fn eval_error(machine: &str, reason: &str) -> EvalOutcome {
    EvalOutcome::Error(EvalFailure {
        attr: machine.to_owned(),
        attr_path: Vec::new(),
        error_tail: vec![reason.to_owned()],
    })
}

/// A preview query holds a slot ([`Event::PreviewStarted`]); a stale or cancelled one is ignored.
fn preview_started(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
) -> Command<Effect, Event> {
    if generation == model.generation && model.outstanding.contains_key(&id) {
        model.started.insert(id);
    }
    Command::done()
}

/// The previews' backstop deadline ([`Event::PreviewDeadlinePassed`]): whatever previews are
/// still out are cancelled and failed. Nothing else changes: the scan's own deadline is
/// [`deadline`]'s, and a preview never touches `timed_out`.
fn preview_deadline(model: &mut Model, generation: Generation) -> Command<Effect, Event> {
    if generation != model.generation || model.inventory == Inventory::NotStarted {
        return Command::done();
    }
    // Before the cancels forget the requests: which machines never got a slot at all.
    let ran: BTreeSet<String> = model
        .outstanding
        .iter()
        .filter(|(id, _)| model.started.contains(id))
        .filter_map(|(_, p)| match p {
            Pending::Deployed(name) | Pending::Update(name) => Some(name.clone()),
            _ => None,
        })
        .collect();
    let mut commands = model.cancel_where(Pending::is_closure);
    for row in &mut model.rows {
        if matches!(row.diff, DiffSlot::Collecting { .. }) {
            let reason = if ran.contains(&row.machine.name) {
                PREVIEW_TIMED_OUT
            } else {
                PREVIEW_NO_SLOT
            };
            row.diff = DiffSlot::Done(PackageDiff::failed(reason));
        }
    }
    commands.push(render());
    Command::all(commands)
}

/// The global deadline: cancel everything outstanding, and mark what each request was
/// waiting for as timed out, so that nothing is left spinning.
fn deadline(model: &mut Model, generation: Generation) -> Command<Effect, Event> {
    if generation != model.generation
        || model.inventory == Inventory::NotStarted
        || model.deadline_passed
    {
        return Command::done();
    }
    model.deadline_passed = true;
    // Everything but the package previews: they have `timeouts.diff` of their own, and a
    // slow preview must not turn a finished scan into a timed-out one.
    let outstanding: BTreeMap<RequestId, Pending> = model
        .outstanding
        .iter()
        .filter(|(_, p)| !p.outlives_deadline())
        .map(|(id, p)| (*id, p.clone()))
        .collect();
    let mut commands = model.cancel_where(|p| !p.outlives_deadline());
    // A count of commits behind is information beside the scan: one still out is unknown for
    // its machine, and does not make the refresh a timed-out one.
    model.timed_out = outstanding
        .values()
        .any(|p| !matches!(p, Pending::Behind(_)));
    for pending in outstanding.into_values() {
        match pending {
            Pending::Inventory => {
                model.inventory = Inventory::Failed;
                model.fleet_errors.push(FleetError::new(
                    FleetErrorKind::InventoryTimedOut,
                    INVENTORY_TIMED_OUT,
                ));
                model.sources_not_asked();
            }
            Pending::Prometheus => {
                model.prometheus = SourceStatus::Unavailable {
                    reason: PROMETHEUS_TIMED_OUT.to_owned(),
                };
            }
            Pending::Alerts => {
                model.alertmanager = SourceStatus::Unavailable {
                    reason: ALERTMANAGER_TIMED_OUT.to_owned(),
                };
            }
            // Not heard from in time: the badge says so, with the commit when `HEAD` was read.
            Pending::Runners(i) => {
                let why = RUNNERS_TIMED_OUT.to_owned();
                if let Some(slot) = model.runners.get_mut(i) {
                    *slot = Some(ForgeAnswer {
                        runners: Err(why.clone()),
                        queued: Err(why),
                    });
                }
            }
            Pending::ForgeHead => {
                model.ci = CiSlot::Done(FleetCi::unknown(None, CI_TIMED_OUT));
            }
            Pending::ForgeStatus(commit) => {
                model.ci = CiSlot::Done(FleetCi::unknown(Some(&commit), CI_TIMED_OUT));
            }
            // A lookup that did not answer in time failed, as far as the badge goes.
            Pending::Cache(name) => {
                if let Some(row) = model.row_mut(&name) {
                    row.cache = NarCache::Failed;
                }
            }
            Pending::Behind(name) => {
                if let Some(row) = model.row_mut(&name) {
                    row.behind = Some(Err(BehindUnknown::Git(BEHIND_TIMED_OUT.to_owned())));
                }
            }
            // An unresolved hostname simply cannot collide. Rows are marked below, whatever
            // was outstanding: after a quit nothing is, and the rows still spin.
            //
            // The previews' queries are not here: filtered out above, they keep their own
            // deadline.
            // ... but not for the update's checks: "the lookup never answered" is not "this name
            // does not resolve", so it is remembered.
            Pending::Resolve(_) => model.resolution_timed_out = Some(model.generation),
            Pending::Probe(_)
            | Pending::Eval
            | Pending::EvalOne(_)
            | Pending::Deployed(_)
            | Pending::Update(_)
            | Pending::Files(_) => {}
        }
    }
    for row in &mut model.rows {
        if row.probe.is_none() && row.target.is_ok() {
            model.timed_out = true;
            row.probe = Some(ProbeOutcome::Unreachable {
                reason: PROBE_TIMED_OUT.to_owned(),
            });
        }
        if row.eval.is_none() {
            model.timed_out = true;
            row.eval = Some(eval_error(&row.machine.name, EVAL_TIMED_OUT));
        }
    }
    commands.push(render());
    Command::all(commands)
}

fn view_update(model: &mut Model, event: Event) {
    model.view.notice = None;
    // Moves and searches see only the machines that are shown, in the order they are listed.
    let names = listing::shown_names(model);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let v = &mut model.view;
    let rows = |n: usize| isize::try_from(n).unwrap_or(isize::MAX);
    match event {
        Event::MoveDown(n) => v.move_by(&names, rows(n)),
        Event::MoveUp(n) => v.move_by(&names, -rows(n)),
        Event::MoveTop => v.top(&names),
        Event::MoveBottom => v.bottom(&names),
        Event::HalfPageDown(page) => v.move_by(&names, rows((page / 2).max(1))),
        Event::HalfPageUp(page) => v.move_by(&names, -rows((page / 2).max(1))),
        Event::Filter(words) => listing::set_filter(model, &words),
        Event::Group(words) => listing::set_group(model, words),
        Event::Select(name) => {
            if names.contains(&name.as_str()) {
                v.selected = Some(name);
            }
        }
        Event::Search(query) => v.search(&names, query),
        Event::SearchNext => v.next_match(&names),
        Event::SearchPrevious => v.previous_match(&names),
        Event::ToggleHelp => v.help_open = !v.help_open,
        Event::CloseHelp => v.help_open = false,
        // Handled in `update`; listed so a new event is a compile error here, not a no-op.
        Event::Start(_)
        | Event::Refresh
        | Event::DeadlinePassed { .. }
        | Event::PreviewDeadlinePassed { .. }
        | Event::PreviewStarted { .. }
        | Event::InventoryAnswered { .. }
        | Event::ProbeAnswered { .. }
        | Event::EvalAnswered { .. }
        | Event::PrometheusAnswered { .. }
        | Event::AlertsAnswered { .. }
        | Event::ForgeHeadAnswered { .. }
        | Event::ForgeStatusAnswered { .. }
        | Event::BehindAnswered { .. }
        | Event::FilesAnswered { .. }
        | Event::FilesDeadlinePassed { .. }
        | Event::RunnersAnswered { .. }
        | Event::CacheAnswered { .. }
        | Event::DeployedClosureAnswered { .. }
        | Event::PendingClosureAnswered { .. }
        | Event::JournalAnswered { .. }
        | Event::Journal
        | Event::JournalClose
        | Event::Inputs
        | Event::InputsClose
        | Event::InputsAnswered { .. }
        | Event::UnitJournal { .. }
        | Event::UnitJournalAgain
        | Event::UnitJournalStop
        | Event::UnitJournalClose
        | Event::UnitJournalAnswered { .. }
        | Event::History
        | Event::HistoryClose
        | Event::TimelineAnswered { .. }
        | Event::GenerationsAnswered { .. }
        | Event::VarsAnswered { .. }
        | Event::Vars
        | Event::VarsClose
        | Event::Inspect(_)
        | Event::AccessAnswered { .. }
        | Event::AccessViewOpened
        | Event::AccessViewClosed
        | Event::PreviewAsked
        | Event::PreviewClosed
        | Event::UpdatePreviewed { .. }
        | Event::SwitchLockFree { .. }
        | Event::AddressesResolved { .. }
        | Event::ToggleAct
        | Event::UpdateAll
        | Event::UpdateCommand(_)
        | Event::KubeAnswered { .. }
        | Event::AwaitAnswered { .. }
        | Event::TreeChecked { .. }
        | Event::FleetLockAnswered { .. }
        | Event::UpdateSelected
        | Event::RebootSelected
        | Event::Rollback
        | Event::HistoryCursor(_)
        | Event::OfferDismiss
        | Event::BaselineAnswered { .. }
        | Event::Watched { .. }
        | Event::OfferGenerations { .. }
        | Event::BuildSelected
        | Event::ShellSelected
        | Event::ConfirmAnswer(_)
        | Event::ConfirmChar(_)
        | Event::ConfirmBackspace
        | Event::ConfirmSubmit
        | Event::PreflightAnswered { .. }
        | Event::ShellEnded { .. }
        | Event::ToggleFreeze
        | Event::FreezeSaved { .. }
        | Event::FreezesLoaded { .. }
        | Event::ActionEnded { .. }
        | Event::Terminate
        | Event::Quit => {}
    }
}

/// One request per `[[runners.forge]]` entry, when `[runners]` is configured.
fn ask_runners(model: &mut Model) -> Vec<Command<Effect, Event>> {
    let Some(setup) = model.config.as_ref().and_then(|c| c.runners.clone()) else {
        return Vec::new();
    };
    let generation = model.generation;
    model.runners = vec![None; setup.forges.len()];
    (0..setup.forges.len())
        .map(|forge| {
            let id = model.issue(Pending::Runners(forge));
            Command::request_from_shell(RunnersRequest {
                id,
                generation,
                forge,
            })
            .then_send(move |answer| Event::RunnersAnswered {
                generation,
                id,
                answer,
            })
        })
        .collect()
}

fn runners_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: ForgeAnswer,
) -> Command<Effect, Event> {
    match model.accept(generation, id, |p| matches!(p, Pending::Runners(_))) {
        Some(Pending::Runners(forge)) => {
            if let Some(slot) = model.runners.get_mut(forge) {
                *slot = Some(answer);
            }
            render()
        }
        _ => Command::done(),
    }
}

/// The runners view as it stands: every forge's answer joined with what each machine's probe and
/// Prometheus said. Empty without `[runners]`.
fn runners_report(model: &Model) -> auspex_domain::runners::RunnersReport {
    let Some(setup) = model.config.as_ref().and_then(|c| c.runners.as_ref()) else {
        return auspex_domain::runners::RunnersReport::default();
    };
    let slots: Vec<ForgeSlot> = setup
        .forges
        .iter()
        .enumerate()
        .map(|(i, f)| ForgeSlot {
            forge: f.forge.clone(),
            scope: f.scope.clone(),
            site: f.site.clone(),
            // Before the refresh has asked, nothing has answered.
            answer: model.runners.get(i).cloned().flatten(),
        })
        .collect();
    let machines: Vec<RunnerMachine<'_>> = model
        .rows
        .iter()
        .map(|r| {
            let health = model.health(r);
            RunnerMachine {
                name: &r.machine.name,
                units: match &r.probe {
                    Some(ProbeOutcome::Observed(o)) => o.runner_units.as_deref(),
                    _ => None,
                },
                memory: health.memory.map(|m| m.value),
                load: health.load.map(|l| l.value),
            }
        })
        .collect();
    auspex_domain::runners::report(&slots, &machines, &setup.join)
}
