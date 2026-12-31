//! The option diff (AUS-22): when it is asked for, what is kept of it, and what it says.
//!
//! It is asked only for the update dialog and the diff view, never by a scan, so it is not in
//! `outstanding` and holds no fleet unsettled. A request nobody is looking at any more is
//! cancelled ([`reap`]).
//!
//! An answer depends on the machine, the deployed commit, the pending toplevel of the last scan
//! and the tree the evaluation read, which may have moved since that scan. So it is kept with
//! the clean tree it was made from, and used only while the last look saw that tree. One from a
//! dirty or moving tree is kept only while somebody is looking at it, and not past a refresh.
//!
//! The dialog looks at the tree as it opens. An answer about another one is not shown there:
//! it is asked for once more, and after that the fleet is said to keep changing.

use std::collections::BTreeMap;
use std::sync::Arc;

use auspex_domain::access::{
    AccessConfig, AccessDiff, Login, Notice, State, compare, dialog_lines, is_lockout, view_lines,
};
use auspex_domain::behind::DeployedCommit;
use auspex_domain::eval::EvalOutcome;
use auspex_domain::fleet::MachineClass;
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::preflight::TreeState;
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

#[derive(Debug)]
struct Entry {
    key: Key,
    /// The commit of the clean tree the pending side was evaluated from; `None` for a tree
    /// that was dirty or moved.
    tree: Option<String>,
    sides: Sides,
}

#[derive(Debug, Default)]
pub(super) struct Store {
    /// Oldest first.
    cache: Vec<Entry>,
    /// The clean tree the last look at the fleet repository saw; `None` when it was dirty, or
    /// nothing was seen since the last refresh.
    tree: Option<String>,
    /// The machine of the last dialog look and the tree it saw, while that question is about:
    /// an answer for another machine moves `tree`, and must not move what the dialog judges by.
    looked: Option<(String, Option<String>)>,
    /// What is out, and whether it was asked a second time for a dialog that had looked at
    /// another tree.
    pending: BTreeMap<RequestId, (Key, bool)>,
    /// Why the last ask failed, until the next ask or refresh. Not kept: a failure may pass.
    failed: BTreeMap<Key, String>,
    /// The machine whose diff view is open.
    view: Option<String>,
}

impl Store {
    fn cached(&self, key: &Key) -> Option<&Sides> {
        let tree = match &self.looked {
            Some((machine, tree)) if *machine == key.machine => tree,
            _ => &self.tree,
        };
        self.cache
            .iter()
            .find(|e| e.key == *key && (e.tree.is_none() || e.tree == *tree))
            .map(|e| &e.sides)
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

/// The commit a look at the tree stands for: `HEAD`, when nothing tracked has changed.
pub(super) fn identity(tree: &Result<TreeState, String>) -> Option<String> {
    tree.as_ref()
        .ok()
        .filter(|t| t.changed_files == 0)
        .and_then(|t| t.head.clone())
}

/// A look at the fleet repository: what was kept from another tree is not used while this one
/// stands, and what had no tree of its own is dropped.
pub(super) fn seen_tree(model: &mut Model, tree: Option<String>) {
    model.access.tree = tree;
    model.access.cache.retain(|e| e.tree.is_some());
}

/// The look a dialog about `machine` opens with.
pub(super) fn dialog_looked(model: &mut Model, machine: &str, tree: Option<String>) {
    model.access.looked = Some((machine.to_owned(), tree.clone()));
    seen_tree(model, tree);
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
    let commit = deployed_commit(row.probe.as_ref())?;
    let key = Key {
        machine: machine.to_owned(),
        commit: commit.id().to_owned(),
        pending: eval.out_path.as_str().to_owned(),
    };
    Ok((key, commit))
}

/// The commit the probe says the machine runs, or why its source cannot be read.
pub(super) fn deployed_commit(probe: Option<&ProbeOutcome>) -> Result<DeployedCommit, String> {
    let Some(ProbeOutcome::Observed(observed)) = probe else {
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
    Ok(commit)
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

/// The lockouts of a comparison already made, for the plan of an update of all. One of another
/// tree counts too: it can only take a machine out of the plan.
pub(super) fn cached_lockouts(model: &Model, machine: &str) -> Vec<String> {
    if !enabled(model) {
        return Vec::new();
    }
    let Ok((key, _)) = key(model, machine) else {
        return Vec::new();
    };
    model
        .access
        .cache
        .iter()
        .find(|e| e.key == key)
        .map_or_else(Vec::new, |e| compared(model, machine, &e.sides).lockouts)
}

/// Whether `machine` has a comparison of this tree with everything in it read.
pub(super) fn is_compared(model: &Model, machine: &str) -> bool {
    matches!(
        status(model, machine),
        Status::Compared(d) if d.unreadable.is_empty() && !d.tree_unsure
    )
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
    let out = model.access.pending.values().any(|(k, _)| *k == key);
    if model.access.cached(&key).is_some() || out {
        return None;
    }
    Some(ask(model, key, commit, false))
}

fn ask(model: &mut Model, key: Key, commit: DeployedCommit, again: bool) -> Command<Effect, Event> {
    let machine = key.machine.clone();
    model.access.failed.remove(&key);
    let (flake, timeout_seconds) = model.config.as_ref().map_or_else(
        || (String::new(), 0),
        |c| (c.flake.clone(), c.preflight_timeout_seconds),
    );
    let id = model.fresh_id();
    model.access.pending.insert(id, (key, again));
    Command::request_from_shell(AccessRequest {
        id,
        machine,
        flake,
        commit,
        timeout_seconds,
    })
    .then_send(move |answer| Event::AccessAnswered { id, answer })
}

/// Whether an open dialog about `machine` looked at another tree than `tree`.
fn dialog_saw_another(model: &Model, machine: &str, tree: Option<&str>) -> bool {
    matches!(
        &model.confirm,
        Some(Confirm::Update { machine: asked, answer, .. })
            if asked == machine && identity(&answer.tree).as_deref() != tree
    )
}

pub(super) fn answered(
    model: &mut Model,
    id: RequestId,
    answer: Result<(AccessConfig, AccessConfig, Option<String>), String>,
) -> Command<Effect, Event> {
    // Cancelled or from before a refresh: not waited for.
    let Some((key, again)) = model.access.pending.remove(&id) else {
        return Command::done();
    };
    let machine = key.machine.clone();
    let mut asked = None;
    match answer {
        Ok((_, _, tree)) if dialog_saw_another(model, &machine, tree.as_deref()) => {
            if again {
                let why = "the fleet keeps changing".to_owned();
                model.access.failed.insert(key, why);
            } else if let Ok((key, commit)) = self::key(model, &machine) {
                asked = Some(ask(model, key, commit, true));
            }
        }
        Ok((old, new, tree)) => {
            // Not kept past whoever is looking, and no word on where the fleet stands.
            let tree = tree.filter(|_| !new.tree_unsure);
            let looked_again = !new.tree_unsure;
            model.access.cache.retain(|e| e.key != key);
            if model.access.cache.len() >= CACHE_CAP {
                model.access.cache.remove(0);
            }
            if looked_again {
                model.access.tree.clone_from(&tree);
            }
            model.access.cache.push(Entry {
                key,
                tree,
                sides: Arc::new((old, new)),
            });
        }
        Err(why) => {
            model.access.failed.insert(key, why);
        }
    }
    super::act::access_arrived(model, &machine);
    Command::all(asked.into_iter().chain([render()]))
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

/// Cancels the requests nobody is looking at any more, and asks again where somebody is
/// looking and nothing is out (a refresh cancelled it).
pub(super) fn reap(model: &mut Model) -> Vec<Command<Effect, Event>> {
    let asking = match &model.confirm {
        Some(Confirm::Update { machine, .. }) => Some(machine.clone()),
        _ => None,
    };
    let view = model.access.view.clone();
    let rechecking = model.freeze.rechecking_update().map(str::to_owned);
    let wanted = |machine: &String| {
        [&asking, &view, &rechecking]
            .iter()
            .any(|w| w.as_ref() == Some(machine))
    };
    let asked_or_rechecking = |machine: &String| {
        [&asking, &rechecking]
            .iter()
            .any(|w| w.as_ref() == Some(machine))
    };
    if !model
        .access
        .looked
        .as_ref()
        .is_some_and(|(machine, _)| asked_or_rechecking(machine))
    {
        model.access.looked = None;
    }
    let mut commands = Vec::new();
    model.access.pending.retain(|id, (key, _)| {
        let keep = wanted(&key.machine);
        if !keep {
            commands.push(Command::notify_shell(CancelRequest { id: *id }).into());
        }
        keep
    });
    model
        .access
        .cache
        .retain(|e| e.tree.is_some() || wanted(&e.key.machine));
    for machine in [&asking, &view].into_iter().flatten() {
        if matches!(status(model, machine), Status::Checking) {
            commands.extend(request(model, machine));
        }
    }
    commands
}

/// Cancels what is out for `machine`: it was asked before the look at a dirty tree, which may
/// not be the tree it is reading.
pub(super) fn forget_pending(model: &mut Model, machine: &str) -> Vec<Command<Effect, Event>> {
    let mut commands = Vec::new();
    model.access.pending.retain(|id, (key, _)| {
        let keep = key.machine != machine;
        if !keep {
            commands.push(Command::notify_shell(CancelRequest { id: *id }).into());
        }
        keep
    });
    commands
}

/// A refresh: what is out is about rows that are going away. What was read from a clean tree
/// stays: its key says what it is about.
pub(super) fn refresh(model: &mut Model) -> Vec<Command<Effect, Event>> {
    model.access.failed.clear();
    seen_tree(model, None);
    std::mem::take(&mut model.access.pending)
        .into_keys()
        .map(|id| Command::notify_shell(CancelRequest { id }).into())
        .collect()
}

/// A line as a shell draws it.
pub(super) fn line(n: Notice, public: bool) -> AccessLine {
    AccessLine {
        lockout: n.lockout,
        alarm: n.lockout && public,
        checking: n.checking,
        text: n.text,
    }
}

pub(super) fn view(model: &Model) -> Option<AccessView> {
    let machine = model.access.view.as_ref()?;
    if !enabled(model) {
        return None;
    }
    let status = status(model, machine);
    let public = model
        .config
        .as_ref()
        .is_some_and(|c| c.public_machines.contains(machine));
    let lines = view_lines(status.state())
        .into_iter()
        .map(|n| line(n, public))
        .collect();
    Some(AccessView {
        machine: machine.clone(),
        lines,
    })
}
