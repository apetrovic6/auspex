//! The option diff (AUS-22): when it is asked for, what is kept of it, and what it says.
//!
//! It is asked only for the update dialog and the diff view, never by a scan, so it is not in
//! `outstanding` and holds no fleet unsettled. An answer is kept by (machine, deployed commit,
//! pending toplevel), the three things it depends on. A request nobody is looking at any more
//! is cancelled ([`reap`]).

use std::collections::BTreeMap;
use std::sync::Arc;

use auspex_domain::access::{
    AccessConfig, AccessDiff, Login, Notice, State, compare, dialog_lines, is_lockout, view_lines,
};
use auspex_domain::behind::DeployedCommit;
use auspex_domain::eval::EvalOutcome;
use auspex_domain::fleet::MachineClass;
use auspex_domain::observe::ProbeOutcome;
use crux_core::Command;
use crux_core::render::render;

use super::Model;
use super::act::Confirm;
use crate::effects::{AccessRequest, CancelRequest, RequestId};
use crate::view::{AccessLine, AccessView};
use crate::{Effect, Event};

/// The most comparisons kept.
const CACHE_CAP: usize = 32;

type Sides = Arc<(AccessConfig, AccessConfig)>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    machine: String,
    commit: String,
    pending: String,
}

#[derive(Debug, Default)]
pub(super) struct Store {
    /// Oldest first.
    cache: Vec<(Key, Sides)>,
    pending: BTreeMap<RequestId, Key>,
    /// Why the last ask failed, until the next ask or refresh. Not kept: a failure may pass.
    failed: BTreeMap<Key, String>,
    /// The machine whose diff view is open.
    view: Option<String>,
}

impl Store {
    fn cached(&self, key: &Key) -> Option<&Sides> {
        self.cache.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

/// What the dialog and the view read.
pub(super) enum Status {
    Checking,
    Cannot(String),
    Compared(Box<AccessDiff>),
}

impl Status {
    fn state(&self) -> State<'_> {
        match self {
            Self::Checking => State::Checking,
            Self::Cannot(why) => State::Cannot(why),
            Self::Compared(diff) => State::Compared(diff),
        }
    }
}

fn enabled(model: &Model) -> bool {
    model.config.as_ref().is_some_and(|c| c.access_check)
}

/// What a comparison for `machine` would be about, or why there can be none.
fn key(model: &Model, machine: &str) -> Result<(Key, DeployedCommit), String> {
    let Some(row) = model.rows.iter().find(|r| r.machine.name == machine) else {
        return Err("the machine is not in the inventory".to_owned());
    };
    if row.machine.class == MachineClass::Darwin {
        return Err("nix-darwin machines are not supported".to_owned());
    }
    let Some(EvalOutcome::Success(eval)) = &row.eval else {
        return Err("the pending system is not evaluated".to_owned());
    };
    let Some(ProbeOutcome::Observed(observed)) = &row.probe else {
        return Err("the machine was not observed".to_owned());
    };
    let Some(revision) = observed.configuration_revision.as_deref() else {
        return Err("the machine records no configuration revision".to_owned());
    };
    let Some(commit) = DeployedCommit::parse(revision) else {
        return Err("the machine's configuration revision is not a commit".to_owned());
    };
    if commit.dirty() {
        return Err("it was deployed from a tree with uncommitted changes".to_owned());
    }
    let key = Key {
        machine: machine.to_owned(),
        commit: commit.id().to_owned(),
        pending: eval.out_path.as_str().to_owned(),
    };
    Ok((key, commit))
}

fn compared(model: &Model, machine: &str, sides: &Sides) -> AccessDiff {
    // The user and port auspex itself logs in with; ssh's defaults where the target names none
    // (clan's user is root).
    let target = model
        .rows
        .iter()
        .find(|r| r.machine.name == machine)
        .and_then(|r| r.target.as_ref().ok())
        .map(|t| &t.target);
    let login = Login {
        user: target.and_then(|t| t.user()).unwrap_or("root"),
        port: target
            .and_then(auspex_domain::fleet::Target::port)
            .unwrap_or(22),
    };
    compare(&sides.0, &sides.1, login)
}

pub(super) fn status(model: &Model, machine: &str) -> Status {
    let (key, _) = match key(model, machine) {
        Ok(key) => key,
        Err(why) => return Status::Cannot(why),
    };
    if let Some(sides) = model.access.cached(&key) {
        return Status::Compared(Box::new(compared(model, machine, sides)));
    }
    model
        .access
        .failed
        .get(&key)
        .map_or(Status::Checking, |why| Status::Cannot(why.clone()))
}

/// Whether the comparison says `machine`'s update is lockout-class. Only what is already
/// known: nothing is asked here.
pub(super) fn lockout(model: &Model, machine: &str) -> bool {
    enabled(model) && is_lockout(status(model, machine).state())
}

/// The lockouts of a comparison already made, for the plan of an update of all.
pub(super) fn cached_lockouts(model: &Model, machine: &str) -> Vec<String> {
    match status(model, machine) {
        Status::Compared(diff) if enabled(model) => diff.lockouts,
        _ => Vec::new(),
    }
}

/// Whether `machine` has a comparison to read, whatever it says.
pub(super) fn is_compared(model: &Model, machine: &str) -> bool {
    matches!(status(model, machine), Status::Compared(_))
}

/// The dialog's lines; none when the check is off.
pub(super) fn notice(model: &Model, machine: &str) -> Vec<Notice> {
    if !enabled(model) {
        return Vec::new();
    }
    dialog_lines(status(model, machine).state())
}

/// Whether the comparison for `machine` is still to come.
pub(super) fn unknown_yet(model: &Model, machine: &str) -> bool {
    enabled(model) && matches!(status(model, machine), Status::Checking)
}

/// Asks for `machine`'s comparison, unless it is known, out already, or cannot be made.
pub(super) fn request(model: &mut Model, machine: &str) -> Option<Command<Effect, Event>> {
    if !enabled(model) {
        return None;
    }
    let (key, commit) = key(model, machine).ok()?;
    if model.access.cached(&key).is_some() || model.access.pending.values().any(|k| *k == key) {
        return None;
    }
    model.access.failed.remove(&key);
    let (flake, timeout_seconds) = model.config.as_ref().map_or_else(
        || (String::new(), 0),
        |c| (c.flake.clone(), c.preflight_timeout_seconds),
    );
    let id = model.fresh_id();
    model.access.pending.insert(id, key);
    Some(
        Command::request_from_shell(AccessRequest {
            id,
            machine: machine.to_owned(),
            flake,
            commit,
            timeout_seconds,
        })
        .then_send(move |answer| Event::AccessAnswered { id, answer }),
    )
}

pub(super) fn answered(
    model: &mut Model,
    id: RequestId,
    answer: Result<(AccessConfig, AccessConfig), String>,
) -> Command<Effect, Event> {
    // Cancelled or from before a refresh: not waited for.
    let Some(key) = model.access.pending.remove(&id) else {
        return Command::done();
    };
    let machine = key.machine.clone();
    match answer {
        Ok(sides) => {
            if model.access.cache.len() >= CACHE_CAP {
                model.access.cache.remove(0);
            }
            model.access.cache.push((key, Arc::new(sides)));
        }
        Err(why) => {
            model.access.failed.insert(key, why);
        }
    }
    super::act::access_arrived(model, &machine);
    render()
}

/// The diff view was opened on the selected machine.
pub(super) fn open_view(model: &mut Model) -> Command<Effect, Event> {
    let name = model
        .view
        .index(&model.names())
        .and_then(|i| model.rows.get(i))
        .map(|r| r.machine.name.clone());
    let Some(name) = name.filter(|n| update_pending(model, n)) else {
        model.access.view = None;
        return render();
    };
    model.access.view = Some(name.clone());
    let asked = request(model, &name);
    Command::all(asked.into_iter().chain([render()]))
}

pub(super) fn close_view(model: &mut Model) -> Command<Effect, Event> {
    model.access.view = None;
    render()
}

/// Whether the pending system is known to differ from the running one.
fn update_pending(model: &Model, machine: &str) -> bool {
    model.rows.iter().any(|r| {
        r.machine.name == machine
            && matches!(
                (&r.probe, &r.eval),
                (Some(ProbeOutcome::Observed(o)), Some(EvalOutcome::Success(e)))
                    if o.current_system.as_ref().is_some_and(|c| *c != e.out_path)
            )
    })
}

/// Cancels the requests nobody is looking at any more.
pub(super) fn reap(model: &mut Model) -> Vec<Command<Effect, Event>> {
    let asking = match &model.confirm {
        Some(Confirm::Update { machine, .. }) => Some(machine.clone()),
        _ => None,
    };
    let view = model.access.view.clone();
    let mut commands = Vec::new();
    model.access.pending.retain(|id, key| {
        let wanted = asking.as_ref() == Some(&key.machine) || view.as_ref() == Some(&key.machine);
        if !wanted {
            commands.push(Command::notify_shell(CancelRequest { id: *id }).into());
        }
        wanted
    });
    commands
}

/// A refresh: what is out is about rows that are going away. The cache stays: its key says
/// what it is about.
pub(super) fn refresh(model: &mut Model) -> Vec<Command<Effect, Event>> {
    model.access.failed.clear();
    std::mem::take(&mut model.access.pending)
        .into_keys()
        .map(|id| Command::notify_shell(CancelRequest { id }).into())
        .collect()
}

pub(super) fn view(model: &Model) -> Option<AccessView> {
    let machine = model.access.view.as_ref()?;
    if !enabled(model) {
        return None;
    }
    let status = status(model, machine);
    let lockout = is_lockout(status.state());
    let public = model
        .config
        .as_ref()
        .is_some_and(|c| c.public_machines.contains(machine));
    let lines = view_lines(status.state())
        .into_iter()
        .map(|text| AccessLine {
            alarm: lockout && public && text.starts_with("lockout risk:"),
            text,
        })
        .collect();
    Some(AccessView {
        machine: machine.clone(),
        lines,
    })
}
