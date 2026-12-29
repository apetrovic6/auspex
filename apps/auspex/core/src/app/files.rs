//! How many of the commits a machine is behind touch a file it imports.
//!
//! It costs one more evaluation per machine, so it comes last: only for a machine that is
//! behind and whose configuration evaluated, only once the fleet has settled, one machine at a
//! time, and never while the operator is acting. A refresh, an action or a quit cancels it.
//! It changes no status and never holds the fleet unsettled.

use auspex_domain::behind::DeployedCommit;
use auspex_domain::eval::EvalOutcome;
use auspex_domain::files::{FilesAnswer, FilesUnknown};
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::report::MachineReport;
use crux_core::Command;
use crux_core::render::render;

use super::{Event, Model, Pending, Row};
use crate::effects::{Effect, FilesRequest, Generation, RequestId};

impl Row {
    /// Whether there are commits behind for a file list to say something about.
    const fn is_behind(&self) -> bool {
        matches!(&self.behind, Some(Ok(c)) if c.behind > 0)
    }

    /// `report` with the count, when `counting` is on and there is something to say.
    pub(super) fn with_files(&self, report: MachineReport, counting: bool) -> MachineReport {
        if !counting || !self.is_behind() {
            return report;
        }
        match (&self.files, &self.eval) {
            (Some(files), _) => report.with_commits_touching_files(files),
            (None, Some(EvalOutcome::Error(_))) => {
                report.with_commits_touching_files(&Err(FilesUnknown::NotEvaluated))
            }
            (None, _) => report,
        }
    }
}

impl Model {
    pub(super) fn counts_files(&self) -> bool {
        self.config.as_ref().is_some_and(|c| c.files.is_some())
    }

    /// The operator is acting, or being asked about it.
    fn operator_busy(&self) -> bool {
        self.action_active()
            || self.shell.is_some()
            || self.confirm.is_some()
            || self.freeze.rechecking()
    }
}

/// Run after every event: gives a listing up when the operator starts acting, and starts the
/// next one when there is nothing else to do.
pub(super) fn schedule(model: &mut Model) -> Vec<Command<Effect, Event>> {
    if model.view.quit {
        return Vec::new();
    }
    let out = model
        .outstanding
        .values()
        .any(|p| matches!(p, Pending::Files(_)));
    if model.operator_busy() {
        if !out {
            return Vec::new();
        }
        let mut commands = model.cancel_where(|p| matches!(p, Pending::Files(_)));
        // Asked again once the operator is done.
        for row in &mut model.rows {
            if row.files == Some(Err(FilesUnknown::Computing)) {
                row.files = None;
            }
        }
        commands.push(render());
        return commands;
    }
    if out || !model.fleet_settled() {
        return Vec::new();
    }
    let Some(config) = model.config.as_ref() else {
        return Vec::new();
    };
    let Some(files) = config.files else {
        return Vec::new();
    };
    let flake = config.flake.clone();
    let next = model.rows.iter_mut().find_map(|row| {
        if row.files.is_some() || !row.is_behind() {
            return None;
        }
        if !matches!(row.eval, Some(EvalOutcome::Success(_))) {
            return None;
        }
        let Some(ProbeOutcome::Observed(observed)) = &row.probe else {
            return None;
        };
        let commit = DeployedCommit::parse(observed.configuration_revision.as_deref()?)?;
        let head = row.behind.as_ref()?.as_ref().ok()?.head.clone();
        row.files = Some(Err(FilesUnknown::Computing));
        Some((row.machine.name.clone(), row.machine.class, commit, head))
    });
    let Some((machine, class, commit, head)) = next else {
        return Vec::new();
    };
    let generation = model.generation;
    let id = model.issue(Pending::Files(machine.clone()));
    vec![
        Command::request_from_shell(FilesRequest {
            id,
            generation,
            machine,
            class,
            flake,
            commit,
            evaluate: files.evaluate,
            head,
        })
        .then_send(move |answer| Event::FilesAnswered {
            generation,
            id,
            answer,
        }),
        render(),
    ]
}

pub(super) fn answered(
    model: &mut Model,
    generation: Generation,
    id: RequestId,
    answer: FilesAnswer,
) -> Command<Effect, Event> {
    match model.accept(generation, id, |p| matches!(p, Pending::Files(_))) {
        Some(Pending::Files(name)) => {
            if let Some(row) = model.row_mut(&name) {
                let behind = row.behind.as_ref().and_then(|b| b.as_ref().ok());
                let most = behind.map_or(0, |c| c.behind);
                // The same commits: more of them than there are means they were not.
                row.files = Some(match answer {
                    Ok(n) if n > most => Err(FilesUnknown::CheckoutChanged),
                    answer => answer,
                });
            }
            render()
        }
        _ => Command::done(),
    }
}

/// The shell will not wait longer: every machine still to be listed is unknown.
pub(super) fn deadline(model: &mut Model, generation: Generation) -> Command<Effect, Event> {
    if generation != model.generation || !model.counts_files() {
        return Command::done();
    }
    let mut commands = model.cancel_where(|p| matches!(p, Pending::Files(_)));
    for row in &mut model.rows {
        let waiting = matches!(row.files, None | Some(Err(FilesUnknown::Computing)));
        let listed = matches!(row.eval, Some(EvalOutcome::Success(_)));
        if waiting && listed && row.is_behind() {
            row.files = Some(Err(FilesUnknown::NotComputed));
        }
    }
    commands.push(render());
    Command::all(commands)
}
