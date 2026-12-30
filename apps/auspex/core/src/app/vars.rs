//! The vars tab (`v`): a machine's generators and their status.
//!
//! Fetched only when the tab opens or is asked again, never by a refresh or a headless run.
//! Like the journal, the request is not in `outstanding`. It is cancelled when the tab closes,
//! another view of the machine opens (`J`, `H`), the selected machine changes, that machine is
//! probed again on its own, a refresh starts, auspex quits, or it is asked again; and nothing is asked
//! while an update holds `clan` (one that starts meanwhile cancels it). An answer is accepted
//! only for the request the tab is waiting for.

use auspex_domain::fleet::is_plain_name;
use auspex_domain::vars::VarStatus;
use crux_core::Command;
use crux_core::render::render;

use super::{Event, Model};
use crate::effects::{
    ActionKind, CancelRequest, Effect, Generation, RequestId, VarsAnswer, VarsRequest,
};
use crate::view::{VarsState, VarsView};

/// The open tab.
#[derive(Debug)]
pub(super) struct Open {
    view: VarsView,
    /// The request still out.
    pending: Option<RequestId>,
}

/// An update, alone or of all, runs `clan`.
fn clan_held(model: &Model) -> bool {
    model.roll_active()
        || model
            .action
            .as_ref()
            .is_some_and(|a| a.kind == ActionKind::Update && a.active())
}

/// `v`, and the tab's refresh key: opens the tab on the selected machine, or asks again.
pub(super) fn press(model: &mut Model) -> Command<Effect, Event> {
    let names = model.names();
    let Some(index) = model.view.index(&names) else {
        return Command::done();
    };
    let machine = model.rows[index].machine.name.clone();
    let class = model.rows[index].machine.class;
    let mut commands = model.close_views();
    let (state, pending) = if !is_plain_name(&machine) {
        let why = "not asked: not a machine name".to_owned();
        (VarsState::Failed(why), None)
    } else if clan_held(model) {
        (VarsState::Busy, None)
    } else {
        let generation = model.generation;
        let id = RequestId(model.next_id);
        model.next_id += 1;
        let flake = model
            .config
            .as_ref()
            .map(|c| c.flake.clone())
            .unwrap_or_default();
        commands.push(
            Command::request_from_shell(VarsRequest {
                id,
                generation,
                machine: machine.clone(),
                class,
                flake,
            })
            .then_send(move |answer| Event::VarsAnswered {
                generation,
                id,
                answer,
            }),
        );
        (VarsState::Loading, Some(id))
    };
    model.vars = Some(Open {
        view: VarsView { machine, state },
        pending,
    });
    commands.push(render());
    Command::all(commands)
}

/// Closes the tab, cancelling what it waits for.
pub(super) fn close_commands(model: &mut Model) -> Vec<Command<Effect, Event>> {
    model
        .vars
        .take()
        .and_then(|open| open.pending)
        .map(|id| Command::notify_shell(CancelRequest { id }).into())
        .into_iter()
        .collect()
}

/// Closes the tab when it shows `machine`, which is about to be probed again.
pub(super) fn close_for(model: &mut Model, machine: &str) -> Vec<Command<Effect, Event>> {
    match &model.vars {
        Some(open) if open.view.machine == machine => close_commands(model),
        _ => Vec::new(),
    }
}

/// Closes the tab when the selection is no longer the machine it shows.
pub(super) fn follow_selection(model: &mut Model) -> Vec<Command<Effect, Event>> {
    let names = model.names();
    let now = model.view.index(&names).map(|i| names[i]);
    match &model.vars {
        Some(open) if now != Some(open.view.machine.as_str()) => close_commands(model),
        _ => Vec::new(),
    }
}

/// After every event: a fetch gives way to an update, which runs `clan` too.
pub(super) fn yield_clan(model: &mut Model) -> Vec<Command<Effect, Event>> {
    if !clan_held(model) {
        return Vec::new();
    }
    let Some(open) = &mut model.vars else {
        return Vec::new();
    };
    let Some(id) = open.pending.take() else {
        return Vec::new();
    };
    open.view.state = VarsState::Busy;
    vec![Command::notify_shell(CancelRequest { id }).into(), render()]
}

/// The answer, if it is the one the tab is waiting for.
pub(super) fn answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: VarsAnswer,
) -> Command<Effect, Event> {
    let current = model.generation;
    let Some(open) = model
        .vars
        .as_mut()
        .filter(|o| generation == current && o.pending == Some(id))
    else {
        return Command::done();
    };
    open.pending = None;
    if let Ok(report) = &answer {
        let machine = open.view.machine.clone();
        if report.rows.iter().any(|r| r.status == VarStatus::Missing) {
            model.missing_vars.insert(machine);
        } else {
            model.missing_vars.remove(&machine);
        }
    }
    open.view.state = match answer {
        Ok(report) => VarsState::Read(report),
        Err(why) => VarsState::Failed(why),
    };
    render()
}

/// The tab as a shell draws it.
pub(super) fn view(model: &Model) -> Option<VarsView> {
    model.vars.as_ref().map(|o| o.view.clone())
}
