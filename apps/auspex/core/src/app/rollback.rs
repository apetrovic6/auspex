//! Making an older generation current (`B`), and the offer of it after an update that went wrong.
//!
//! **A rollback is an action like `u`**: act mode, the machine's name typed, the freeze file read
//! again, the fleet's lock, one action at a time, the action log, a notification. It is asked
//! about from a generation the history view lists (the cursor) or from an offer, and what is
//! confirmed is that generation's number **and** store path, and what the machine ran when the
//! question was drawn: the shell's script checks all three on the machine before it changes
//! anything. Nothing here evaluates or builds, and the fleet's code stays as it is.
//!
//! **The dialog is bound to the profile too.** After a switch that failed the profile and the
//! running system differ; both are shown and both must still be so.
//!
//! **The offer never acts.** After an update that succeeded, or failed with the machine on the new
//! system, the shell watches the machine for `timeouts.settle` ([`WatchRequest`]). New failed
//! units, or no answer, put one line on screen; the key opens the same question. The generation
//! it names is the one that ran before the update, by its store path, and none otherwise.

use std::fmt::Write as _;

use auspex_domain::fleet::{MachineClass, shared_ips};
use auspex_domain::history::{Generations, SystemGeneration, utc};
use auspex_domain::observe::{ProbeOutcome, StorePath};
use auspex_domain::preflight::{Addresses, Preflight, address_rules};
use crux_core::Command;
use crux_core::render::render;

use super::act::{self, ACT_MODE_OFF, Confirm, REFRESH_RUNNING, Typed};
use super::{Event, Model};
use crate::effects::{
    BaselineRequest, CancelRequest, Chosen, Effect, GenerationsAnswer, GenerationsRequest,
    RequestId, WatchAnswer, WatchRequest,
};
use crate::view::{GenerationsState, OfferTrouble, OfferView, OfferedGeneration};

/// The question about a rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) chosen: Chosen,
    /// What the last probe said the machine ran when the question was drawn. The list the
    /// question is made from is read later than the probe, so the two may differ; what must not
    /// happen is that a newer probe says something else after it.
    probed: Option<StorePath>,
    /// What the dialog says about it, one line each.
    pub(super) lines: Vec<String>,
}

/// What the operator confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Asked {
    pub(super) machine: String,
    pub(super) plan: Box<Plan>,
    /// The warnings the dialog showed.
    pub(super) warnings: Vec<String>,
}

/// What a watch of one machine has found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Trouble {
    Units(Vec<String>),
    Unreachable,
    Unconfirmed,
    NotLooked,
}

/// What a machine ran and had failed as the checks of a `u` of it started.
#[derive(Debug, Clone)]
pub(super) struct Baseline {
    id: RequestId,
    machine: String,
    read: Option<(Option<StorePath>, Option<Vec<String>>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Looked {
    /// Not asked.
    No,
    Asked(RequestId),
    Read(Generations),
    Failed,
}

/// One machine watched after an update.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about one update, not states of one thing"
)]
pub(super) struct Offer {
    watch: Option<RequestId>,
    /// What the update was to deploy.
    expect: StorePath,
    /// The update failed, so it may never have reached the machine.
    failed: bool,
    /// The machine has been seen running `expect`.
    reached: bool,
    /// What it ran before the update.
    before: Option<StorePath>,
    /// What had failed before the update, when that was known.
    baseline: Option<Vec<String>>,
    /// `before` and `baseline` may be old.
    stale: bool,
    trouble: Option<Trouble>,
    generations: Looked,
    /// The watch has reached the machine since the row's last probe was compared, so that probe
    /// says less than the watch did.
    seen_since_probe: bool,
}

impl Offer {
    /// What a machine that does not answer is in.
    const fn gone(&self) -> Trouble {
        if self.reached || !self.failed {
            Trouble::Unreachable
        } else {
            Trouble::Unconfirmed
        }
    }
}

/// Everything about an update that the watch of it needs.
#[derive(Debug, Clone)]
pub(super) struct Updated {
    pub(super) machine: String,
    pub(super) expect: StorePath,
    pub(super) before: Option<StorePath>,
    pub(super) baseline: Option<Vec<String>>,
    pub(super) failed: bool,
    pub(super) stale: bool,
}

/// Asks what the machine the checks are about runs, for [`ran_before`].
pub(super) fn baseline(model: &mut Model) -> Vec<Command<Effect, Event>> {
    model.baseline = None;
    let Some(Confirm::Checking { machine, .. }) = &model.confirm else {
        return Vec::new();
    };
    let machine = machine.clone();
    let Some(row) = model.rows.iter().find(|r| r.machine.name == machine) else {
        return Vec::new();
    };
    let (Ok(target), class) = (&row.target, row.machine.class) else {
        return Vec::new();
    };
    let target = target.target.clone();
    let id = model.fresh_id();
    model.baseline = Some(Baseline {
        id,
        machine: machine.clone(),
        read: None,
    });
    vec![
        Command::request_from_shell(BaselineRequest {
            id,
            machine,
            class,
            target,
        })
        .then_send(move |outcome| Event::BaselineAnswered { id, outcome }),
    ]
}

pub(super) fn baseline_answered(
    model: &mut Model,
    id: RequestId,
    outcome: Option<ProbeOutcome>,
) -> Command<Effect, Event> {
    if let Some(baseline) = model.baseline.as_mut().filter(|b| b.id == id)
        && let Some(ProbeOutcome::Observed(o)) = outcome
    {
        baseline.read = Some((o.current_system, o.failed_units));
    }
    Command::done()
}

/// What `name` ran and had failed before the update that starts now, and whether that may be
/// old: from the read made with the checks, else from the last probe.
///
/// The read is not marked old however long the question stayed open: the core has no clock, and
/// a timer for this alone is not worth one. A deploy from elsewhere in that time makes the offer
/// name the generation before it, which the dialog shows with its date.
pub(super) fn ran_before(
    model: &mut Model,
    name: &str,
) -> (Option<StorePath>, Option<Vec<String>>, bool) {
    match model.baseline.take() {
        Some(Baseline {
            machine,
            read: Some((current, units)),
            ..
        }) if machine == name => (current, units, false),
        _ => (
            super::history::running(model, name),
            failed_units(model, name),
            true,
        ),
    }
}

/// The units `name`'s last probe says have failed, when it said.
pub(super) fn failed_units(model: &Model, name: &str) -> Option<Vec<String>> {
    let row = model.rows.iter().find(|r| r.machine.name == name)?;
    match &row.probe {
        Some(ProbeOutcome::Observed(observed)) => observed.failed_units.clone(),
        _ => None,
    }
}

/// An update of one machine is over: watches it.
pub(super) fn watch(model: &mut Model, updated: Updated) -> Vec<Command<Effect, Event>> {
    let Updated {
        machine,
        expect,
        before,
        baseline,
        failed,
        stale,
    } = updated;
    let mut commands = forget(model, &machine);
    let seconds = model.config.as_ref().map_or(0, |c| c.watch_seconds);
    let Some(row) = model.rows.iter().find(|r| r.machine.name == machine) else {
        return commands;
    };
    let (Ok(target), class) = (&row.target, row.machine.class) else {
        return commands;
    };
    if seconds == 0 {
        return commands;
    }
    let target = target.target.clone();
    let id = model.fresh_id();
    model.offers.insert(
        machine.clone(),
        Offer {
            watch: Some(id),
            expect: expect.clone(),
            failed,
            reached: !failed,
            before,
            baseline: baseline.clone(),
            stale,
            trouble: None,
            generations: Looked::No,
            seen_since_probe: false,
        },
    );
    commands.push(
        Command::stream_from_shell(WatchRequest {
            id,
            machine,
            class,
            target,
            expect,
            only_if_deployed: failed,
            baseline,
            timeout_seconds: seconds,
            // Few probes: four looks in the time.
            poll_seconds: (seconds / 4).max(1),
        })
        .then_send(move |answer| Event::Watched { id, answer }),
    );
    commands
}

/// Drops `machine`'s offer and what it waits for.
pub(super) fn forget(model: &mut Model, machine: &str) -> Vec<Command<Effect, Event>> {
    let Some(offer) = model.offers.remove(machine) else {
        return Vec::new();
    };
    cancels(&offer)
}

fn cancels(offer: &Offer) -> Vec<Command<Effect, Event>> {
    let looking = match offer.generations {
        Looked::Asked(id) => Some(id),
        _ => None,
    };
    offer
        .watch
        .into_iter()
        .chain(looking)
        .map(|id| Command::notify_shell(CancelRequest { id }).into())
        .collect()
}

/// Drops every offer: quitting.
pub(super) fn forget_all(model: &mut Model) -> Vec<Command<Effect, Event>> {
    std::mem::take(&mut model.offers)
        .values()
        .flat_map(cancels)
        .collect()
}

/// The machine whose offer the keys act on: the selected one's, else the first with a line on
/// screen. Never one the filter hides.
fn shown(model: &Model) -> Option<String> {
    let names = model.names();
    let selected = model
        .view
        .index(&names)
        .and_then(|i| names.get(i))
        .map(|n| (*n).to_owned());
    selected
        .iter()
        .chain(model.offers.keys())
        .find(|name| {
            !super::listing::hides(model, name)
                && model.offers.get(*name).is_some_and(|o| o.trouble.is_some())
        })
        .cloned()
}

/// `Esc`: drops the one offer the keys act on. The others, and the watches that have found
/// nothing, stay.
pub(super) fn dismiss(model: &mut Model) -> Vec<Command<Effect, Event>> {
    shown(model).map_or_else(Vec::new, |name| forget(model, &name))
}

/// `name` was probed: its offer is compared with what the probe says, as a watch's answer is.
pub(super) fn probed(model: &mut Model, name: &str) -> Vec<Command<Effect, Event>> {
    let Some(row) = model.rows.iter().find(|r| r.machine.name == name) else {
        return Vec::new();
    };
    let darwin = row.machine.class == MachineClass::Darwin;
    let o = match &row.probe {
        Some(ProbeOutcome::Observed(o)) => o,
        // No answer is what the offer is there for, whoever asked.
        Some(ProbeOutcome::Unreachable { .. }) => {
            if let Some(offer) = model.offers.get_mut(name) {
                offer.seen_since_probe = false;
                offer.trouble = Some(offer.gone());
            }
            return Vec::new();
        }
        _ => return Vec::new(),
    };
    let (current, failed_now) = (o.current_system.clone(), o.failed_units.clone());
    let Some(offer) = model.offers.get_mut(name) else {
        return Vec::new();
    };
    offer.seen_since_probe = false;
    if current.as_ref() == Some(&offer.expect) {
        offer.reached = true;
    }
    let now = match failed_now {
        Some(units) => units,
        None if darwin => Vec::new(),
        None => return Vec::new(),
    };
    let new: Vec<String> = now
        .into_iter()
        .filter(|u| offer.baseline.as_ref().is_none_or(|b| !b.contains(u)))
        .collect();
    // A failed update that never reached it: whatever has failed is not the update's.
    let ours = offer.reached || !offer.failed;
    if new.is_empty() || !ours {
        offer.trouble = None;
        if offer.watch.is_none() {
            return forget(model, name);
        }
        return Vec::new();
    }
    offer.trouble = Some(Trouble::Units(new));
    look_once(model, name)
}

/// The number of the generation that ran before is asked for once, when there is something to
/// offer and a machine to ask.
fn look_once(model: &mut Model, name: &str) -> Vec<Command<Effect, Event>> {
    let wanted = model.offers.get(name).is_some_and(|o| {
        matches!(o.trouble, Some(Trouble::Units(_)))
            && o.before.is_some()
            && o.generations == Looked::No
    });
    if wanted {
        look(model, name)
    } else {
        Vec::new()
    }
}

/// The shell's word about a watched machine.
pub(super) fn watched(
    model: &mut Model,
    id: RequestId,
    answer: WatchAnswer,
) -> Command<Effect, Event> {
    let Some(name) = model
        .offers
        .iter()
        .find(|(_, o)| o.watch == Some(id))
        .map(|(name, _)| name.clone())
    else {
        return Command::done();
    };
    // A watch that could not look leaves the last probe as the latest word.
    let silent = model.rows.iter().any(|r| {
        r.machine.name == name && matches!(r.probe, Some(ProbeOutcome::Unreachable { .. }))
    });
    let Some(offer) = model.offers.get_mut(&name) else {
        return Command::done();
    };
    if !matches!(answer, WatchAnswer::NotLooked | WatchAnswer::Over) {
        offer.seen_since_probe = true;
    }
    match answer {
        WatchAnswer::Well => {
            offer.reached = true;
            offer.trouble = None;
        }
        WatchAnswer::Unreachable => offer.trouble = Some(Trouble::Unreachable),
        WatchAnswer::Unconfirmed => offer.trouble = Some(Trouble::Unconfirmed),
        // What was found before stands: not looking is not news about it.
        WatchAnswer::NotLooked => {
            if silent && !offer.seen_since_probe {
                offer.trouble = Some(offer.gone());
            } else {
                offer.trouble.get_or_insert(Trouble::NotLooked);
            }
        }
        WatchAnswer::Failed { units } => {
            offer.reached = true;
            offer.trouble = Some(Trouble::Units(units));
        }
        WatchAnswer::NotDeployed => {
            let mut commands = forget(model, &name);
            commands.push(render());
            return Command::all(commands);
        }
        WatchAnswer::Over => {
            offer.watch = None;
            if offer.trouble.is_none() {
                model.offers.remove(&name);
            }
            return render();
        }
    }
    let mut commands = look_once(model, &name);
    commands.push(render());
    Command::all(commands)
}

/// Asks for `name`'s generations, for an offer.
fn look(model: &mut Model, name: &str) -> Vec<Command<Effect, Event>> {
    let Some(target) = model
        .rows
        .iter()
        .find(|r| r.machine.name == name)
        .and_then(|r| r.target.as_ref().ok())
        .map(|t| t.target.clone())
    else {
        return Vec::new();
    };
    let id = model.fresh_id();
    let generation = model.generation;
    if let Some(offer) = model.offers.get_mut(name) {
        offer.generations = Looked::Asked(id);
    }
    vec![
        Command::request_from_shell(GenerationsRequest {
            id,
            generation,
            machine: name.to_owned(),
            target,
            timeout_seconds: super::history::GENERATIONS_TIMEOUT_SECONDS,
        })
        .then_send(move |answer| Event::OfferGenerations { id, answer }),
    ]
}

pub(super) fn offer_generations(
    model: &mut Model,
    id: RequestId,
    answer: GenerationsAnswer,
) -> Command<Effect, Event> {
    let Some(offer) = model
        .offers
        .values_mut()
        .find(|o| o.generations == Looked::Asked(id))
    else {
        return Command::done();
    };
    offer.generations = answer.map_or(Looked::Failed, Looked::Read);
    render()
}

/// The listed generation that holds `before` and is not what runs: the newest such.
fn that_ran(generations: &Generations, before: &StorePath) -> Option<u64> {
    generations
        .list
        .iter()
        .find(|g| {
            g.present
                && g.store.as_ref() == Some(before)
                && generations.current.as_ref() != Some(before)
        })
        .map(|g| g.number)
}

fn offered(offer: &Offer) -> OfferedGeneration {
    let Some(before) = &offer.before else {
        return OfferedGeneration::Unknown;
    };
    match &offer.generations {
        Looked::No | Looked::Asked(_) => OfferedGeneration::Looking,
        Looked::Failed => OfferedGeneration::Unknown,
        Looked::Read(g) => {
            that_ran(g, before).map_or(OfferedGeneration::Unknown, OfferedGeneration::Number)
        }
    }
}

/// The offers as a shell draws them.
pub(super) fn views(model: &Model) -> Vec<OfferView> {
    model
        .offers
        .iter()
        .filter_map(|(name, offer)| {
            let darwin = model
                .rows
                .iter()
                .any(|r| r.machine.name == *name && r.machine.class == MachineClass::Darwin);
            let trouble = match offer.trouble.as_ref()? {
                Trouble::Unreachable => OfferTrouble::Unreachable,
                Trouble::Unconfirmed => OfferTrouble::Unconfirmed,
                Trouble::NotLooked => OfferTrouble::NotLooked,
                Trouble::Units(units) => OfferTrouble::Units {
                    count: units.len(),
                    baseline_known: offer.baseline.is_some(),
                    generation: offered(offer),
                    stale: offer.stale,
                },
            };
            Some(OfferView {
                machine: name.clone(),
                darwin,
                trouble,
                watching: offer.watch.is_some(),
            })
        })
        .collect()
}

/// Why nothing of `machine` can be rolled back, whatever the generation.
fn check(model: &Model, machine: &str) -> Result<(), String> {
    let row = act::known_row(model, machine)?;
    if let Some(why) = model.freeze.refusal(machine, "rolling back") {
        return Err(why);
    }
    // A cancelled preview's dry run may hold the switch lock on the machine still.
    if let Some(why) = super::preview::held(model, machine) {
        return Err(why);
    }
    match &row.target {
        Ok(_) => Ok(()),
        Err(why) => Err(format!(
            "{machine} has no usable ssh target ({why}): not rolling it back"
        )),
    }
}

fn kernel_line(model: &Model, machine: &str, to: &SystemGeneration) -> Option<String> {
    let row = model.rows.iter().find(|r| r.machine.name == machine)?;
    let Some(ProbeOutcome::Observed(o)) = &row.probe else {
        return None;
    };
    let (Some(kernel), Some(initrd), Some(booted_kernel), Some(booted_initrd)) =
        (&to.kernel, &to.initrd, &o.booted_kernel, &o.booted_initrd)
    else {
        return None;
    };
    Some(
        if kernel == booted_kernel && initrd == booted_initrd {
            "kernel: the one it booted, no reboot needed for it"
        } else {
            "kernel: differs from the booted one, a reboot is needed to run it"
        }
        .to_owned(),
    )
}

fn described(generation: &SystemGeneration) -> String {
    let mut out = format!("generation {}", generation.number);
    if let Some(made) = generation.made {
        let _ = write!(out, ", {}", utc(made));
    }
    if let Some(version) = &generation.version {
        let _ = write!(out, ", {version}");
    }
    match &generation.revision {
        Some(revision) => {
            let short: String = revision.chars().take(9).collect();
            let _ = write!(out, ", commit {short}");
        }
        None => out.push_str(", commit unknown"),
    }
    out
}

/// The question about generation `number` of `generations`, or why there is none to ask.
fn plan(
    model: &Model,
    machine: &str,
    generations: &Generations,
    number: u64,
) -> Result<Plan, String> {
    check(model, machine)?;
    let row = act::known_row(model, machine)?;
    if row.machine.class == MachineClass::Darwin {
        let host = row
            .target
            .as_ref()
            .map(|t| t.target.to_string())
            .unwrap_or_default();
        return Err(format!(
            "{machine} is a Mac: auspex cannot roll one back. By hand, on it: sudo darwin-rebuild \
             --switch-generation {number} ({host})"
        ));
    }
    let to = generations
        .list
        .iter()
        .find(|g| g.number == number)
        .ok_or_else(|| format!("generation {number} is not listed"))?;
    let store = to
        .store
        .clone()
        .ok_or_else(|| format!("generation {number} names no store path"))?;
    if !to.present {
        return Err(format!(
            "the system of generation {number} is gone from the store"
        ));
    }
    let current = generations
        .current
        .clone()
        .ok_or_else(|| format!("what {machine} runs is not known: not rolling it back"))?;
    let at = generations
        .profile
        .and_then(|n| generations.list.iter().find(|g| g.number == n))
        .and_then(|g| Some((g, g.store.clone()?)));
    let Some((profile, profile_store)) = at else {
        return Err(format!(
            "where the system profile of {machine} points is not known (or is older than the \
             generations listed): not rolling it back"
        ));
    };
    // The running system is chosen to put back a profile that a failed switch left elsewhere.
    if store == current && profile_store == current {
        return Err(format!(
            "generation {number} is what {machine} runs already"
        ));
    }
    // Of the generations that hold what runs, the profile's when it is one of them.
    let holds = |g: &&SystemGeneration| g.store.as_ref() == Some(&current);
    let from = generations
        .list
        .iter()
        .filter(holds)
        .find(|g| Some(g.number) == generations.profile)
        .or_else(|| generations.list.iter().find(holds));
    let from = from.map_or_else(
        || format!("the running system {current}, in no listed generation"),
        described,
    );
    let mut lines = vec![
        format!("from: {from}"),
        format!("to:   {}", described(to)),
        format!("      {store}"),
        "the fleet's code stays as it is: the next update deploys it again".to_owned(),
        // The update's lockout check compares what is deployed with what is pending, neither of
        // which is this generation.
        "ssh access of that generation is not compared".to_owned(),
    ];
    if profile_store != current {
        lines.push(format!(
            "the system profile is at {}, which is not what runs",
            described(profile)
        ));
        // A deploy sets the profile before it switches.
        let running = generations
            .list
            .iter()
            .filter(holds)
            .map(|g| g.number)
            .max();
        if running.is_none_or(|n| profile.number > n) {
            lines.push("a deploy may be under way".to_owned());
        }
    }
    lines.extend(kernel_line(model, machine, to));
    Ok(Plan {
        chosen: Chosen {
            number,
            store,
            shown: current,
            profile: profile.number,
            profile_store,
        },
        lines,
        probed: super::history::running(model, machine),
    })
}

/// The address rules `u` and `X` have, and what to read before typing the name.
pub(super) fn review(model: &Model, machine: &str) -> Preflight {
    let known = |name: &str| model.addresses.get(name).is_some_and(|a| !a.is_empty());
    let shared = shared_ips(&model.addresses);
    let others_unknown = model
        .rows
        .iter()
        .filter(|r| r.machine.name != machine && r.target.is_ok() && !known(&r.machine.name))
        .count();
    let mut review = address_rules(
        machine,
        Addresses {
            own_known: known(machine),
            shared: &shared,
            others_unknown,
            resolving: act::resolving(model),
            resolution_timed_out: act::resolution_timed_out(model),
        },
        "a rollback",
    );
    if act::is_node(model, machine) {
        review.warnings.push(format!(
            "{machine} is a Kubernetes node: nothing is cordoned or drained here"
        ));
    }
    let row = model.rows.iter().find(|r| r.machine.name == machine);
    if matches!(
        row.and_then(|r| r.probe.as_ref()),
        Some(ProbeOutcome::Unreachable { .. } | ProbeOutcome::Failed { .. })
    ) {
        review.warnings.push(format!(
            "{machine} did not answer the last probe: the rollback may not reach it"
        ));
    }
    review.typed_confirmation = true;
    review
}

/// What stands in the way of asking for any action, said as for `u`.
fn busy(model: &Model) -> Option<String> {
    if !model.act {
        return Some(ACT_MODE_OFF.to_owned());
    }
    act::busy(model)
}

/// The rollback key. With the history view open, the generation under its cursor; otherwise the
/// generation an offer names, the selected machine's offer first. It only asks.
pub(super) fn press(model: &mut Model) -> Command<Effect, Event> {
    model.view.notice = None;
    if let Some(why) = busy(model) {
        return model.notice(why);
    }
    if let Some((machine, generations, cursor)) = model.history.as_ref().and_then(|open| {
        let view = open.view();
        match &view.generations {
            GenerationsState::Read(g) => Some((view.machine.clone(), g.clone(), view.cursor)),
            _ => None,
        }
    }) {
        let Some(number) = generations.list.get(cursor).map(|g| g.number) else {
            return model.notice("there is no generation to roll back to");
        };
        return open(model, machine, &generations, number);
    }
    if model.history.is_some() {
        return model.notice("the generations are not read yet");
    }
    offer_pressed(model)
}

fn offer_pressed(model: &mut Model) -> Command<Effect, Event> {
    let found = shown(model).and_then(|name| {
        let offer = model.offers.get(&name)?.clone();
        Some((name, offer))
    });
    let Some((machine, offer)) = found else {
        return model.notice("to roll back, choose a generation in the history view");
    };
    match offer.trouble {
        Some(Trouble::Unreachable | Trouble::Unconfirmed) => {
            return model.notice(format!(
                "{machine} does not answer: it cannot be rolled back over ssh"
            ));
        }
        Some(Trouble::NotLooked) => {
            return model.notice(format!(
                "{machine} was not looked at: refresh, or see its history view"
            ));
        }
        _ => {}
    }
    match (offered(&offer), &offer.generations) {
        (OfferedGeneration::Number(number), Looked::Read(generations)) => {
            open(model, machine, generations, number)
        }
        _ => model.notice(format!(
            "no generation to offer for {machine}: see them in its history view"
        )),
    }
}

/// Opens the question.
fn open(
    model: &mut Model,
    machine: String,
    generations: &Generations,
    number: u64,
) -> Command<Effect, Event> {
    if let Some(why) = not_yet(model, &machine) {
        return model.notice(why);
    }
    let plan = match plan(model, &machine, generations, number) {
        Ok(plan) => plan,
        Err(why) => return model.notice(why),
    };
    let review = review(model, &machine);
    let typed = review.refusals.is_empty().then(Typed::default);
    let mut commands = act::drop_confirm(model);
    model.ask(Confirm::Rollback {
        machine,
        plan: Box::new(plan),
        review,
        typed,
    });
    commands.push(render());
    Command::all(commands)
}

/// [`act::not_yet`], in a rollback's words.
fn not_yet(model: &Model, machine: &str) -> Option<String> {
    act::not_yet(model, machine)
        .map(|why| why.replace("an update needs ssh", "a rollback needs ssh"))
}

/// Everything that must still hold for what was confirmed.
pub(super) fn still(model: &Model, asked: &Asked) -> Result<(), String> {
    let machine = &asked.machine;
    check(model, machine)?;
    if model.refresh_running(machine) {
        return Err(REFRESH_RUNNING.to_owned());
    }
    if let Some(why) = not_yet(model, machine) {
        return Err(why);
    }
    if super::history::running(model, machine) != asked.plan.probed {
        let row = model.rows.iter().find(|r| r.machine.name == *machine);
        if matches!(
            row.and_then(|r| r.probe.as_ref()),
            Some(ProbeOutcome::Unreachable { .. } | ProbeOutcome::Failed { .. })
        ) {
            return Err(format!(
                "{machine} did not answer a probe made since the dialog: not rolling it back"
            ));
        }
        return Err(format!(
            "{machine} runs something else than the dialog showed: not rolling it back"
        ));
    }
    let refusals = review(model, machine).refusals;
    if refusals.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "not rolling {machine} back: {}",
            refusals.join("; ")
        ))
    }
}

/// The generation the dialog was drawn for, as the request takes it.
pub(super) fn chosen(asked: &Asked) -> Chosen {
    asked.plan.chosen.clone()
}

/// The history view's cursor: `by` rows down, or up when negative, staying in the list.
pub(super) fn cursor(model: &mut Model, by: i64) -> Command<Effect, Event> {
    model.view.notice = None;
    if let Some(open) = model.history.as_mut() {
        open.move_cursor(by);
    }
    render()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No way through the events leads here today; the read is still only its own machine's.
    #[test]
    fn a_read_of_another_machine_is_not_what_ran() {
        let mut model = Model::default();
        let read = |model: &mut Model| {
            model.baseline = Some(Baseline {
                id: RequestId(1),
                machine: "luna".to_owned(),
                read: Some((None, Some(vec!["a.service".to_owned()]))),
            });
        };
        read(&mut model);
        assert_eq!(ran_before(&mut model, "mars"), (None, None, true));
        read(&mut model);
        assert_eq!(
            ran_before(&mut model, "luna"),
            (None, Some(vec!["a.service".to_owned()]), false)
        );
    }

    /// No way through the events leads here today: a preview cannot start over an open
    /// rollback dialog. The `y` still asks again.
    #[test]
    fn a_preview_that_may_hold_the_lock_refuses_at_the_yes_too() {
        let mut model = Model {
            act: true,
            ..Model::default()
        };
        let machine = auspex_domain::fleet::parse_inventory(
            r#"{"luna": {"deploy": {"targetHost": "root@192.168.1.11"}}}"#,
        )
        .unwrap()
        .remove(0);
        let target = auspex_domain::fleet::resolve_target(&machine, None);
        let probe = auspex_domain::observe::parse_probe(
            "auspex_probe=1\nprobe=nixos\nauspex_end=1\n",
            "",
            auspex_domain::observe::ProbeExit::Code(0),
        );
        let eval = auspex_domain::eval::EvalOutcome::Error(auspex_domain::eval::EvalFailure {
            attr: "luna".to_owned(),
            attr_path: vec!["luna".to_owned()],
            error_tail: vec!["not evaluated".to_owned()],
        });
        model.rows = vec![super::super::Row::new(machine, target, probe, eval)];
        model
            .holds
            .insert("luna".to_owned(), (RequestId(1), "12:00".to_owned()));
        let why = check(&model, "luna").unwrap_err();
        assert!(why.ends_with("wait until 12:00"), "{why}");
    }
}
