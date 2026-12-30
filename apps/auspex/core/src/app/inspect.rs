//! The config inspector (`i`): which machine's tree is open and which node is being evaluated.
//!
//! The tree's rules are [`auspex_domain::inspect`]'s. One request is out at a time, so the
//! evaluator is one `nix repl` answering in order. Like the journal view the request is not in
//! `outstanding`: it holds nothing unsettled and the global deadline does not concern it. It takes
//! no fleet lock, so it works while an action runs. It is one of the views of one machine, with
//! `J`, `H` and `v`: at most one is open, and what drops one (a refresh, another machine, an
//! update of its machine ending, quit) drops it.

use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::compare::Compare;
use auspex_domain::inspect::files::What;
use auspex_domain::inspect::{Answer, Tree};
use crux_core::Command;
use crux_core::render::render;

use super::{Event, Model, access};
use crate::effects::{CancelRequest, Effect, InspectOp, InspectRequest, RequestId};
use crate::view::InspectorView;

/// What the operator does in the inspector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectEvent {
    /// `i`: opens it on the selected machine.
    Open,
    /// Esc: leaves, ending the evaluator.
    Close,
    /// The cursor, this many rows down (negative is up).
    Move(isize),
    First,
    Last,
    /// Enter: opens the node.
    Expand,
    /// Left: closes it, or goes to its parent.
    Collapse,
    /// `r`: evaluates it again.
    Again,
    /// `p`: opens the panel saying where the node's value was set. While it is open `r`, `v`
    /// and `x` are its own.
    Origin,
    /// Closes that panel.
    CloseOrigin,
    /// `f`: the files of the machine, or from the panel those of its definitions. While they
    /// are shown the moves, Enter, `r`, `p` and the filter are theirs.
    Files,
    /// One step back in the files view.
    Back,
    /// `a` there: nixpkgs' modules too.
    Nixpkgs,
    /// `v`: shows or hides a secret-looking value.
    Reveal,
    /// `c`: the option under the cursor across the machines of the list, this one the
    /// reference. While that is shown the moves, `r`, `v`, `x` and Back are its own.
    Compare,
    /// `D` in the comparison: the machine under the cursor as deployed beside the checkout, and
    /// again to go back.
    Deployed,
    /// `/`: the text to filter names by.
    Filter(String),
    /// Stops waiting for the node being evaluated.
    GiveUp,
    /// [`InspectRequest`] answered. Built by the core.
    Answered {
        id: RequestId,
        answer: Answer,
    },
}

/// The open inspector.
#[derive(Debug)]
pub(super) struct Open {
    /// Names the evaluator, so one that is being ended is not confused with a new one.
    session: u64,
    flake: String,
    machine: String,
    class: auspex_domain::fleet::MachineClass,
    source: Option<String>,
    /// Whether any answer has come: until then the flake is being loaded.
    answered: bool,
    tree: Tree,
    pending: Option<RequestId>,
    /// The comparison, over the rest of the view while it is open.
    compare: Option<Box<Compare>>,
    /// `D`, over the comparison while it is open.
    deployed: Option<Box<Compare>>,
    /// The request out of whichever of the two is on top. The tree asks nothing while it is open.
    comparing: Option<RequestId>,
}

impl Open {
    /// The comparison on screen.
    fn shown(&self) -> Option<&Compare> {
        self.deployed.as_deref().or(self.compare.as_deref())
    }

    fn shown_mut(&mut self) -> Option<&mut Compare> {
        self.deployed.as_deref_mut().or(self.compare.as_deref_mut())
    }
}

/// Closes the view when it shows `machine`, which is about to be probed again.
pub(super) fn close_for(model: &mut Model, machine: &str) -> Vec<Command<Effect, Event>> {
    match &model.inspect {
        Some(open) if open.machine == machine => close_commands(model),
        _ => Vec::new(),
    }
}

/// Closes the view when the selection is no longer the machine it shows.
pub(super) fn follow_selection(model: &mut Model) -> Vec<Command<Effect, Event>> {
    if model.inspect.is_none() {
        return Vec::new();
    }
    let names = model.names();
    let now = model
        .view
        .index(&names)
        .map(|i| model.rows[i].machine.name.as_str());
    match &model.inspect {
        Some(open) if now != Some(open.machine.as_str()) => close_commands(model),
        _ => Vec::new(),
    }
}

pub(super) fn event(model: &mut Model, event: InspectEvent) -> Command<Effect, Event> {
    let mut commands = Vec::new();
    match event {
        InspectEvent::Open => commands.extend(open(model)),
        InspectEvent::Close => commands.extend(close_commands(model)),
        InspectEvent::Compare => compare(model),
        InspectEvent::Answered { id, answer }
            if model
                .inspect
                .as_ref()
                .is_some_and(|o| o.comparing == Some(id)) =>
        {
            if let Some(open) = model.inspect.as_mut() {
                open.comparing = None;
                if let Some(compare) = open.shown_mut() {
                    compare.answered(answer.node, answer.loaded.as_ref());
                }
            }
        }
        InspectEvent::Answered { id, answer } => {
            let Some(open) = model.inspect.as_mut().filter(|o| o.pending == Some(id)) else {
                return Command::done();
            };
            open.pending = None;
            open.answered = true;
            if answer.source.is_some() {
                open.source.clone_from(&answer.source);
            }
            open.tree.receive(answer);
        }
        InspectEvent::Deployed => deployed(model),
        InspectEvent::Back if model.inspect.as_ref().is_some_and(|o| o.deployed.is_some()) => {
            deployed(model);
        }
        other if model.inspect.as_ref().is_some_and(|o| o.compare.is_some()) => {
            if let Some(open) = &mut model.inspect {
                let close = other == InspectEvent::Back;
                let Some(compare) = open.shown_mut() else {
                    return Command::done();
                };
                match other {
                    InspectEvent::Move(by) => compare.move_by(by),
                    InspectEvent::First => compare.move_by(isize::MIN),
                    InspectEvent::Last => compare.move_by(isize::MAX),
                    InspectEvent::Again => compare.again(),
                    InspectEvent::Reveal => compare.toggle_reveal(),
                    InspectEvent::GiveUp => compare.skip(),
                    _ => {}
                }
                if close {
                    open.compare = None;
                }
            }
        }
        other => {
            if let Some(open) = &mut model.inspect {
                let tree = &mut open.tree;
                match other {
                    InspectEvent::Move(by) => tree.move_by(by),
                    InspectEvent::First => tree.first(),
                    InspectEvent::Last => tree.last(),
                    InspectEvent::Expand if tree.in_files() => tree.choose(),
                    InspectEvent::Expand => tree.open(),
                    InspectEvent::Files => tree.open_files(),
                    InspectEvent::Back => tree.back(),
                    InspectEvent::Nixpkgs => tree.toggle_nixpkgs(),
                    InspectEvent::Collapse => tree.close(),
                    InspectEvent::Origin => tree.open_panel(),
                    InspectEvent::CloseOrigin => tree.close_panel(),
                    InspectEvent::Again if tree.has_panel() => tree.panel_again(),
                    InspectEvent::Again if tree.in_files() => tree.files_again(),
                    InspectEvent::Again => tree.again(),
                    InspectEvent::Reveal if tree.has_panel() => tree.panel_reveal(),
                    InspectEvent::Reveal if tree.in_files() => {}
                    InspectEvent::Reveal => tree.reveal(),
                    InspectEvent::Filter(text) => tree.set_filter(&text),
                    InspectEvent::GiveUp => tree.give_up(),
                    InspectEvent::Open
                    | InspectEvent::Close
                    | InspectEvent::Compare
                    | InspectEvent::Deployed
                    | InspectEvent::Answered { .. } => {}
                }
            }
        }
    }
    commands.extend(abandoned(model));
    commands.extend(left(model));
    commands.extend(ask(model));
    commands.push(render());
    Command::all(commands)
}

fn open(model: &mut Model) -> Vec<Command<Effect, Event>> {
    if model.inspect.is_some() {
        return Vec::new();
    }
    let names = model.names();
    let Some(index) = model.view.index(&names) else {
        return Vec::new();
    };
    let Some(flake) = model.config.as_ref().map(|c| c.flake.clone()) else {
        return Vec::new();
    };
    let machine = &model.rows[index].machine;
    let (machine, class) = (machine.name.clone(), machine.class);
    let commands = model.close_views();
    let session = model.next_id;
    model.next_id += 1;
    model.inspect = Some(Open {
        session,
        flake,
        machine,
        class,
        source: None,
        answered: false,
        tree: Tree::new("config"),
        pending: None,
        compare: None,
        deployed: None,
        comparing: None,
    });
    commands
}

/// `c`: compares what is under the cursor across the list's machines, the one shown first.
fn compare(model: &mut Model) {
    let Some(open) = model.inspect.as_mut() else {
        return;
    };
    if open.compare.is_some() {
        return;
    }
    let Some(path) = open.tree.subject() else {
        return;
    };
    let mut machines: Vec<_> = model
        .rows
        .iter()
        .map(|r| (r.machine.name.clone(), r.machine.class))
        .collect();
    machines.sort_by_key(|(name, _)| *name != open.machine);
    open.compare = Some(Box::new(Compare::new(path, machines)));
}

/// `D`: from the comparison to the machine under its cursor, deployed against pending, and back.
/// What was being asked for the view left is cancelled ([`left`]), and asked again on return.
fn deployed(model: &mut Model) {
    let Some(open) = model.inspect.as_mut() else {
        return;
    };
    if open.deployed.take().is_none() {
        let Some(compare) = &mut open.compare else {
            return;
        };
        let Some((machine, class)) = compare.cursor_machine() else {
            return;
        };
        let (machine, path) = (machine.to_owned(), compare.path().clone());
        compare.pause();
        let commit = match model.rows.iter().find(|r| r.machine.name == machine) {
            _ if class == MachineClass::Darwin => {
                Err("nix-darwin machines are not supported".to_owned())
            }
            Some(row) => access::deployed_commit(row.probe.as_ref()),
            None => Err("the machine is not in the inventory".to_owned()),
        };
        open.deployed = Some(Box::new(Compare::deployed(path, machine, class, commit)));
    }
}

/// The comparison's request for an answer it no longer waits for is cancelled.
fn left(model: &mut Model) -> Option<Command<Effect, Event>> {
    let open = model
        .inspect
        .as_mut()
        .filter(|o| !o.shown().is_some_and(Compare::busy))?;
    let id = open.comparing.take()?;
    Some(Command::notify_shell(CancelRequest { id }).into())
}

/// Asks for the next node the tree wants, when none is out.
fn ask(model: &mut Model) -> Option<Command<Effect, Event>> {
    let open = model.inspect.as_mut()?;
    if let Some(compare) = open.shown_mut() {
        let asked = compare.next_request()?;
        let id = RequestId(model.next_id);
        model.next_id += 1;
        open.comparing = Some(id);
        let request = InspectRequest {
            id,
            session: open.session,
            op: InspectOp::Compare {
                flake: open.flake.clone(),
                machine: asked.machine,
                class: asked.class,
                path: asked.path,
                reveal: asked.reveal,
                at: asked.at,
                look: asked.look,
            },
        };
        return Some(
            Command::request_from_shell(request)
                .then_send(move |answer| Event::Inspect(InspectEvent::Answered { id, answer })),
        );
    }
    let (path, reveal) = open.tree.next_request()?;
    let id = RequestId(model.next_id);
    model.next_id += 1;
    open.pending = Some(id);
    let (flake, machine, class) = (open.flake.clone(), open.machine.clone(), open.class);
    let op = match open.tree.what() {
        What::Node => InspectOp::Eval {
            flake,
            machine,
            class,
            path,
            reveal,
        },
        What::Origin => InspectOp::Origin {
            flake,
            machine,
            class,
            path,
            reveal,
        },
        what => InspectOp::Files {
            flake,
            machine,
            class,
            what: what.clone(),
            path,
            reveal,
        },
    };
    Some(
        Command::request_from_shell(InspectRequest {
            id,
            session: open.session,
            op,
        })
        .then_send(move |answer| Event::Inspect(InspectEvent::Answered { id, answer })),
    )
}

/// The request out for a node the tree no longer waits for is cancelled.
fn abandoned(model: &mut Model) -> Option<Command<Effect, Event>> {
    let open = model.inspect.as_mut().filter(|o| !o.tree.busy())?;
    let id = open.pending.take()?;
    Some(Command::notify_shell(CancelRequest { id }).into())
}

/// Closes the view: what is being evaluated is cancelled and the evaluator ended.
pub(super) fn close_commands(model: &mut Model) -> Vec<Command<Effect, Event>> {
    let Some(open) = model.inspect.take() else {
        return Vec::new();
    };
    let mut commands: Vec<Command<Effect, Event>> = Vec::new();
    if let Some(id) = open.comparing {
        commands.push(Command::notify_shell(CancelRequest { id }).into());
    }
    if let Some(id) = open.pending {
        commands.push(Command::notify_shell(CancelRequest { id }).into());
    }
    let id = RequestId(model.next_id);
    model.next_id += 1;
    commands.push(
        Command::notify_shell(InspectRequest {
            id,
            session: open.session,
            op: InspectOp::Close,
        })
        .into(),
    );
    commands
}

/// The view as a shell draws it.
pub(super) fn view(model: &Model) -> Option<InspectorView> {
    let open = model.inspect.as_ref()?;
    Some(InspectorView {
        machine: open.machine.clone(),
        attribute: format!("{}.{}.config", open.class.flake_output(), open.machine),
        source: open.source.clone(),
        tree: open.tree.rows(),
        panel: open.tree.panel(),
        files: open.tree.files(),
        compare: open.shown().map(Compare::view),
        selected: open.tree.selected(),
        filter: open.tree.filter().to_owned(),
        evaluating: open.tree.evaluating(),
        notice: open.tree.notice().map(str::to_owned),
        loading: !open.answered,
    })
}
