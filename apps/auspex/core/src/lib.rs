//! auspex's Crux core: what to ask the fleet, in what order, and what the answers mean.
//!
//! Orchestration only. The rules live in `auspex-domain`, which this crate calls; the I/O
//! lives in `auspex-effects`, which this crate never sees. The [`Effect`] enum is the set of
//! ports, and the shell's handlers are the adapters:
//!
//! ```text
//! shells/tui ──► core (this) ──► auspex-domain
//!     └────────► auspex-effects ──┘
//! ```
//!
//! - [`effects`]: the ports, one operation per request, with what each answers.
//! - [`Event`]: what the shell tells the core, including the answers the core builds itself.
//! - [`ViewModel`]: what a shell draws; [`Model::fleet_settled`] is when headless mode prints.
//! - Acting: [`Event::ToggleAct`], [`Event::UpdateSelected`] and [`Event::BuildSelected`] (with the
//!   question each asks, and [`Event::ConfirmAnswer`]) end in one [`effects::ActionRequest`]; see
//!   `app/act.rs` for what the core guarantees before it asks the shell to run anything.
//! - The config inspector: [`Event::Inspect`], see `app/inspect.rs`.
//! - The journal of a failed unit: [`Event::Journal`], see `app/journal.rs`.
//! - One unit's journal across the fleet: [`Event::UnitJournal`], see `app/journals.rs`.
//! - A machine's timeline and generations: [`Event::History`], see `app/history.rs`.
//! - The flake's inputs: [`Event::Inputs`], see `app/inputs.rs`.
//! - The vars tab: [`Event::Vars`], see `app/vars.rs`.
//! - Rolling back ([`Event::Rollback`]) and the offer after an update: see `app/rollback.rs`.
//! - Freezing: [`Event::ToggleFreeze`] (`f`) keeps a machine out of every update; see
//!   `app/freeze.rs` for the two sources of a freeze and what "unknown" does.
//!
//! No I/O, no async runtime and no clock: a rule that needs "now" receives an age, and the
//! global deadline arrives as [`Event::DeadlinePassed`].

mod app;
pub mod config;
pub mod effects;
#[cfg(feature = "fault-injection")]
pub mod fault;
pub mod view;

pub use app::{
    ALERTMANAGER_TIMED_OUT, Auspex, BEHIND_TIMED_OUT, CACHE_LOOKUP_FAILED, CI_CHECKING,
    CI_TIMED_OUT, EVAL_MISSING, EVAL_TIMED_OUT, Event, GENERATIONS_TIMEOUT_SECONDS,
    INVENTORY_TIMED_OUT, InspectEvent, JOURNAL_TIMEOUT_SECONDS, Model, PENDING_SYSTEM_MISMATCH,
    PREVIEW_NO_SLOT, PREVIEW_TIMED_OUT, PROBE_TIMED_OUT, PROMETHEUS_TIMED_OUT, RUNNERS_TIMED_OUT,
    SYSTEM_CHANGED, TIMELINE_TIMEOUT_SECONDS,
};
pub use auspex_domain::report::{FleetError, FleetErrorKind};
pub use config::{
    AlertmanagerConfig, Config, DiffConfig, FilesConfig, ForgeConfig, FreezeConfig,
    PrometheusConfig, RollingConfig, RunnerForge, RunnersSetup, SavedFreezes,
};
pub use crux_core::Core;
pub use effects::{
    AccessRequest, ActionEnd, ActionKind, ActionRequest, ActionResult, AwaitAnswer, AwaitRequest,
    BaselineRequest, BehindAnswer, BehindRequest, Chosen, DeployedNote, Effect, FilesAnswer,
    FilesRequest, ForgeHeadAnswer, ForgeHeadRequest, ForgeStatusAnswer, ForgeStatusRequest,
    Generation, GenerationsAnswer, GenerationsRequest, InputsAnswer, InputsRead, InputsRequest,
    InspectAnswer, InspectOp, InspectRequest, JournalAnswer, JournalRequest, KubeAnswer, KubeOp,
    KubeReply, KubeRequest, LogOp, LogRequest, NotifyRequest, PreflightAnswer, PreflightRequest,
    RequestId, RunnersRequest, ShellEnd, ShellRequest, TimelineAnswer, TimelineRequest,
    UnitJournalAnswer, UnitJournalRequest, VarsAnswer, VarsRequest, WatchAnswer, WatchRequest,
};
pub use view::{
    AccessLine, AccessView, ActionStatus, ActionView, ConfirmKind, ConfirmView, FreezeView,
    GenerationsState, HistoryView, HostJournal, HostState, InputsState, InputsView, InspectorView,
    JournalState, JournalView, ListView, Mode, OfferTrouble, OfferView, OfferedGeneration, Phase,
    PreviewView, RefreshView, RollMachineView, RollState, RollStatus, RollView, SearchView,
    SourceStatus, TimelineState, TypedView, UnitJournalView, VarsState, VarsView, ViewModel,
};
