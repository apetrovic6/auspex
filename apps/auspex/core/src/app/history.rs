//! A machine's history (`H`): its timeline from this computer's log, and its system
//! generations, read over ssh.
//!
//! The lifecycle is the journal view's (`app/journal.rs`): asked only when the view is opened,
//! neither request in `outstanding`, both cancelled when the view closes, the selection leaves
//! the machine, the machine is probed again on its own, a refresh starts or auspex quits. An
//! answer is accepted only for the request the view is waiting for.
//!
//! **What a deploy made** is recorded only when what was confirmed for it and what the machine
//! says afterwards agree: the first probe after the update shows the confirmed path, and it is
//! passed to the shell ([`DeployedNote`]) to be written on the deploy's row. An update that
//! failed or timed out is recorded too when the machine ran something else before it. Any other
//! answer, no answer, or a refresh first leaves the row without it.

use auspex_domain::fleet::MachineClass;
use auspex_domain::observe::{ProbeOutcome, StorePath};
use crux_core::Command;
use crux_core::render::render;

use super::{Event, Model, Row};
use crate::effects::{
    CancelRequest, DeployedNote, Effect, Generation, GenerationsAnswer, GenerationsRequest,
    RequestId, TimelineAnswer, TimelineRequest,
};
use crate::view::{GenerationsState, HistoryView, TimelineState};

/// How long the generations query may take, its approval phase included.
pub const GENERATIONS_TIMEOUT_SECONDS: u64 = 60;

/// How long reading the log may take.
pub const TIMELINE_TIMEOUT_SECONDS: u64 = 10;

/// An update that has ended and whose machine has not been probed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Awaited {
    /// The deploy, as [`DeployedNote::action`] names it.
    pub(super) action: RequestId,
    /// The system the update was confirmed for.
    pub(super) confirmed: StorePath,
    /// What the machine ran when the update began, when it had said.
    pub(super) before: Option<StorePath>,
    /// The update failed or timed out.
    pub(super) failed: bool,
}

/// What `name`'s last probe says it runs.
pub(super) fn running(model: &Model, name: &str) -> Option<StorePath> {
    let row = model.rows.iter().find(|r| r.machine.name == name)?;
    match &row.probe {
        Some(ProbeOutcome::Observed(observed)) => observed.current_system.clone(),
        _ => None,
    }
}

/// The open history view.
#[derive(Debug)]
pub(super) struct Open {
    view: HistoryView,
    timeline: Option<RequestId>,
    generations: Option<RequestId>,
}

impl Open {
    /// What the view shows.
    pub(super) const fn view(&self) -> &HistoryView {
        &self.view
    }

    /// Moves the cursor `by` rows, staying in the list.
    pub(super) fn move_cursor(&mut self, by: i64) {
        let GenerationsState::Read(generations) = &self.view.generations else {
            return;
        };
        let last = generations.list.len().saturating_sub(1);
        let to = i64::try_from(self.view.cursor)
            .unwrap_or(i64::MAX)
            .saturating_add(by)
            .max(0);
        self.view.cursor = usize::try_from(to).unwrap_or(last).min(last);
    }
}

/// Why nothing is asked of `row`, if nothing is.
fn unreachable(row: &Row) -> Option<GenerationsState> {
    if let Err(e) = &row.target {
        return Some(GenerationsState::Unreachable(e.error.to_string()));
    }
    match &row.probe {
        None => Some(GenerationsState::NotProbed),
        Some(ProbeOutcome::Unreachable { reason }) => {
            Some(GenerationsState::Unreachable(reason.clone()))
        }
        Some(ProbeOutcome::Failed { reason }) => {
            Some(GenerationsState::ProbeFailed(reason.clone()))
        }
        Some(ProbeOutcome::Observed(_)) => None,
    }
}

/// `H`: opens the view on the selected machine, or reads an open one again.
pub(super) fn press(model: &mut Model) -> Command<Effect, Event> {
    let names = model.names();
    let Some(index) = model.view.index(&names) else {
        return Command::done();
    };
    let row = &model.rows[index];
    let machine = row.machine.name.clone();
    let darwin = row.machine.class == MachineClass::Darwin;
    let refused = unreachable(row);
    let target = row.target.as_ref().ok().map(|r| r.target.clone());
    let mut commands = model.close_views();
    let generation = model.generation;

    let timeline = RequestId(model.next_id);
    model.next_id += 1;
    commands.push(
        Command::request_from_shell(TimelineRequest {
            id: timeline,
            generation,
            machine: machine.clone(),
            timeout_seconds: TIMELINE_TIMEOUT_SECONDS,
        })
        .then_send(move |answer| Event::TimelineAnswered {
            generation,
            id: timeline,
            answer,
        }),
    );

    let (state, generations) = match (refused, target) {
        (None, Some(target)) => {
            let id = RequestId(model.next_id);
            model.next_id += 1;
            commands.push(
                Command::request_from_shell(GenerationsRequest {
                    id,
                    generation,
                    machine: machine.clone(),
                    target,
                    timeout_seconds: GENERATIONS_TIMEOUT_SECONDS,
                })
                .then_send(move |answer| Event::GenerationsAnswered {
                    generation,
                    id,
                    answer,
                }),
            );
            (GenerationsState::Loading, Some(id))
        }
        (Some(state), _) => (state, None),
        // `unreachable` refuses a row without a target first.
        (None, None) => (GenerationsState::NotProbed, None),
    };
    model.history = Some(Open {
        view: HistoryView {
            machine,
            darwin,
            timeline: TimelineState::Loading,
            generations: state,
            cursor: 0,
        },
        timeline: Some(timeline),
        generations,
    });
    commands.push(render());
    Command::all(commands)
}

/// Closes the view, cancelling what it waits for.
pub(super) fn close_commands(model: &mut Model) -> Vec<Command<Effect, Event>> {
    model
        .history
        .take()
        .into_iter()
        .flat_map(|open| [open.timeline, open.generations])
        .flatten()
        .map(|id| Command::notify_shell(CancelRequest { id }).into())
        .collect()
}

/// Closes the view when it shows `machine`, which is about to be probed again.
pub(super) fn close_for(model: &mut Model, machine: &str) -> Vec<Command<Effect, Event>> {
    match &model.history {
        Some(open) if open.view.machine == machine => close_commands(model),
        _ => Vec::new(),
    }
}

/// Closes the view when the selection is no longer the machine it shows.
pub(super) fn follow_selection(model: &mut Model) -> Vec<Command<Effect, Event>> {
    let names = model.names();
    let now = model.view.index(&names).map(|i| names[i]);
    match &model.history {
        Some(open) if now != Some(open.view.machine.as_str()) => close_commands(model),
        _ => Vec::new(),
    }
}

pub(super) fn timeline_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: TimelineAnswer,
) -> Command<Effect, Event> {
    let current = model.generation;
    let Some(open) = model
        .history
        .as_mut()
        .filter(|o| generation == current && o.timeline == Some(id))
    else {
        return Command::done();
    };
    open.timeline = None;
    open.view.timeline = match answer {
        Ok(timeline) => TimelineState::Read(timeline),
        Err(why) => TimelineState::Failed(why),
    };
    render()
}

pub(super) fn generations_answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: GenerationsAnswer,
) -> Command<Effect, Event> {
    let current = model.generation;
    let Some(open) = model
        .history
        .as_mut()
        .filter(|o| generation == current && o.generations == Some(id))
    else {
        return Command::done();
    };
    open.generations = None;
    open.view.generations = match answer {
        Ok(generations) => GenerationsState::Read(generations),
        Err(why) => GenerationsState::Failed(why),
    };
    render()
}

/// Tells the shell what `name` runs, if this is the first probe since an update and it shows
/// what that update was to deploy.
pub(super) fn probed(model: &mut Model, name: &str) -> Command<Effect, Event> {
    let Some(awaited) = model.deployed.remove(name) else {
        return Command::done();
    };
    let Some(ProbeOutcome::Observed(observed)) = model
        .rows
        .iter()
        .find(|r| r.machine.name == name)
        .and_then(|r| r.probe.as_ref())
    else {
        return Command::done();
    };
    let Some(system) = observed.current_system.clone() else {
        return Command::done();
    };
    if system != awaited.confirmed {
        return Command::done();
    }
    // A failed update of a machine that ran this already may have done nothing at all.
    if awaited.failed
        && awaited
            .before
            .as_ref()
            .is_none_or(|before| *before == system)
    {
        return Command::done();
    }
    Command::notify_shell(DeployedNote {
        action: awaited.action,
        machine: name.to_owned(),
        system,
        revision: observed.configuration_revision.clone(),
    })
    .into()
}

/// The view as a shell draws it.
pub(super) fn view(model: &Model) -> Option<HistoryView> {
    model.history.as_ref().map(|o| o.view.clone())
}
