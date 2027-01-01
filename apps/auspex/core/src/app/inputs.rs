//! The flake's inputs (`:inputs`): what `flake.lock` says, read when asked.
//!
//! As for `J`, the request is not in `outstanding`: it holds no part of the fleet unsettled. It
//! is cancelled when the view closes (also for another view, a refresh or quitting) and when it
//! is asked again, and an answer is accepted only for the request the view waits for. It needs no
//! act mode: it changes nothing.

use crux_core::Command;
use crux_core::render::render;

use super::{Event, Model};
use crate::effects::{CancelRequest, Effect, InputsAnswer, InputsRequest, RequestId};
use crate::view::{InputsState, InputsView};

/// The open view.
#[derive(Debug)]
pub(super) struct Open {
    view: InputsView,
    /// The request still out.
    pending: Option<RequestId>,
}

/// `:inputs`, and `r` in the view: opens it, or reads again.
pub(super) fn open(model: &mut Model) -> Command<Effect, Event> {
    // Before the configuration there is no fleet to read.
    let Some(flake) = model.config.as_ref().map(|c| c.flake.clone()) else {
        return Command::done();
    };
    let mut commands = model.close_views();
    let id = RequestId(model.next_id);
    model.next_id += 1;
    commands.push(
        Command::request_from_shell(InputsRequest { id, flake })
            .then_send(move |answer| Event::InputsAnswered { id, answer }),
    );
    model.inputs = Some(Open {
        view: InputsView {
            state: InputsState::Loading,
        },
        pending: Some(id),
    });
    commands.push(render());
    Command::all(commands)
}

/// Closes the view, cancelling what it waits for.
pub(super) fn close_commands(model: &mut Model) -> Vec<Command<Effect, Event>> {
    model
        .inputs
        .take()
        .and_then(|open| open.pending)
        .map(|id| Command::notify_shell(CancelRequest { id }).into())
        .into_iter()
        .collect()
}

/// The answer of request `id`.
pub(super) fn answered(
    model: &mut Model,
    id: RequestId,
    answer: InputsAnswer,
) -> Command<Effect, Event> {
    let Some(open) = model.inputs.as_mut().filter(|o| o.pending == Some(id)) else {
        return Command::done();
    };
    open.pending = None;
    open.view.state = match answer {
        Ok(read) => InputsState::Read(read),
        Err(why) => InputsState::Failed(why),
    };
    render()
}

pub(super) fn view(model: &Model) -> Option<InputsView> {
    model.inputs.as_ref().map(|open| open.view.clone())
}
