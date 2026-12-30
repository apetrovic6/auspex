//! The preview of what an update would restart, asked for from the update dialog (Tab).
//!
//! It is an action like the others ([`ActionKind::Preview`]): one at a time, under the fleet's
//! lock, cancelled by quitting, its output in the Log tab. It builds, copies and runs the new
//! system's dry run on the machine, and so it is asked about first, in those words.
//!
//! An answer is about one pending system on one deployed one. It is dropped as soon as either
//! changes, or the fleet is read again.

use auspex_domain::fleet::MachineClass;
use auspex_domain::observe::StorePath;
use auspex_domain::restarts::{self, DryRun, REMOTE_LIMIT_SECONDS};
use auspex_domain::text::sanitize_line;
use crux_core::Command;
use crux_core::render::render;

use super::act::{Confirm, article};
use super::{Event, Model, history, roll};
use crate::effects::{ActionEnd, ActionKind, ActionResult, Effect, Generation, PreflightAnswer};
use crate::view::PreviewView;

/// The preview that is running, or the last one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Preview {
    machine: String,
    /// The pending system it is of.
    path: StorePath,
    /// What the machine ran when it was asked for.
    before: Option<StorePath>,
    generation: Generation,
    /// `None` while it runs.
    answer: Option<DryRun>,
    open: bool,
}

/// The pending system of `machine` that an update would install now.
fn pending(model: &Model, machine: &str) -> Option<StorePath> {
    super::act::check(model, ActionKind::Preview, machine)
        .ok()
        .map(|s| s.store_path)
}

/// Whether what `p` was asked about is still what there is.
fn current(model: &Model, p: &Preview) -> bool {
    p.generation == model.generation
        && pending(model, &p.machine).as_ref() == Some(&p.path)
        && history::running(model, &p.machine) == p.before
}

/// Forgets a preview that is no longer about this fleet and this machine.
pub(super) fn reap(model: &mut Model) {
    if model.preview.as_ref().is_some_and(|p| !current(model, p)) {
        model.preview = None;
    }
}

/// Why there can be no preview of `machine`. The update itself is not affected.
fn why_not(model: &Model, machine: &str, answer: &PreflightAnswer) -> Option<String> {
    let row = model.rows.iter().find(|r| r.machine.name == machine)?;
    if row.machine.class != MachineClass::Nixos {
        return Some("it is a Mac, which has no dry run of an activation".to_owned());
    }
    match row.machine.build_host.as_deref() {
        Some("localhost") => {}
        None | Some("") => {
            return Some(
                "clan builds it on the machine itself (no deploy.buildHost), and auspex only \
                 previews what is built here"
                    .to_owned(),
            );
        }
        Some(host) => {
            return Some(format!(
                "clan builds it on {} (deploy.buildHost), and auspex only previews what is \
                 built here",
                sanitize_line(host)
            ));
        }
    }
    // `b`'s rule: this machine builds only its own system.
    if let Err(why) = super::act::check(model, ActionKind::Build, machine) {
        return Some(why);
    }
    if !answer.tree.as_ref().is_ok_and(|t| t.changed_files == 0) {
        return Some(
            "the fleet repository has uncommitted changes (or could not be read): clan builds \
             such a tree without its dirty revision, so the system may not be the one previewed"
                .to_owned(),
        );
    }
    if row.target.is_err() {
        return Some("it has no usable ssh target".to_owned());
    }
    None
}

/// Tab in the update dialog: shows the preview there is, or asks whether to make one.
pub(super) fn asked(model: &mut Model) -> Command<Effect, Event> {
    model.view.notice = None;
    let Some(Confirm::Update {
        machine,
        path,
        answer,
        review,
        ..
    }) = &model.confirm
    else {
        return Command::done();
    };
    if !review.refusals.is_empty() {
        return Command::done();
    }
    let (machine, path, answer) = (machine.clone(), path.clone(), answer.clone());
    let Some(system) = pending(model, &machine).filter(|s| s.as_str() == path) else {
        return model.notice(format!(
            "the pending system of {machine} changed: press u again"
        ));
    };
    if let Some(p) = model
        .preview
        .as_mut()
        .filter(|p| p.machine == machine && p.path == system && p.answer.is_some())
    {
        p.open = true;
        model.confirm = None;
        return render();
    }
    if let Some(why) = why_not(model, &machine, &answer) {
        return model.notice(format!("no preview of {machine}: {why}"));
    }
    model.ask(Confirm::Preview {
        machine,
        path: system,
    });
    render()
}

/// What the question says will happen, before it does.
pub(super) fn explanation(machine: &str) -> Vec<String> {
    vec![
        format!(
            "it builds the pending system here, copies it to {machine}, and runs that system's \
             switch-to-configuration dry-activate there as root."
        ),
        "nothing is switched; no profile and no boot entry changes. The dry run does run the \
         activation snippets that say they support it."
            .to_owned(),
        format!(
            "stopping it leaves what was copied; a dry run already started may go on for up to \
             {REMOTE_LIMIT_SECONDS} s."
        ),
    ]
}

/// `y`: everything is decided again, and then the fleet's lock is taken.
pub(super) fn confirmed(
    model: &mut Model,
    machine: String,
    path: StorePath,
) -> Command<Effect, Event> {
    if let Err(why) = still(model, &machine, &path) {
        return model.notice(why);
    }
    roll::lock_for_preview(model, machine, path)
}

/// The rules that must hold at the `y`, and again when the lock is held.
pub(super) fn still(model: &Model, machine: &str, path: &StorePath) -> Result<(), String> {
    if !model.act {
        return Err("act mode is off".to_owned());
    }
    if let Some(a) = model.action.as_ref().filter(|a| a.active()) {
        return Err(format!(
            "{} of {} is already running",
            article(a.kind),
            a.machine
        ));
    }
    if model.roll_active() {
        return Err("an update of all machines is running".to_owned());
    }
    if pending(model, machine).as_ref() != Some(path) {
        return Err(format!(
            "the pending system of {machine} changed: press u again"
        ));
    }
    Ok(())
}

/// The preview is starting.
pub(super) fn started(model: &mut Model, machine: String, path: StorePath) {
    model.preview = Some(Preview {
        before: history::running(model, &machine),
        generation: model.generation,
        machine,
        path,
        answer: None,
        open: false,
    });
}

/// The system the running preview is of, for its request.
pub(super) fn system(model: &Model, machine: &str) -> Option<StorePath> {
    model
        .preview
        .as_ref()
        .filter(|p| p.machine == machine)
        .map(|p| p.path.clone())
}

/// The preview's action is over.
pub(super) fn ended(model: &mut Model, machine: &str, end: &ActionEnd) {
    let answer = (end.result == ActionResult::Succeeded)
        .then(|| end.preview.as_deref().and_then(restarts::parse))
        .flatten();
    let why = match (&answer, end.result) {
        (Some(_), _) => None,
        (None, ActionResult::Succeeded) => {
            Some("the dry run did not say what it would do; see the log".to_owned())
        }
        (None, ActionResult::Cancelled) => Some("it was stopped".to_owned()),
        (None, _) => Some(end.summary.join("; ")),
    };
    if let Some(why) = why {
        model.preview = None;
        model.view.notice = Some(format!(
            "no preview of {machine}: {why}. The update is as before"
        ));
        return;
    }
    let open = model.confirm.is_none();
    match model.preview.as_mut().filter(|p| p.machine == machine) {
        Some(p) => {
            p.answer = answer;
            p.open = open;
        }
        None => {
            model.view.notice = Some(format!(
                "the preview of {machine} was dropped: the fleet or the machine changed meanwhile"
            ));
        }
    }
}

/// `q` in the preview. The answer stays, and Tab in the next dialog shows it again.
pub(super) fn close(model: &mut Model) -> Command<Effect, Event> {
    if let Some(p) = model.preview.as_mut() {
        p.open = false;
    }
    render()
}

/// What the view shows of it.
pub(super) fn view(model: &Model) -> Option<PreviewView> {
    let p = model
        .preview
        .as_ref()
        .filter(|p| p.open && current(model, p))?;
    Some(PreviewView {
        machine: p.machine.clone(),
        system: format!("{} {}", &p.path.hash()[..8], p.path.name()),
        lines: p.answer.as_ref()?.lines(),
    })
}
