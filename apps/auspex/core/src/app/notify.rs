//! When the operator is told something (AUS-14). The words and the channel rules are the
//! domain's ([`auspex_domain::notify`]); here is only *when*.
//!
//! - **An action ended** ([`ended`]) and **an update of all ended** ([`rolled`]): asked for by
//!   the code that ends them. Nothing for one the operator stopped or that was refused before it
//!   started.
//! - **A machine became unreachable** ([`after`]): looked at once per refresh, when the fleet
//!   has settled, unless the refresh ran into its global deadline (then "unreachable" may only
//!   mean "not answered yet"). A machine auspex updated or
//!   rebooted during the refresh is left out.

use std::collections::BTreeSet;

use auspex_domain::notify::{Action as Told, Counts, Message, Outcome, Reach, Watch};
use auspex_domain::observe::ProbeOutcome;
use crux_core::Command;

use super::{Event, Generation, Inventory, Model};
use crate::effects::{ActionKind, ActionResult, Effect, NotifyRequest, RequestId};

/// What is remembered between refreshes.
#[derive(Debug, Default)]
pub(super) struct State {
    watch: Watch,
    /// The refresh `busy` belongs to.
    generation: Generation,
    /// Machines auspex was updating or rebooting at any time during this refresh.
    busy: BTreeSet<String>,
    /// The last refresh that was compared (or passed over).
    looked: Generation,
}

fn tell(message: Message, since: Option<RequestId>) -> Command<Effect, Event> {
    Command::notify_shell(NotifyRequest { message, since }).into()
}

/// An update, a build or a reboot of `machine` (request `id`) is over.
///
/// A reboot that ended `Failed` or `TimedOut` is told even when nothing was asked of the
/// machine: the operator pressed the key and may have left.
pub(super) fn ended(
    kind: ActionKind,
    machine: &str,
    result: ActionResult,
    id: RequestId,
) -> Option<Command<Effect, Event>> {
    let outcome = match result {
        ActionResult::Succeeded => Outcome::Succeeded,
        ActionResult::Failed => Outcome::Failed,
        ActionResult::TimedOut => Outcome::TimedOut,
        ActionResult::Cancelled | ActionResult::Refused => return None,
    };
    // Exhaustive: a new kind of action has to decide what it is called here. A preview is
    // waited for by whoever asked, and changed nothing: it is not told about.
    let action = match kind {
        ActionKind::Preview => return None,
        ActionKind::Update => Told::Update,
        ActionKind::Build => Told::Build,
        ActionKind::Reboot => Told::Reboot,
        ActionKind::Rollback => Told::Rollback,
    };
    let message = Message::Ended {
        action,
        machine: machine.to_owned(),
        outcome,
    };
    Some(tell(message, Some(id)))
}

/// An update of all, whose run in the Log tab is `run`, is over and was not stopped.
pub(super) fn rolled(
    counts: Counts,
    tags: Vec<String>,
    run: RequestId,
) -> Option<Command<Effect, Event>> {
    Message::rollout(counts, tags).map(|message| tell(message, Some(run)))
}

/// Run after every event.
pub(super) fn after(model: &mut Model) -> Option<Command<Effect, Event>> {
    if model.watch.generation != model.generation {
        model.watch.generation = model.generation;
        model.watch.busy.clear();
    }
    if model.view.quit || model.watch.looked == model.generation {
        return None;
    }
    let touching = model
        .action
        .as_ref()
        .filter(|a| {
            // Exhaustive: whether the action can take the machine off the network.
            a.active()
                && match a.kind {
                    ActionKind::Update | ActionKind::Reboot | ActionKind::Rollback => true,
                    ActionKind::Build | ActionKind::Preview => false,
                }
        })
        .map(|a| a.machine.clone());
    model.watch.busy.extend(touching);
    if let Some(roll) = model.roll.as_ref() {
        model.watch.busy.extend(roll.touched());
    }
    if model.inventory != Inventory::Loaded || !model.fleet_settled() {
        return None;
    }
    model.watch.looked = model.generation;
    if model.timed_out {
        return None;
    }
    let seen = model.rows.iter().filter_map(|row| {
        let reach = match row.probe.as_ref()? {
            ProbeOutcome::Observed(_) => Reach::Up,
            ProbeOutcome::Unreachable { .. } => Reach::Down,
            // It answered, and the probe went wrong: neither.
            ProbeOutcome::Failed { .. } => return None,
        };
        Some((row.machine.name.as_str(), reach))
    });
    let lost = model.watch.watch.settled(seen, &model.watch.busy);
    (!lost.is_empty()).then(|| tell(Message::Unreachable { machines: lost }, None))
}
