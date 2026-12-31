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
use super::{Event, Model, act, history, roll};
use crate::effects::{
    ActionEnd, ActionKind, ActionResult, Effect, Generation, PreflightAnswer, RequestId,
};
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
    /// The answer came behind a question and has not been said or shown.
    unseen: bool,
}

/// Why nothing that switches `machine`, and no new preview of it, may start yet.
pub(super) fn held(model: &Model, machine: &str) -> Option<String> {
    model.holds.get(machine).map(|(_, until)| {
        format!(
            "a preview's dry run may still hold the switch lock of {machine}: wait until {until}"
        )
    })
}

/// The shell's time is over.
pub(super) fn released(model: &mut Model, machine: &str, id: RequestId) -> Command<Effect, Event> {
    if model
        .holds
        .get(machine)
        .is_some_and(|(held, _)| *held == id)
    {
        model.holds.remove(machine);
    }
    render()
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
    if let Some(why) = held(model, machine) {
        return model.notice(why);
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
        p.unseen = false;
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
pub(super) fn explanation(model: &Model, machine: &str) -> Vec<String> {
    let build_host = model
        .rows
        .iter()
        .find(|r| r.machine.name == machine)
        .and_then(|r| r.machine.build_host.as_deref());
    // Only what the inventory says: the machine's own configuration can name a host too.
    let elsewhere = match build_host {
        Some("localhost") => None,
        None | Some("") => Some(
            "the inventory names no deploy.buildHost, so clan may build this elsewhere; the \
             preview builds it here, and the update will use this build."
                .to_owned(),
        ),
        Some(host) => Some(format!(
            "clan would build this on {}; the preview builds it here, and the update will use \
             this build.",
            sanitize_line(host)
        )),
    };
    let mut lines = vec![
        format!(
            "it builds the pending system here, copies it to {machine}, and runs that system's \
             switch-to-configuration dry-activate there as root."
        ),
        format!(
            "no switch, no profile, no boot entry. But on {machine} the users script resets \
             the modes of /root and /home, and sops-nix leaves the new secrets decrypted in \
             /run/secrets.d (and removes /run/secrets if it is no link)."
        ),
        format!(
            "stopping it leaves the copy; a started dry run may go on, holding the switch \
             lock, for up to {} s.",
            REMOTE_LIMIT_SECONDS + 10
        ),
    ];
    lines.extend(elsewhere);
    lines.extend(missing(model, machine));
    lines
}

/// An update generates a missing var before it builds, which can change the system.
fn missing(model: &Model, machine: &str) -> Option<String> {
    model.missing_vars.contains(machine).then(|| {
        format!(
            "a var of {machine} is missing: the update generates it first, and may build \
             another system than this one."
        )
    })
}

/// `u` in the preview: the previewed machine is selected, and asked about as `u` asks.
pub(super) fn update(model: &mut Model, machine: String) -> Command<Effect, Event> {
    if let Some(p) = model.preview.as_mut() {
        p.open = false;
    }
    if !model.rows.iter().any(|r| r.machine.name == machine) {
        return model.notice(format!(
            "{machine} cannot be selected any more: nothing is updated"
        ));
    }
    if super::listing::hides(model, &machine) {
        return model.notice(format!(
            "{machine} is hidden by the filter: nothing is updated"
        ));
    }
    let mut commands = Vec::new();
    if model.view.selected.as_deref() != Some(machine.as_str()) {
        commands = model.close_views();
        model.view.selected = Some(machine);
    }
    commands.push(act::request(model, ActionKind::Update));
    Command::all(commands)
}

/// Says that an answer is there once no question is in front of it.
pub(super) fn announce(model: &mut Model) {
    if model.confirm.is_some() || model.view.notice.is_some() {
        return;
    }
    if let Some(p) = model.preview.as_mut().filter(|p| p.unseen) {
        p.unseen = false;
        model.view.notice = Some(format!(
            "the preview of {} is ready: u, then Tab",
            p.machine
        ));
    }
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
    // The dry run runs as root: a freeze that came while the question was open stops it too.
    if let Some(why) = model.freeze.refusal(machine, "previewing") {
        return Err(why);
    }
    if let Some(why) = held(model, machine) {
        return Err(why);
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
        unseen: false,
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
pub(super) fn ended(model: &mut Model, machine: &str, id: RequestId, end: &ActionEnd) {
    if let Some(until) = &end.switch_lock {
        model.holds.insert(machine.to_owned(), (id, until.clone()));
    }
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
        let after = end.switch_lock.as_ref().map_or_else(
            || "The update is as before".to_owned(),
            |until| {
                format!(
                    "The dry run may still hold its switch lock: u, U, X and a new preview of \
                     {machine} wait until {until}"
                )
            },
        );
        model.view.notice = Some(format!("no preview of {machine}: {why}. {after}"));
        return;
    }
    let open = model.confirm.is_none();
    match model.preview.as_mut().filter(|p| p.machine == machine) {
        Some(p) => {
            p.answer = answer;
            p.open = open;
            p.unseen = !open;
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

/// The guards a public event cannot reach, because [`reap`] has forgotten the preview or another
/// question has taken the dialog's place before it: held on their own.
#[cfg(test)]
mod tests {
    use auspex_domain::eval::EvalOutcome;

    use super::*;

    fn preview(path: &str, before: Option<StorePath>) -> Preview {
        Preview {
            machine: "luna".to_owned(),
            path: StorePath::new(path).unwrap(),
            before,
            generation: Generation::default(),
            answer: None,
            open: false,
            unseen: false,
        }
    }

    const PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-luna";
    const OLD: &str = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-nixos-system-old";

    #[test]
    fn no_preview_outside_act_mode() {
        let path = StorePath::new(PATH).unwrap();
        assert_eq!(
            still(&Model::default(), "luna", &path),
            Err("act mode is off".to_owned())
        );
    }

    #[test]
    fn no_preview_while_an_update_of_all_runs() {
        let mut model = Model {
            act: true,
            ..Model::default()
        };
        model.roll = Some(roll::Roll::running_for_test());
        let path = StorePath::new(PATH).unwrap();
        assert_eq!(
            still(&model, "luna", &path),
            Err("an update of all machines is running".to_owned())
        );
    }

    /// One machine, evaluated to [`PATH`] and running [`OLD`].
    fn model() -> Model {
        let machine = auspex_domain::fleet::parse_inventory(
            r#"{"luna": {"deploy": {"targetHost": "root@192.168.1.11"}}}"#,
        )
        .unwrap()
        .remove(0);
        let target = auspex_domain::fleet::resolve_target(&machine, None);
        let probe = auspex_domain::observe::parse_probe(
            &format!(
                "auspex_probe=1\nprobe=nixos\ncurrent_system={OLD}\nsystem_state=running\n\
                 failed_units=[]\nauspex_end=1\n"
            ),
            "",
            auspex_domain::observe::ProbeExit::Code(0),
        );
        let eval = EvalOutcome::Success(auspex_domain::eval::EvalSuccess {
            attr: "luna".to_owned(),
            attr_path: vec!["luna".to_owned()],
            drv_path: StorePath::new(format!("{PATH}.drv")).unwrap(),
            out_path: StorePath::new(PATH).unwrap(),
            system: Some("x86_64-linux".to_owned()),
        });
        Model {
            act: true,
            rows: vec![super::super::Row::new(machine, target, probe, eval)],
            ..Model::default()
        }
    }

    #[test]
    fn an_answer_is_current_only_for_the_pending_and_the_running_system_it_was_of() {
        let model = model();
        let running = Some(StorePath::new(OLD).unwrap());
        assert!(current(&model, &preview(PATH, running.clone())));
        assert!(!current(&model, &preview(PATH, None)), "it runs another");
        assert!(
            !current(&model, &preview(OLD, running)),
            "another is pending"
        );
    }

    #[test]
    fn a_machine_without_a_usable_target_has_no_preview() {
        let mut model = model();
        model.config = Some(crate::Config {
            local_system: "x86_64-linux".to_owned(),
            ..crate::Config::default()
        });
        let clean = PreflightAnswer {
            tree: Ok(auspex_domain::preflight::TreeState {
                changed_files: 0,
                upstream: auspex_domain::preflight::Upstream::None,
                head: None,
                edits: auspex_domain::preflight::Edits::None,
            }),
            closure: Ok(Vec::new()),
            present: None,
        };
        assert_eq!(why_not(&model, "luna", &clean), None);
        let row = &mut model.rows[0];
        row.target = auspex_domain::fleet::resolve_target(&row.machine, Some("root@bad host"));
        assert_eq!(
            why_not(&model, "luna", &clean),
            Some("it has no usable ssh target".to_owned())
        );
    }

    #[test]
    fn tab_does_not_show_a_stored_preview_of_another_pending_system() {
        let mut model = model();
        let mut stale = preview(OLD, None);
        stale.answer = Some(DryRun::default());
        model.preview = Some(stale);
        model.ask(Confirm::Update {
            machine: "luna".to_owned(),
            to: String::new(),
            path: PATH.to_owned(),
            answer: Box::new(PreflightAnswer {
                tree: Err("not read".to_owned()),
                closure: Ok(Vec::new()),
                present: None,
            }),
            review: auspex_domain::preflight::Preflight::default(),
            typed: None,
            access: Vec::new(),
            early: false,
        });
        let _ = asked(&mut model);
        assert!(!model.preview.as_ref().is_some_and(|p| p.open));
    }
}
