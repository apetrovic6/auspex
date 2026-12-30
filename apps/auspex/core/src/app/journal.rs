//! A failed unit's journal (`J`): which unit, when it is asked for and when it is dropped.
//!
//! Fetched only when the view is opened, never at a refresh. The request is **not** in
//! `outstanding`: it holds no part of the fleet unsettled and the global deadline does not
//! concern it. It is cancelled when the view closes, when it moves to another unit, when the
//! selected machine changes, when that machine is probed again on its own (after an update)
//! and when a refresh starts (or auspex quits), which also closes the
//! view. An answer is accepted only for the request the view is waiting for.
//!
//! The unit's name is the machine's own word, so nothing is asked unless it passes
//! [`UnitName::parse`].

use auspex_domain::fleet::MachineClass;
use auspex_domain::journal::UnitName;
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::text::sanitize_line;
use crux_core::Command;
use crux_core::render::render;

use super::{Event, Model, Row};
use crate::effects::{CancelRequest, Effect, Generation, JournalAnswer, JournalRequest, RequestId};
use crate::view::{JournalState, JournalView};

/// How long one journal query may take, its approval phase included.
pub const JOURNAL_TIMEOUT_SECONDS: u64 = 60;

/// The open journal view.
#[derive(Debug)]
pub(super) struct Open {
    view: JournalView,
    /// The failed units as they were when the view last chose one, and which it chose: the
    /// next is found by index, so a repeated name cannot hold the view on one place.
    units: Vec<String>,
    at: usize,
    /// The request still out.
    pending: Option<RequestId>,
}

/// What to show for `row`'s `unit`, or what to ask.
fn look(row: &Row, unit: Option<&str>) -> Result<UnitName, JournalState> {
    if row.machine.class == MachineClass::Darwin {
        return Err(JournalState::Mac);
    }
    if let Err(e) = &row.target {
        return Err(JournalState::Unreachable(e.error.to_string()));
    }
    match &row.probe {
        None => return Err(JournalState::NotProbed),
        Some(ProbeOutcome::Unreachable { reason }) => {
            return Err(JournalState::Unreachable(reason.clone()));
        }
        Some(ProbeOutcome::Failed { reason }) => {
            return Err(JournalState::ProbeFailed(reason.clone()));
        }
        Some(ProbeOutcome::Observed(o)) if o.failed_units.is_none() => {
            return Err(JournalState::UnitsUnknown);
        }
        Some(ProbeOutcome::Observed(_)) => {}
    }
    let Some(unit) = unit else {
        return Err(JournalState::NoFailedUnit);
    };
    UnitName::parse(unit).map_err(JournalState::Refused)
}

fn failed_units(row: &Row) -> &[String] {
    match &row.probe {
        Some(ProbeOutcome::Observed(o)) => o.failed_units.as_deref().unwrap_or_default(),
        _ => &[],
    }
}

/// The selected row's index, by name.
fn selected(model: &Model) -> Option<usize> {
    let names = model.names();
    model.view.index(&names)
}

/// `J`: opens the view on the selected machine's first failed unit, or moves an open one to the
/// machine's next (round to the first; also the first when the list has changed since). With
/// one unit, or a state to show, it asks again.
pub(super) fn press(model: &mut Model) -> Command<Effect, Event> {
    let Some(index) = selected(model) else {
        return Command::done();
    };
    let row = &model.rows[index];
    let units = failed_units(row);
    let at = model
        .journal
        .as_ref()
        .filter(|open| !units.is_empty() && open.units == units)
        .map_or(0, |open| (open.at + 1) % units.len());
    let unit = units.get(at).cloned();
    let position = unit.is_some().then_some((at + 1, units.len()));
    let machine = row.machine.name.clone();
    let units = units.to_vec();
    let looked = look(row, unit.as_deref());
    let target = row.target.as_ref().ok().map(|r| r.target.clone());

    let mut commands = close_commands(model);
    commands.extend(super::history::close_commands(model));
    let (state, pending) = match (looked, target) {
        (Ok(name), Some(target)) => {
            let generation = model.generation;
            let id = RequestId(model.next_id);
            model.next_id += 1;
            commands.push(
                Command::request_from_shell(JournalRequest {
                    id,
                    generation,
                    machine: machine.clone(),
                    target,
                    unit: name,
                    timeout_seconds: JOURNAL_TIMEOUT_SECONDS,
                })
                .then_send(move |answer| Event::JournalAnswered {
                    generation,
                    id,
                    answer,
                }),
            );
            (JournalState::Loading, Some(id))
        }
        (Err(state), _) => (state, None),
        // `look` refuses a row without a target first.
        (Ok(_), None) => (JournalState::NotProbed, None),
    };
    model.journal = Some(Open {
        view: JournalView {
            machine,
            unit: unit.as_deref().map(sanitize_line),
            position,
            state,
        },
        units,
        at,
        pending,
    });
    commands.push(render());
    Command::all(commands)
}

/// Closes the view, cancelling what it waits for.
pub(super) fn close_commands(model: &mut Model) -> Vec<Command<Effect, Event>> {
    model
        .journal
        .take()
        .and_then(|open| open.pending)
        .map(|id| Command::notify_shell(CancelRequest { id }).into())
        .into_iter()
        .collect()
}

/// Closes the view when it shows `machine`, which is about to be probed again.
pub(super) fn close_for(model: &mut Model, machine: &str) -> Vec<Command<Effect, Event>> {
    match &model.journal {
        Some(open) if open.view.machine == machine => close_commands(model),
        _ => Vec::new(),
    }
}

/// Closes the view when the selection is no longer the machine it shows.
pub(super) fn follow_selection(model: &mut Model) -> Vec<Command<Effect, Event>> {
    if model.journal.is_none() {
        return Vec::new();
    }
    let now = selected(model).map(|i| model.rows[i].machine.name.as_str());
    match &model.journal {
        Some(open) if now != Some(open.view.machine.as_str()) => close_commands(model),
        _ => Vec::new(),
    }
}

/// The answer, if it is the one the view is waiting for.
pub(super) fn answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: JournalAnswer,
) -> Command<Effect, Event> {
    let current = model.generation;
    let Some(open) = model
        .journal
        .as_mut()
        .filter(|o| generation == current && o.pending == Some(id))
    else {
        return Command::done();
    };
    open.pending = None;
    open.view.state = match answer {
        Ok(journal) => JournalState::Read(journal),
        Err(why) => JournalState::Failed(why),
    };
    render()
}

/// The view as a shell draws it.
pub(super) fn view(model: &Model) -> Option<JournalView> {
    model.journal.as_ref().map(|o| o.view.clone())
}
