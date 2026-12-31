//! One option across machines (`c`): which machine is asked next, and what is said of each
//! beside the first, the reference.
//!
//! Each machine is evaluated by itself and answers with its value written in one canonical form,
//! so `equal` is two texts that are the same. `equal` and `differs` are said only of two whole
//! values. A value behind a secret-looking name is not asked for, and nothing is said of
//! whether it matches, until the operator asks with `v`.
//!
//! The canonical form is JSON: a set is `{"s": [[name, value], ..]}` with the names in order, a
//! list `{"l": [..]}`, a derivation `{"d": outPath}`, a path `{"p": text}`, and a string,
//! number, bool or null is itself. No name of the configuration is a key of an object: nix
//! writes a set with an `outPath` or a `__toString` as that alone.
//!
//! `D` is the same comparison of one machine with itself: the flake at the commit it runs, the
//! reference, beside the checkout. The checkout is looked at before both sides and after them,
//! and a change between says nothing of either. Each side has its own source in the store: a
//! value that is alike only with that replaced may name other content, so is not known.

use std::fmt;

use serde_json::Value as Json;

use super::{HIDDEN_ERROR, Loaded, Path, Value, secret_path, show_path, shown_name};
use crate::behind::DeployedCommit;
use crate::fleet::MachineClass;
use crate::text::sanitize_line;

/// How many machines one run asks. `r` goes on with the next.
pub const RUN_LIMIT: usize = 32;
/// The longest canonical text that is compared.
pub const TEXT_CAP: usize = 64 * 1024;
/// The most a row's short value holds.
const SHORT_CHARS: usize = 300;
/// The most lines the value under the cursor gets.
const DETAIL_LINES: usize = 100;

/// What one machine's evaluator found at the path.
#[derive(Clone, PartialEq, Eq)]
pub enum Compared {
    /// The whole value, canonical. `secret` when its path or a name in it looks secret, which
    /// it does only when it was asked to be shown.
    Value {
        text: String,
        /// The text with the flake's own store source replaced, when it names it.
        rootless: Option<String>,
        secret: bool,
    },
    /// Secret, and not asked for.
    Hidden,
    /// Declared, and nix says it has no value: no definition and no default.
    NotSet,
    /// No option of this name, and nothing in the configuration there.
    NoOption,
    /// The option is there; what was asked for inside its value is not.
    NotThere,
    /// A group of options, not one.
    Group,
    /// No value: `D` looked at the checkout.
    Looked,
}

impl fmt::Debug for Compared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Value { .. } => "Value(..)",
            Self::Hidden => "Hidden",
            Self::NotSet => "NotSet",
            Self::NoOption => "NoOption",
            Self::NotThere => "NotThere",
            Self::Group => "Group",
            Self::Looked => "Looked",
        })
    }
}

#[derive(Clone)]
enum State {
    Waiting,
    Done(Compared),
    Failed(String),
}

#[derive(Clone)]
struct Machine {
    name: String,
    class: MachineClass,
    state: State,
    /// Whether that was found with `v` on.
    with_v: bool,
}

/// What a row says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Reference,
    Equal,
    Differs,
    NotSet,
    NoOption,
    NotThere,
    NotKnown,
    Hidden,
    Waiting,
    Evaluating,
    NotAsked,
}

impl Verdict {
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::Equal => "equal",
            Self::Differs => "differs",
            Self::NotSet => "not set",
            Self::NoOption => "no such option",
            Self::NotThere => "not there",
            Self::NotKnown => "not known",
            Self::Hidden => "hidden",
            Self::Waiting => "waiting",
            Self::Evaluating => "evaluating",
            Self::NotAsked => "not asked",
        }
    }
}

/// One machine as a shell draws it. Every text is already safe for a terminal.
#[derive(Clone, PartialEq, Eq)]
pub struct CompareRow {
    pub machine: String,
    pub verdict: Verdict,
    /// The value on one line, or why there is none.
    pub value: String,
}

impl fmt::Debug for CompareRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CompareRow({}, {:?})", self.machine, self.verdict)
    }
}

/// The view as a shell draws it.
#[derive(Clone, PartialEq, Eq)]
pub struct CompareView {
    /// The option compared.
    pub title: String,
    /// `3 of 11`.
    pub progress: String,
    /// Said above the rows.
    pub note: Option<String>,
    pub rows: Vec<CompareRow>,
    pub cursor: usize,
    /// The cursor's value in full, a line each.
    pub detail: Vec<String>,
    /// The machine being evaluated.
    pub evaluating: Option<String>,
    /// Of `D`: the rows are the deployed and the pending side of one machine.
    pub deployed: bool,
}

impl fmt::Debug for CompareView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CompareView({}, {})", self.title, self.progress)
    }
}

/// The question for one machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub machine: String,
    pub class: MachineClass,
    pub path: Path,
    /// Whether what looks secret may be sent.
    pub reveal: bool,
    /// The commit the machine runs, for the deployed side and the first look.
    pub at: Option<DeployedCommit>,
    /// Only which state the checkout is in is asked.
    pub look: bool,
}

/// Where `D`'s first look and the two sides are.
const DEPLOYED: usize = 0;
const PENDING: usize = 1;
/// The looks at the checkout, as what is being asked.
const FIRST_LOOK: usize = usize::MAX - 1;
const LAST_LOOK: usize = usize::MAX;

/// The checkout's state at a look; `None` when nix could not say.
#[derive(Clone)]
struct Look(Option<String>);

/// What `D` adds to a run of two.
#[derive(Clone)]
struct Deployment {
    machine: String,
    /// `None` only of a refusal, where nothing is asked.
    commit: Option<DeployedCommit>,
    /// The first look: `None` until it answered.
    before: Option<Look>,
    /// The state the pending side saw.
    seen: Option<String>,
    looked_after: bool,
    /// Why nothing can be compared.
    refused: Option<String>,
    /// A look or the pending side gave no state, so nothing says whether the checkout changed.
    unknown: bool,
}

/// One run.
#[derive(Clone)]
pub struct Compare {
    path: Path,
    /// The first is the reference.
    machines: Vec<Machine>,
    cursor: usize,
    current: Option<usize>,
    /// Machines from here on are not asked.
    limit: usize,
    reveal: bool,
    /// The flake the first answer saw.
    fingerprint: Option<String>,
    /// A later answer saw another, or nix could not say which it saw.
    changed: bool,
    /// What was asked about turned out to be a group of options.
    group: bool,
    deployment: Option<Deployment>,
}

impl fmt::Debug for Compare {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Compare({} machines)", self.machines.len())
    }
}

impl Compare {
    /// A run over `machines`, the reference first.
    #[must_use]
    pub fn new(path: Path, machines: Vec<(String, MachineClass)>) -> Self {
        Self {
            path,
            machines: machines
                .into_iter()
                .map(|(name, class)| Machine {
                    name,
                    class,
                    state: State::Waiting,
                    with_v: false,
                })
                .collect(),
            cursor: 0,
            current: None,
            limit: RUN_LIMIT,
            reveal: false,
            fingerprint: None,
            changed: false,
            group: false,
            deployment: None,
        }
    }

    /// `D`: `machine` at `commit` beside the checkout, or why that cannot be.
    #[must_use]
    pub fn deployed(
        path: Path,
        machine: String,
        class: MachineClass,
        commit: Result<DeployedCommit, String>,
    ) -> Self {
        let (commit, refused) = match commit {
            Ok(commit) => (Some(commit), None),
            Err(why) => (None, Some(why)),
        };
        let mut new = Self::new(
            path,
            vec![
                ("deployed".to_owned(), class),
                ("pending".to_owned(), class),
            ],
        );
        new.deployment = Some(Deployment {
            machine,
            commit,
            before: None,
            seen: None,
            looked_after: false,
            refused,
            unknown: false,
        });
        new
    }

    /// The machine under the cursor.
    #[must_use]
    pub fn cursor_machine(&self) -> Option<(&str, MachineClass)> {
        self.machines
            .get(self.cursor)
            .map(|m| (m.name.as_str(), m.class))
    }

    #[must_use]
    pub const fn path(&self) -> &Path {
        &self.path
    }

    /// Leaves what is being asked, to be asked again.
    pub const fn pause(&mut self) {
        self.current = None;
    }

    /// The next machine to ask. `None` while one is out or none is left.
    pub fn next_request(&mut self) -> Option<Ask> {
        if self.current.is_some() || self.group {
            return None;
        }
        let waiting = self
            .machines
            .iter()
            .take(self.limit)
            .position(|m| matches!(m.state, State::Waiting));
        let Some(deployment) = &self.deployment else {
            let at = waiting?;
            self.current = Some(at);
            let machine = &self.machines[at];
            return Some(Ask {
                machine: machine.name.clone(),
                class: machine.class,
                path: self.path.clone(),
                reveal: self.reveal,
                at: None,
                look: false,
            });
        };
        if deployment.refused.is_some() || self.changed {
            return None;
        }
        let (at, commit, look) = if deployment.before.is_none() {
            (FIRST_LOOK, deployment.commit.clone(), true)
        } else if let Some(at) = waiting {
            let commit = deployment.commit.clone().filter(|_| at == DEPLOYED);
            (at, commit, false)
        } else if !deployment.looked_after && matches!(self.machines[PENDING].state, State::Done(_))
        {
            (LAST_LOOK, None, true)
        } else {
            return None;
        };
        self.current = Some(at);
        Some(Ask {
            machine: deployment.machine.clone(),
            class: self.machines[DEPLOYED].class,
            path: self.path.clone(),
            reveal: self.reveal,
            at: commit,
            look,
        })
    }

    /// What the evaluator found for the machine [`Self::next_request`] named.
    pub fn answered(&mut self, result: Result<Value, String>, loaded: Option<&Loaded>) {
        let Some(at) = self.current.take() else {
            return;
        };
        if let Some(deployment) = &mut self.deployment {
            let print = loaded.and_then(|l| l.fingerprint.clone());
            match at {
                FIRST_LOOK => {
                    match result {
                        Ok(_) => deployment.before = Some(Look(print)),
                        Err(why) => deployment.refused = Some(sanitize_line(&why)),
                    }
                    return;
                }
                LAST_LOOK => {
                    deployment.looked_after = true;
                    deployment.unknown = deployment.before.as_ref().is_none_or(|b| b.0.is_none())
                        || deployment.seen.is_none()
                        || print.is_none();
                    let same = deployment.before.as_ref().is_some_and(|before| {
                        before.0.is_some() && before.0 == deployment.seen && before.0 == print
                    });
                    self.changed = !same;
                    return;
                }
                PENDING => deployment.seen = print,
                _ => {}
            }
        } else if let Some(loaded) = loaded {
            match (&self.fingerprint, &loaded.fingerprint) {
                (None, Some(now)) => self.fingerprint = Some(now.clone()),
                (Some(before), Some(now)) if before == now => {}
                _ => self.changed = true,
            }
        }
        let kept_back = secret_path(&self.path) && !self.reveal;
        self.machines[at].with_v = self.reveal;
        self.machines[at].state = match result {
            Ok(Value::Compared(found)) => match *found {
                // Never kept when it was not asked for.
                Compared::Value { secret, .. } if (secret || kept_back) && !self.reveal => {
                    State::Done(Compared::Hidden)
                }
                // A group where the reference has one is nothing to compare: the run stops.
                // Elsewhere it is that machine's own affair.
                Compared::Group => {
                    self.group |= at == 0;
                    State::Done(Compared::Group)
                }
                found => State::Done(found),
            },
            Ok(_) => State::Failed("the evaluator's answer was not understood".to_owned()),
            Err(_) if kept_back => State::Failed(HIDDEN_ERROR.to_owned()),
            Err(why) => State::Failed(
                why.lines()
                    .map(sanitize_line)
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        };
    }

    /// Whether a machine is being evaluated.
    #[must_use]
    pub const fn busy(&self) -> bool {
        self.current.is_some()
    }

    /// `x`: leaves the machine being evaluated, not known.
    pub fn skip(&mut self) {
        let Some(at) = self.current.take() else {
            return;
        };
        match (at, &mut self.deployment) {
            (FIRST_LOOK, Some(deployment)) => {
                deployment.refused = Some("skipped".to_owned());
            }
            // Without it nothing says the checkout stayed as it was.
            (LAST_LOOK, Some(deployment)) => {
                deployment.looked_after = true;
                deployment.unknown = true;
                self.changed = true;
            }
            _ => {
                if let Some(machine) = self.machines.get_mut(at) {
                    machine.state = State::Failed("skipped".to_owned());
                    machine.with_v = false;
                }
            }
        }
    }

    /// `r`: the machines not asked yet, or when there are none, all of them again.
    pub fn again(&mut self) {
        if let Some(deployment) = &mut self.deployment {
            // What the first look refused may have been mended; what the probe says has not.
            if deployment.commit.is_some() {
                deployment.refused = None;
            }
            deployment.before = None;
            deployment.seen = None;
            deployment.looked_after = false;
        }
        let asked_all = self
            .machines
            .iter()
            .take(self.limit)
            .all(|m| !matches!(m.state, State::Waiting));
        if asked_all
            && self.deployment.is_none()
            && self.limit < self.machines.len()
            && !self.changed
            && !self.group
        {
            self.limit += RUN_LIMIT;
            return;
        }
        self.current = None;
        for m in &mut self.machines {
            m.state = State::Waiting;
        }
        self.limit = RUN_LIMIT;
        // A new run: `v` is asked for again.
        self.reveal = false;
        self.fingerprint = None;
        self.changed = false;
        self.group = false;
    }

    /// Whether `v` would show anything.
    fn can_reveal(&self) -> bool {
        secret_path(&self.path)
            || self.machines.iter().any(|m| match &m.state {
                State::Done(Compared::Hidden) => true,
                State::Failed(why) => why == HIDDEN_ERROR,
                _ => false,
            })
    }

    /// `v`: asks again with secret values sent, or forgets them.
    pub fn toggle_reveal(&mut self) {
        // After a change of the checkout nothing more of `D` is asked, until `r`.
        let stopped = self.deployment.is_some() && self.changed;
        if !self.reveal && (stopped || !self.can_reveal()) {
            return;
        }
        // The one out was asked the other way.
        self.current = None;
        if self.reveal {
            self.reveal = false;
            for m in &mut self.machines {
                match &m.state {
                    State::Done(Compared::Value { secret: true, .. }) => {
                        m.state = State::Done(Compared::Hidden);
                    }
                    // Any error that came with `v` may quote what `v` asked for.
                    State::Failed(_) if m.with_v => {
                        m.state = State::Failed(HIDDEN_ERROR.to_owned());
                    }
                    _ => {}
                }
            }
        } else {
            self.reveal = true;
            // What is read again is looked after again.
            if let Some(deployment) = &mut self.deployment {
                deployment.looked_after = false;
            }
            for m in &mut self.machines {
                match &m.state {
                    State::Done(Compared::Hidden) => m.state = State::Waiting,
                    State::Failed(why) if why == HIDDEN_ERROR => m.state = State::Waiting,
                    _ => {}
                }
            }
        }
    }

    pub fn move_by(&mut self, by: isize) {
        self.cursor = self
            .cursor
            .saturating_add_signed(by)
            .min(self.machines.len().saturating_sub(1));
    }

    /// What is said of machine `at`, and why when it is not known.
    fn verdict(&self, at: usize) -> (Verdict, Option<&str>) {
        let machine = &self.machines[at];
        if self.current == Some(at) {
            return (Verdict::Evaluating, None);
        }
        let unsettled = self.deployment.as_ref().is_some_and(|d| {
            !d.looked_after
                && matches!(
                    self.machines[PENDING].state,
                    State::Done(_) | State::Waiting
                )
        });
        let found = match &machine.state {
            State::Waiting if at >= self.limit => return (Verdict::NotAsked, None),
            // A group where the deployed side is one: the run stopped, nothing is asked.
            State::Waiting if self.group && self.deployment.is_some() => {
                return (Verdict::NotAsked, None);
            }
            State::Waiting => return (Verdict::Waiting, None),
            _ if self.changed => {
                let why = match &self.deployment {
                    Some(d) if d.unknown => "the checkout's state is not known",
                    Some(_) => "the checkout changed during the run",
                    None => "the flake changed during the run",
                };
                return (Verdict::NotKnown, Some(why));
            }
            // Nothing is said of the pending side before the second look.
            State::Done(_) if at == PENDING && unsettled => return (Verdict::Waiting, None),
            State::Failed(why) => return (Verdict::NotKnown, Some(why)),
            State::Done(found) => found,
        };
        let verdict = match found {
            Compared::Hidden => Verdict::Hidden,
            Compared::NotSet => Verdict::NotSet,
            Compared::NoOption => Verdict::NoOption,
            Compared::NotThere => Verdict::NotThere,
            Compared::Group => {
                return (Verdict::NotKnown, Some("a group of options here"));
            }
            Compared::Looked => {
                return (
                    Verdict::NotKnown,
                    Some("the evaluator's answer was not understood"),
                );
            }
            Compared::Value { .. } if at == 0 => Verdict::Reference,
            Compared::Value { text, rootless, .. } => match &self.machines[0].state {
                State::Done(Compared::Value { text: first, .. }) if first == text => Verdict::Equal,
                State::Done(Compared::Value {
                    text: first,
                    rootless: firsts,
                    ..
                }) if firsts.as_ref().unwrap_or(first) == rootless.as_ref().unwrap_or(text) => {
                    return (
                        Verdict::NotKnown,
                        Some("same place in the source, maybe other content"),
                    );
                }
                State::Done(Compared::Value { .. } | Compared::NotSet) => Verdict::Differs,
                State::Done(Compared::Hidden) => Verdict::Hidden,
                State::Done(Compared::NoOption | Compared::NotThere) => {
                    let why = if self.deployment.is_some() {
                        "the deployed side has no such option"
                    } else {
                        "the reference has no such option"
                    };
                    return (Verdict::NotKnown, Some(why));
                }
                State::Done(Compared::Group | Compared::Looked) | State::Failed(_) => {
                    let why = if self.deployment.is_some() {
                        "the deployed side is not known"
                    } else {
                        "the reference is not known"
                    };
                    return (Verdict::NotKnown, Some(why));
                }
                State::Waiting => Verdict::Waiting,
            },
        };
        (verdict, None)
    }

    /// The value of machine `at` that may be drawn.
    fn value(&self, at: usize) -> Option<Json> {
        match &self.machines[at].state {
            State::Done(Compared::Value { text, .. }) if !self.changed => {
                serde_json::from_str(text).ok()
            }
            _ => None,
        }
    }

    /// What stands in the place of a value that was compared but is not shown: a set of some
    /// forty levels is deeper than what reads the text follows.
    fn unshown(&self, at: usize) -> Option<&'static str> {
        let held = matches!(self.machines[at].state, State::Done(Compared::Value { .. }));
        (held && !self.changed && self.value(at).is_none()).then_some("too deep to show")
    }

    #[must_use]
    pub fn view(&self) -> CompareView {
        let rows: Vec<CompareRow> = (0..self.machines.len())
            .map(|at| {
                let (verdict, why) = self.verdict(at);
                let value = match (self.value(at), why) {
                    (Some(v), _) => short(&v),
                    (None, Some(why)) => why.lines().next().unwrap_or_default().to_owned(),
                    (None, None) if verdict == Verdict::Hidden => "v shows it".to_owned(),
                    (None, None) => self.unshown(at).unwrap_or_default().to_owned(),
                };
                CompareRow {
                    machine: sanitize_line(&self.machines[at].name),
                    verdict,
                    value,
                }
            })
            .collect();
        let detail = match (self.value(self.cursor), rows.get(self.cursor)) {
            (Some(v), _) => {
                let mut lines = Vec::new();
                pretty(&v, 0, "", &mut lines);
                lines
            }
            (None, Some(_)) => self
                .verdict(self.cursor)
                .1
                .or_else(|| self.unshown(self.cursor))
                .map(|why| why.lines().map(str::to_owned).collect())
                .unwrap_or_default(),
            (None, None) => Vec::new(),
        };
        let answered = self
            .machines
            .iter()
            .filter(|m| !matches!(m.state, State::Waiting))
            .count();
        let left = self.machines.len().saturating_sub(self.limit);
        let note = if self.group && self.deployment.is_some() {
            Some("a group of options: open one, then c and D".to_owned())
        } else if self.group {
            Some("a group of options: open one, then c".to_owned())
        } else if self.changed {
            Some("the flake changed during the run: r runs it again".to_owned())
        } else if left > 0 {
            Some(format!("{left} more are not asked: r goes on"))
        } else {
            None
        };
        let view = CompareView {
            title: show_path("config", &self.path),
            progress: format!("{answered} of {}", self.machines.len()),
            note,
            rows,
            cursor: self.cursor,
            detail,
            evaluating: self
                .current
                .and_then(|at| self.machines.get(at))
                .map(|m| m.name.clone()),
            deployed: false,
        };
        match &self.deployment {
            Some(deployment) => self.deployed_view(deployment, view),
            None => view,
        }
    }

    /// The view of `D`: the title names the commit, and a refusal leaves no rows.
    fn deployed_view(&self, deployment: &Deployment, mut view: CompareView) -> CompareView {
        view.deployed = true;
        let machine = sanitize_line(&deployment.machine);
        let option = view.title;
        if let Some(why) = &deployment.refused {
            view.title = format!("{machine}: {option}");
            view.progress = String::new();
            view.note = Some("cannot compare".to_owned());
            view.rows = Vec::new();
            view.cursor = 0;
            view.detail = vec![why.clone()];
            return view;
        }
        let short = deployment
            .commit
            .as_ref()
            .and_then(|c| c.id().get(..8))
            .unwrap_or_default();
        view.title = format!("{machine} at {short}: {option}");
        view.evaluating = match self.current {
            Some(FIRST_LOOK) => Some("the checkout".to_owned()),
            Some(LAST_LOOK) => Some("the checkout again".to_owned()),
            _ => view.evaluating,
        };
        if self.changed {
            let what = if deployment.unknown {
                "the checkout's state is not known"
            } else {
                "the checkout changed during the run"
            };
            view.note = Some(format!("{what}: r runs it again"));
        }
        view
    }
}

/// A derivation's name, from its output path.
fn drv_name(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.split_once('-').map_or(base, |(_, name)| name)
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", sanitize_line(&s.replace('\n', "⏎")))
}

/// What holds no other values.
fn leaf(v: &Json) -> Option<String> {
    Some(match v {
        Json::String(s) => quoted(s),
        Json::Object(o) => {
            if let Some(Json::String(d)) = o.get("d") {
                format!("«derivation {}»", sanitize_line(drv_name(d)))
            } else if let Some(Json::String(p)) = o.get("p") {
                sanitize_line(p)
            } else {
                return None;
            }
        }
        Json::Array(_) => return None,
        other => other.to_string(),
    })
}

fn inner(v: &Json) -> (Vec<(Option<String>, &Json)>, &'static str, &'static str) {
    if let Some(set) = v.get("s").and_then(Json::as_array) {
        let items = set
            .iter()
            .filter_map(|pair| Some((shown_name(pair.get(0)?.as_str()?), pair.get(1)?)))
            .map(|(name, value)| (Some(name), value))
            .collect();
        return (items, "{", "}");
    }
    let items = v
        .get("l")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .map(|v| (None, v))
        .collect();
    (items, "[", "]")
}

/// The value on one line, cut.
fn short(v: &Json) -> String {
    fn write(v: &Json, out: &mut String) {
        if out.len() > SHORT_CHARS {
            return;
        }
        if let Some(leaf) = leaf(v) {
            out.push_str(&leaf);
            return;
        }
        let (items, open, close) = inner(v);
        out.push_str(open);
        for (name, item) in items {
            if out.len() > SHORT_CHARS {
                break;
            }
            out.push(' ');
            if let Some(name) = &name {
                out.push_str(name);
                out.push_str(" = ");
            }
            write(item, out);
            if name.is_some() {
                out.push(';');
            }
        }
        out.push(' ');
        out.push_str(close);
    }
    let mut out = String::new();
    write(v, &mut out);
    if out.chars().count() > SHORT_CHARS {
        out = out.chars().take(SHORT_CHARS - 1).collect();
        out.push('…');
    }
    out
}

/// The value in full, a line a leaf; a string keeps its lines, and a derivation shows its path.
fn pretty(v: &Json, depth: usize, head: &str, out: &mut Vec<String>) {
    if out.len() > DETAIL_LINES {
        return;
    }
    if out.len() == DETAIL_LINES {
        out.push("…".to_owned());
        return;
    }
    let pad = "  ".repeat(depth);
    if let Json::String(s) = v
        && s.contains('\n')
    {
        out.push(format!("{pad}{head}''"));
        for line in s.lines().take(DETAIL_LINES) {
            out.push(format!("{pad}  {}", sanitize_line(line)));
        }
        if out.len() > DETAIL_LINES || s.lines().count() > DETAIL_LINES {
            out.truncate(DETAIL_LINES);
            out.push("…".to_owned());
        }
        return;
    }
    if let Some(d) = v.get("d").and_then(Json::as_str) {
        out.push(format!("{pad}{head}{}", sanitize_line(d)));
        return;
    }
    if let Some(leaf) = leaf(v) {
        out.push(format!("{pad}{head}{leaf}"));
        return;
    }
    let (items, open, close) = inner(v);
    if items.is_empty() {
        out.push(format!("{pad}{head}{open} {close}"));
        return;
    }
    out.push(format!("{pad}{head}{open}"));
    for (name, item) in items {
        let head = name.map_or_else(String::new, |n| format!("{n} = "));
        pretty(item, depth + 1, &head, out);
    }
    if out.len() < DETAIL_LINES {
        out.push(format!("{pad}{close}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::Segment;

    fn attrs(path: &str) -> Path {
        path.split('.')
            .map(|s| Segment::Attr(s.to_owned()))
            .collect()
    }

    fn run(path: &str, n: usize) -> Compare {
        Compare::new(
            attrs(path),
            (0..n)
                .map(|i| (format!("m{i}"), MachineClass::Nixos))
                .collect(),
        )
    }

    fn value(text: &str) -> Compared {
        Compared::Value {
            text: text.to_owned(),
            rootless: None,
            secret: false,
        }
    }

    fn loaded(print: &str) -> Loaded {
        Loaded {
            repl: 1,
            fingerprint: Some(print.to_owned()),
        }
    }

    /// Answers the machine asked next.
    fn answer(c: &mut Compare, found: Result<Compared, &str>) {
        c.next_request().expect("a question");
        c.answered(
            found
                .map(|f| Value::Compared(Box::new(f)))
                .map_err(str::to_owned),
            Some(&loaded("a")),
        );
    }

    fn verdicts(c: &Compare) -> Vec<Verdict> {
        c.view().rows.iter().map(|r| r.verdict).collect()
    }

    /// What a second machine says beside a first.
    fn beside(first: Result<Compared, &str>, second: Result<Compared, &str>) -> Verdict {
        let mut c = run("a", 2);
        answer(&mut c, first);
        answer(&mut c, second);
        verdicts(&c)[1]
    }

    #[test]
    fn every_pair_of_answers() {
        use Verdict as V;
        let kinds: [Result<Compared, &str>; 7] = [
            Ok(value("1")),
            Ok(value("2")),
            Ok(Compared::NotSet),
            Ok(Compared::NoOption),
            Ok(Compared::NotThere),
            Ok(Compared::Hidden),
            Err("boom"),
        ];
        // The second machine's verdict, by the first's answer (row) and its own (column).
        let own = |second: usize| {
            [
                V::Equal,
                V::Differs,
                V::NotSet,
                V::NoOption,
                V::NotThere,
                V::Hidden,
                V::NotKnown,
            ][second]
        };
        for (f, first) in kinds.iter().enumerate() {
            for (s, second) in kinds.iter().enumerate() {
                let got = beside(first.clone(), second.clone());
                let expected = match (f, s) {
                    (_, 2..) => own(s),
                    (0 | 1, _) if f == s => V::Equal,
                    (0..=2, _) => V::Differs,
                    (5, _) => V::Hidden,
                    _ => V::NotKnown,
                };
                assert_eq!(got, expected, "{f} beside {s}");
            }
        }
    }

    #[test]
    fn nothing_is_said_of_a_value_before_the_reference_answers() {
        let mut c = run("a", 2);
        assert_eq!(c.next_request().unwrap().machine, "m0");
        assert!(c.next_request().is_none(), "one at a time");
        assert_eq!(verdicts(&c), [Verdict::Evaluating, Verdict::Waiting]);
        c.toggle_reveal();
        assert!(c.busy(), "v does nothing where nothing is hidden");
    }

    #[test]
    fn a_hidden_value_has_no_verdict_until_v() {
        let secret = |t: &str| Compared::Value {
            text: t.to_owned(),
            rootless: None,
            secret: true,
        };
        let mut c = run("users.password", 2);
        // Even a value that arrives unasked is not kept.
        answer(&mut c, Ok(value("\"HUNTER\"")));
        answer(&mut c, Err("error: HUNTER"));
        assert_eq!(verdicts(&c), [Verdict::Hidden, Verdict::NotKnown]);
        let shown = format!("{:?}{:?}", c.view().detail, c.view().rows[1].value);
        assert!(!shown.contains("HUNTER"), "{shown}");

        c.toggle_reveal();
        assert!(c.next_request().unwrap().reveal);
        c.answered(
            Ok(Value::Compared(Box::new(secret("\"HUNTER\"")))),
            Some(&loaded("a")),
        );
        answer(&mut c, Ok(secret("\"HUNTER\"")));
        assert_eq!(verdicts(&c), [Verdict::Reference, Verdict::Equal]);
        assert!(c.view().rows[0].value.contains("HUNTER"));

        c.toggle_reveal();
        assert_eq!(verdicts(&c), [Verdict::Hidden, Verdict::Hidden]);
        assert_eq!(c.view().detail, [""; 0]);
    }

    #[test]
    fn a_set_with_a_secret_name_is_hidden_and_v_shows_it() {
        let mut c = run("services.x", 2);
        answer(&mut c, Ok(Compared::Hidden));
        answer(&mut c, Ok(value("1")));
        assert_eq!(verdicts(&c), [Verdict::Hidden, Verdict::Hidden]);
        c.toggle_reveal();
        let again = c.next_request().unwrap();
        assert!(again.reveal && again.machine == "m0");
    }

    #[test]
    fn a_flake_that_changed_takes_every_verdict_back() {
        for print in [Some("b"), None] {
            let mut c = run("a", 3);
            answer(&mut c, Ok(value("1")));
            answer(&mut c, Ok(value("1")));
            c.next_request().unwrap();
            c.answered(
                Ok(Value::Compared(Box::new(Compared::NotSet))),
                Some(&Loaded {
                    repl: 2,
                    fingerprint: print.map(str::to_owned),
                }),
            );
            assert_eq!(verdicts(&c), [Verdict::NotKnown; 3]);
            assert!(c.view().detail.iter().any(|l| l.contains("changed")));
            assert_eq!(c.view().rows[0].value, "the flake changed during the run");
            c.again();
            assert_eq!(verdicts(&c), [Verdict::Waiting; 3]);
        }
    }

    #[test]
    fn a_run_asks_so_many_and_r_goes_on() {
        let mut c = run("a", RUN_LIMIT + 2);
        for _ in 0..RUN_LIMIT {
            answer(&mut c, Ok(value("1")));
        }
        assert!(c.next_request().is_none());
        assert_eq!(verdicts(&c)[RUN_LIMIT], Verdict::NotAsked);
        assert!(c.view().note.unwrap().contains("2 more"));
        c.again();
        assert_eq!(c.next_request().unwrap().machine, format!("m{RUN_LIMIT}"));
        assert_eq!(verdicts(&c)[1], Verdict::Equal, "what was found is kept");
    }

    #[test]
    fn x_skips_the_one_running_and_goes_on() {
        let mut c = run("a", 3);
        answer(&mut c, Ok(value("1")));
        c.next_request().unwrap();
        c.skip();
        assert!(!c.busy());
        assert_eq!(c.view().rows[1].value, "skipped");
        assert_eq!(c.next_request().unwrap().machine, "m2");
        c.again();
        assert!(!c.busy(), "a new run");
    }

    #[test]
    fn a_group_of_options_stops_the_run() {
        let mut c = run("services", 3);
        answer(&mut c, Ok(Compared::Group));
        assert!(c.next_request().is_none());
        assert!(c.view().note.unwrap().contains("open one"));
    }

    #[test]
    fn values_are_written_as_nix_would_and_made_safe() {
        let text = r#"{"s":[["a b",{"l":[1,true,null]}],["d",{"d":"/nix/store/abc-hello-1.0"}],["m","x\ny\u001b[2J"],["p",{"p":"/x/y"}]]}"#;
        let mut c = run("a", 1);
        answer(&mut c, Ok(value(text)));
        let view = c.view();
        let short = &view.rows[0].value;
        assert!(
            short.starts_with("{ \"a b\" = [ 1 true null ]; d = «derivation hello-1.0»;"),
            "{short}"
        );
        assert!(!short.contains('\u{1b}'), "{short:?}");
        let all = view.detail.join("\n");
        assert!(all.contains("/nix/store/abc-hello-1.0"), "{all}");
        assert!(all.contains("m = ''"), "{all}");
        assert!(!all.contains('\u{1b}'), "{all:?}");
    }

    #[test]
    fn debug_shows_no_value() {
        let mut c = run("a", 1);
        answer(&mut c, Ok(value("\"HUNTER\"")));
        let text = format!(
            "{c:?} {:?} {:?} {:?}",
            c.view(),
            c.view().rows,
            value("\"HUNTER\"")
        );
        assert!(!text.contains("HUNTER"), "{text}");
    }

    /// Answers the machine asked next with a value marked secret.
    fn secretly(c: &mut Compare, text: &str) {
        answer(
            c,
            Ok(Compared::Value {
                text: text.to_owned(),
                rootless: None,
                secret: true,
            }),
        );
    }

    #[test]
    fn a_derivation_of_another_path_differs_whatever_its_name() {
        let drv = |hash: &str| value(&format!(r#"{{"d":"/nix/store/{hash}-hello-1.0"}}"#));
        assert_eq!(beside(Ok(drv("aaa")), Ok(drv("bbb"))), Verdict::Differs);
    }

    #[test]
    fn a_secret_that_arrives_unasked_is_not_kept() {
        let mut c = run("services.x", 1);
        secretly(&mut c, "\"HUNTER\"");
        assert_eq!(verdicts(&c), [Verdict::Hidden]);
        assert_eq!(c.view().detail, [""; 0]);
    }

    #[test]
    fn v_off_keeps_an_error_found_before_v() {
        let mut c = run("services.x", 2);
        answer(&mut c, Err("error: boom"));
        answer(&mut c, Ok(Compared::Hidden));
        c.toggle_reveal();
        secretly(&mut c, "\"HUNTER\"");
        c.toggle_reveal();
        let view = c.view();
        assert_eq!(view.detail, ["error: boom"]);
        assert_eq!(view.rows[1].verdict, Verdict::Hidden);
    }

    #[test]
    fn a_value_too_deep_to_show_says_so() {
        let deep = format!("{}1{}", r#"{"s":[["a","#.repeat(60), "]]}".repeat(60));
        let mut c = run("a", 2);
        answer(&mut c, Ok(value(&deep)));
        answer(&mut c, Ok(value(&deep)));
        let view = c.view();
        assert_eq!(view.rows[1].verdict, Verdict::Equal);
        assert_eq!(view.rows[1].value, "too deep to show");
        assert_eq!(view.detail, ["too deep to show"]);
    }

    /// The machines' error came with `v`, from inside a set with no secret name of its own.
    #[test]
    fn v_off_leaves_no_error_that_came_with_v() {
        let mut c = run("services.x", 2);
        answer(&mut c, Err(HIDDEN_ERROR));
        answer(&mut c, Err(HIDDEN_ERROR));
        c.toggle_reveal();
        answer(&mut c, Err("error: HUNTER bare"));
        answer(&mut c, Err("error: HUNTER bare"));
        assert!(format!("{:?}", c.view().detail).contains("HUNTER"));
        let mut again = c.clone();
        for c in [&mut c, &mut again] {
            if c.reveal {
                c.toggle_reveal();
            }
            let view = c.view();
            let shown: Vec<_> = view.rows.iter().map(|r| r.value.clone()).collect();
            let all = format!("{shown:?} {:?}", view.detail);
            assert!(!all.contains("HUNTER"), "{all}");
            c.toggle_reveal();
            assert!(c.next_request().is_some(), "v asks again");
        }
    }

    #[test]
    fn r_hides_again_and_leaves_no_error_of_v() {
        let mut c = run("users.password", 2);
        answer(&mut c, Ok(Compared::Hidden));
        answer(&mut c, Ok(Compared::Hidden));
        c.toggle_reveal();
        secretly(&mut c, "\"HUNTER\"");
        answer(&mut c, Err("error: HUNTER"));
        c.again();
        let view = c.view();
        let all = format!("{:?}", view.detail);
        assert!(!all.contains("HUNTER"), "{all}");
        assert!(view.rows.iter().all(|r| !r.value.contains("HUNTER")));
        assert!(!c.next_request().unwrap().reveal);
    }

    #[test]
    fn r_after_a_changed_flake_runs_all_again() {
        let mut c = run("a", RUN_LIMIT + 2);
        answer(&mut c, Ok(value("1")));
        for _ in 1..RUN_LIMIT {
            c.next_request().unwrap();
            c.answered(
                Ok(Value::Compared(Box::new(value("1")))),
                Some(&loaded("b")),
            );
        }
        c.again();
        assert_eq!(c.next_request().unwrap().machine, "m0");
    }

    #[test]
    fn a_row_waits_while_the_reference_runs_again() {
        let mut c = run("services.x", 2);
        answer(&mut c, Ok(Compared::Hidden));
        answer(&mut c, Ok(value("1")));
        c.toggle_reveal();
        assert_eq!(c.next_request().unwrap().machine, "m0");
        assert_eq!(verdicts(&c), [Verdict::Evaluating, Verdict::Waiting]);
    }

    #[test]
    fn only_a_group_at_the_reference_stops_the_run() {
        let mut c = run("a", 3);
        answer(&mut c, Ok(value("1")));
        answer(&mut c, Ok(Compared::Group));
        assert_eq!(c.next_request().unwrap().machine, "m2");
        let view = c.view();
        assert_eq!(view.rows[1].verdict, Verdict::NotKnown);
        assert_eq!(view.rows[1].value, "a group of options here");
        assert_eq!(view.note, None);
    }

    #[test]
    fn a_long_string_that_is_cut_says_so() {
        let text = serde_json::to_string(&"x\n".repeat(DETAIL_LINES + 5)).unwrap();
        let mut c = run("a", 1);
        answer(&mut c, Ok(value(&text)));
        assert_eq!(c.view().detail.last().map(String::as_str), Some("…"));
    }

    const COMMIT: &str = "1234567890123456789012345678901234567890";

    fn d(path: &str) -> Compare {
        Compare::deployed(
            attrs(path),
            "luna".to_owned(),
            MachineClass::Nixos,
            Ok(DeployedCommit::parse(COMMIT).unwrap()),
        )
    }

    /// Answers the question asked next, the checkout being in state `print`.
    fn step(c: &mut Compare, found: Result<Compared, &str>, print: Option<&str>) -> Ask {
        let ask = c.next_request().expect("a question");
        c.answered(
            found
                .map(|f| Value::Compared(Box::new(f)))
                .map_err(str::to_owned),
            Some(&Loaded {
                repl: 1,
                fingerprint: print.map(str::to_owned),
            }),
        );
        ask
    }

    /// A whole run over a checkout that does not change.
    fn both(deployed: Result<Compared, &str>, pending: Result<Compared, &str>) -> Compare {
        let mut c = d("a");
        step(&mut c, Ok(Compared::Looked), Some("new"));
        step(&mut c, deployed, Some("old"));
        let pending_failed = pending.is_err();
        step(&mut c, pending, Some("new"));
        if !pending_failed {
            step(&mut c, Ok(Compared::Looked), Some("new"));
        }
        assert!(c.next_request().is_none());
        c
    }

    fn rooted(text: &str, rootless: &str) -> Compared {
        Compared::Value {
            text: text.to_owned(),
            rootless: Some(rootless.to_owned()),
            secret: false,
        }
    }

    #[test]
    fn d_looks_asks_the_commit_then_the_checkout_and_looks_again() {
        let mut c = d("a");
        let commit = DeployedCommit::parse(COMMIT).unwrap();
        let ask = step(&mut c, Ok(Compared::Looked), Some("new"));
        assert!(ask.look && ask.at == Some(commit.clone()) && ask.machine == "luna");
        let ask = step(&mut c, Ok(value("1")), Some("old"));
        assert!(!ask.look && ask.at == Some(commit));
        assert_eq!(verdicts(&c), [Verdict::Reference, Verdict::Waiting]);
        let ask = step(&mut c, Ok(value("1")), Some("new"));
        assert!(!ask.look && ask.at.is_none());
        assert_eq!(
            verdicts(&c),
            [Verdict::Reference, Verdict::Waiting],
            "no verdict before the checkout is looked at again"
        );
        let ask = step(&mut c, Ok(Compared::Looked), Some("new"));
        assert!(ask.look && ask.at.is_none());
        assert_eq!(verdicts(&c), [Verdict::Reference, Verdict::Equal]);
        let view = c.view();
        assert_eq!(view.title, "luna at 12345678: config.a");
        assert_eq!(view.progress, "2 of 2");
        let names: Vec<&str> = view.rows.iter().map(|r| r.machine.as_str()).collect();
        assert_eq!(names, ["deployed", "pending"]);
        assert!(view.deployed);
    }

    #[test]
    fn a_value_alike_only_without_its_own_source_is_not_known() {
        let same_place = both(
            Ok(rooted("\"/s/a-source/x\"", "\"\u{1}/x\"")),
            Ok(rooted("\"/s/b-source/x\"", "\"\u{1}/x\"")),
        );
        assert_eq!(verdicts(&same_place)[1], Verdict::NotKnown);
        assert_eq!(
            same_place.view().rows[1].value,
            "\"/s/b-source/x\"",
            "the value stays"
        );
        let mut c = same_place;
        c.move_by(1);
        assert_eq!(
            c.verdict(1).1,
            Some("same place in the source, maybe other content")
        );
        let other = both(
            Ok(rooted("\"/s/a-source/x\"", "\"\u{1}/x\"")),
            Ok(rooted("\"/s/b-source/y\"", "\"\u{1}/y\"")),
        );
        assert_eq!(verdicts(&other)[1], Verdict::Differs);
        let same_source = both(
            Ok(rooted("\"/s/a-source/x\"", "\"\u{1}/x\"")),
            Ok(rooted("\"/s/a-source/x\"", "\"\u{1}/x\"")),
        );
        assert_eq!(verdicts(&same_source)[1], Verdict::Equal);
    }

    #[test]
    fn a_checkout_that_changed_or_has_no_state_says_nothing() {
        for (before, seen, after) in [
            (Some("a"), Some("b"), Some("b")),
            (Some("a"), Some("a"), Some("b")),
            // Changed for the pending side only, and back.
            (Some("a"), Some("b"), Some("a")),
            (None, Some("a"), Some("a")),
            (None, None, None),
        ] {
            let mut c = d("a");
            step(&mut c, Ok(Compared::Looked), before);
            step(&mut c, Ok(value("1")), Some("old"));
            step(&mut c, Ok(value("1")), seen);
            step(&mut c, Ok(Compared::Looked), after);
            assert_eq!(
                verdicts(&c),
                [Verdict::NotKnown, Verdict::NotKnown],
                "{before:?} {seen:?} {after:?}"
            );
            let view = c.view();
            assert!(view.note.unwrap().ends_with(": r runs it again"));
            assert!(view.rows.iter().all(|r| !r.value.contains('1')));
        }
    }

    #[test]
    fn one_side_that_fails_leaves_the_other_and_no_verdict() {
        let c = both(Err("boom"), Ok(value("2")));
        assert_eq!(verdicts(&c), [Verdict::NotKnown, Verdict::NotKnown]);
        let view = c.view();
        assert_eq!(view.rows[0].value, "boom");
        assert_eq!(view.rows[1].value, "2");
        let c = both(Ok(value("1")), Err("boom"));
        assert_eq!(verdicts(&c), [Verdict::Reference, Verdict::NotKnown]);
        let view = c.view();
        assert_eq!(view.rows[0].value, "1");
        assert_eq!(view.rows[1].value, "boom");
        let c = both(Ok(Compared::NoOption), Ok(value("2")));
        assert_eq!(c.verdict(1).1, Some("the deployed side has no such option"));
    }

    #[test]
    fn a_group_on_the_deployed_side_leaves_no_row_waiting() {
        let mut c = d("a");
        step(&mut c, Ok(Compared::Looked), Some("a"));
        step(&mut c, Ok(Compared::Group), Some("old"));
        assert!(c.next_request().is_none());
        assert_eq!(c.verdict(1).0, Verdict::NotAsked);
    }

    #[test]
    fn a_skipped_second_look_says_the_state_is_not_known_until_r() {
        let mut c = d("a");
        step(&mut c, Ok(Compared::Looked), Some("a"));
        step(&mut c, Ok(value("1")), Some("old"));
        step(&mut c, Ok(value("1")), Some("a"));
        assert!(c.next_request().expect("the second look").look);
        c.skip();
        let why = "the checkout's state is not known";
        assert_eq!(c.verdict(1).1, Some(why));
        assert!(c.view().note.unwrap().starts_with(why));
        c.again();
        assert_eq!(c.view().note, None);
        // The next run's own look says what happened then.
        step(&mut c, Ok(Compared::Looked), Some("a"));
        step(&mut c, Ok(value("1")), Some("old"));
        step(&mut c, Ok(value("1")), Some("a"));
        step(&mut c, Ok(Compared::Looked), Some("b"));
        assert_eq!(c.verdict(1).1, Some("the checkout changed during the run"));
    }

    #[test]
    fn a_state_that_is_missing_is_not_called_a_change() {
        for (before, seen, after, why) in [
            (
                Some("a"),
                Some("a"),
                None,
                "the checkout's state is not known",
            ),
            (
                None,
                Some("a"),
                Some("a"),
                "the checkout's state is not known",
            ),
            (
                Some("a"),
                Some("b"),
                Some("a"),
                "the checkout changed during the run",
            ),
        ] {
            let mut c = d("a");
            step(&mut c, Ok(Compared::Looked), before);
            step(&mut c, Ok(value("1")), Some("old"));
            step(&mut c, Ok(value("1")), seen);
            step(&mut c, Ok(Compared::Looked), after);
            assert_eq!(c.verdict(1).1, Some(why));
            assert!(c.view().note.unwrap().starts_with(why));
        }
    }

    #[test]
    fn r_asks_again_what_the_first_look_refused_and_nothing_else() {
        let mut c = d("a");
        step(&mut c, Err("git timed out"), None);
        assert!(c.next_request().is_none());
        c.again();
        assert!(c.next_request().expect("asked again").look);
        let mut c = Compare::deployed(
            attrs("a"),
            "luna".to_owned(),
            MachineClass::Nixos,
            Err("no revision".to_owned()),
        );
        c.again();
        assert!(c.next_request().is_none());
        assert_eq!(c.view().detail, ["no revision"]);
    }

    #[test]
    fn v_after_a_change_leaves_nothing_waiting() {
        let mut c = d("a");
        step(&mut c, Ok(Compared::Looked), Some("a"));
        step(&mut c, Ok(Compared::Hidden), Some("old"));
        step(&mut c, Ok(Compared::Hidden), Some("a"));
        step(&mut c, Ok(Compared::Looked), Some("b"));
        c.toggle_reveal();
        assert_eq!(verdicts(&c), [Verdict::NotKnown, Verdict::NotKnown]);
        assert!(c.next_request().is_none());
    }

    #[test]
    fn the_pending_side_has_no_verdict_before_the_second_look() {
        for pending in [
            Compared::NotSet,
            Compared::NoOption,
            Compared::NotThere,
            Compared::Hidden,
            value("1"),
        ] {
            let mut c = d("a");
            step(&mut c, Ok(Compared::Looked), Some("a"));
            step(&mut c, Ok(value("1")), Some("old"));
            step(&mut c, Ok(pending), Some("a"));
            assert_eq!(verdicts(&c), [Verdict::Reference, Verdict::Waiting]);
        }
    }

    #[test]
    fn a_refusal_asks_nothing_and_says_why() {
        for mut c in [
            Compare::deployed(
                attrs("a"),
                "luna".to_owned(),
                MachineClass::Nixos,
                Err("the machine was not observed".to_owned()),
            ),
            {
                let mut c = d("a");
                step(&mut c, Err("the machine was not observed"), None);
                c
            },
        ] {
            assert!(c.next_request().is_none());
            let view = c.view();
            assert_eq!(view.rows.len(), 0);
            assert_eq!(view.note.as_deref(), Some("cannot compare"));
            assert_eq!(view.detail, ["the machine was not observed"]);
        }
    }

    #[test]
    fn d_hides_until_v_and_v_off_leaves_nothing() {
        let secret = |t: &str| Compared::Value {
            text: t.to_owned(),
            rootless: None,
            secret: true,
        };
        let mut c = both(Ok(Compared::Hidden), Ok(Compared::Hidden));
        assert_eq!(verdicts(&c), [Verdict::Hidden, Verdict::Hidden]);
        c.toggle_reveal();
        // The looks are kept and made again: the commit is not asked for twice.
        let ask = step(&mut c, Ok(secret("\"HUNTER\"")), Some("old"));
        assert!(ask.reveal && !ask.look);
        step(&mut c, Ok(secret("\"HUNTER\"")), Some("new"));
        assert_eq!(verdicts(&c)[1], Verdict::Waiting);
        assert!(step(&mut c, Ok(Compared::Looked), Some("new")).look);
        assert_eq!(verdicts(&c), [Verdict::Reference, Verdict::Equal]);
        c.toggle_reveal();
        assert_eq!(verdicts(&c), [Verdict::Hidden, Verdict::Hidden]);
        assert!(!format!("{:?}", c.view().detail).contains("HUNTER"));
        // A secret path's first look still says why it cannot be done.
        let mut c = d("users.password");
        step(&mut c, Err("not here"), None);
        assert_eq!(c.view().detail, ["not here"]);
    }

    #[test]
    fn x_and_r_in_d() {
        let mut c = d("a");
        c.next_request().unwrap();
        c.skip();
        assert_eq!(c.view().detail, ["skipped"]);
        c.again();
        step(&mut c, Ok(Compared::Looked), Some("new"));
        c.next_request().unwrap();
        c.skip();
        step(&mut c, Ok(value("1")), Some("new"));
        c.next_request().unwrap();
        c.skip();
        assert!(c.next_request().is_none());
        assert_eq!(verdicts(&c), [Verdict::NotKnown, Verdict::NotKnown]);
        c.again();
        step(&mut c, Ok(Compared::Looked), Some("new"));
        step(&mut c, Ok(value("1")), Some("old"));
        step(&mut c, Ok(value("1")), Some("new"));
        assert!(c.next_request().unwrap().look);
        c.skip();
        assert_eq!(
            verdicts(&c),
            [Verdict::NotKnown, Verdict::NotKnown],
            "nothing says the checkout stayed"
        );
        c.again();
        assert!(c.next_request().unwrap().look, "all from the start");
    }
}
