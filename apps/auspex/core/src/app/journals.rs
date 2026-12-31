//! One unit's journal across the fleet (`:journal`): who is asked, who is left out, and what
//! each said.
//!
//! Asked only for the command and for `r` in its view. As for `J`, the requests are not in
//! `outstanding`: they hold no part of the fleet unsettled and the global deadline does not
//! concern them. They are cancelled when the view closes (also for another view, a refresh or
//! quitting) and when the operator stops waiting.
//!
//! Every listed NixOS machine is asked, one that was not probed or did not answer the probe
//! too: the probe's word may be old. Left out are Macs, which have no systemd, and machines the
//! probe saw with no installed system.

use std::sync::Arc;

use auspex_domain::fleet::{MachineClass, Target};
use auspex_domain::journal::UnitName;
use auspex_domain::journals::{Entry, Found, Since, merge};
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::text::sanitized_tail;
use crux_core::Command;
use crux_core::render::render;

use super::{Event, JOURNAL_TIMEOUT_SECONDS, Model, Row};
use crate::effects::{CancelRequest, Effect, RequestId, UnitJournalAnswer, UnitJournalRequest};
use crate::view::{HostJournal, HostState, UnitJournalView};

/// The open view.
#[derive(Debug)]
pub(super) struct Open {
    unit: UnitName,
    since: Since,
    view: UnitJournalView,
    /// Each host's entries and whether older ones were cut, by the view's index.
    entries: Vec<(Vec<Entry>, bool)>,
    /// The requests still out, and whose they are.
    pending: Vec<(RequestId, usize)>,
}

/// Whether and how `row` is asked.
fn look(row: &Row) -> Result<Target, HostState> {
    if row.machine.class == MachineClass::Darwin {
        return Err(HostState::Mac);
    }
    if let Some(ProbeOutcome::Observed(o)) = &row.probe
        && o.current_system.is_none()
    {
        return Err(HostState::NotInstalled);
    }
    match &row.target {
        Ok(resolved) => Ok(resolved.target.clone()),
        Err(e) => Err(HostState::Failed(e.error.to_string())),
    }
}

/// Opens the view and asks every machine that can be asked.
pub(super) fn open(model: &mut Model, unit: UnitName, since: Since) -> Command<Effect, Event> {
    let mut commands = model.close_views();
    model.unit_journals_asked += 1;
    let mut hosts = Vec::new();
    let mut pending = Vec::new();
    for row in &model.rows {
        let machine = row.machine.name.clone();
        let state = match look(row) {
            Ok(target) => {
                let id = RequestId(model.next_id);
                model.next_id += 1;
                pending.push((id, hosts.len()));
                commands.push(
                    Command::request_from_shell(UnitJournalRequest {
                        id,
                        machine: machine.clone(),
                        target,
                        unit: unit.clone(),
                        since,
                        timeout_seconds: JOURNAL_TIMEOUT_SECONDS,
                    })
                    .then_send(move |answer| Event::UnitJournalAnswered { id, answer }),
                );
                HostState::Waiting
            }
            Err(state) => state,
        };
        hosts.push(HostJournal { machine, state });
    }
    let entries = vec![(Vec::new(), false); hosts.len()];
    model.unit_journal = Some(Open {
        view: UnitJournalView {
            unit: unit.as_str().to_owned(),
            since,
            lines: Arc::new(Vec::new()),
            asked: model.unit_journals_asked,
            hosts,
        },
        entries,
        unit,
        since,
        pending,
    });
    commands.push(render());
    Command::all(commands)
}

/// `r`: everything again.
pub(super) fn again(model: &mut Model) -> Command<Effect, Event> {
    match &model.unit_journal {
        Some(o) => {
            let (unit, since) = (o.unit.clone(), o.since);
            open(model, unit, since)
        }
        None => Command::done(),
    }
}

/// `x`: the machines still waited for are given up.
pub(super) fn stop(model: &mut Model) -> Command<Effect, Event> {
    let Some(open) = &mut model.unit_journal else {
        return Command::done();
    };
    let mut commands: Vec<Command<Effect, Event>> = Vec::new();
    for (id, host) in std::mem::take(&mut open.pending) {
        open.view.hosts[host].state = HostState::NotWaited;
        commands.push(Command::notify_shell(CancelRequest { id }).into());
    }
    commands.push(render());
    Command::all(commands)
}

/// Closes the view, cancelling what it waits for.
pub(super) fn close_commands(model: &mut Model) -> Vec<Command<Effect, Event>> {
    model
        .unit_journal
        .take()
        .into_iter()
        .flat_map(|open| open.pending)
        .map(|(id, _)| Command::notify_shell(CancelRequest { id }).into())
        .collect()
}

/// An answer, if the view still waits for it.
pub(super) fn answered(
    model: &mut Model,
    id: RequestId,
    answer: UnitJournalAnswer,
) -> Command<Effect, Event> {
    let Some(open) = &mut model.unit_journal else {
        return Command::done();
    };
    let Some(at) = open.pending.iter().position(|(p, _)| *p == id) else {
        return Command::done();
    };
    let (_, host) = open.pending.remove(at);
    open.view.hosts[host].state = match answer {
        Ok(Found::Entries {
            entries,
            cut,
            partial,
            unread,
        }) => {
            open.entries[host] = (entries, cut);
            let slices: Vec<(&str, &[Entry], bool)> = open
                .view
                .hosts
                .iter()
                .zip(&open.entries)
                .map(|(h, (entries, cut))| (h.machine.as_str(), entries.as_slice(), *cut))
                .collect();
            open.view.lines = Arc::new(merge(&slices));
            HostState::Lines { partial, unread }
        }
        Ok(Found::Quiet) => HostState::Quiet,
        Ok(Found::Lacks) => HostState::Lacks,
        Ok(Found::Denied) => HostState::Denied,
        Err(why) => HostState::Failed(sanitized_tail(&why, 1).pop().unwrap_or_default()),
    };
    render()
}

/// The view as a shell draws it.
pub(super) fn view(model: &Model) -> Option<UnitJournalView> {
    model.unit_journal.as_ref().map(|o| o.view.clone())
}
