//! The config inspector's tree (`i`): what is loaded, what is open, where the cursor is, what
//! to evaluate next, and which values are kept back because their name looks secret.
//!
//! Nothing here evaluates. [`Tree::next_request`] says which node the evaluator should look at
//! and [`Tree::answered`] takes what it found, one node at a time, so an option that throws
//! marks its own node and nothing else.
//!
//! Values are never printed by [`std::fmt::Debug`]: they can hold secrets, and a `Debug` of the
//! core's model or of an event is the one way a value could reach a log by accident.

pub mod compare;
pub mod files;
pub mod origin;

use std::collections::{HashMap, VecDeque};
use std::fmt;

use serde_json::Value as Json;

use self::compare::Compared;
use self::files::{ByFile, FileList, FileRows, FilesView, Marked, What};
use self::origin::{Origin, PanelLine};
use crate::text::sanitize_line;

/// Nodes deeper than this are not opened: a value that refers to itself is lazy, so it can be
/// walked for ever.
pub const MAX_DEPTH: usize = 64;
/// How many of a list's elements become rows.
pub const LIST_SHOWN: usize = 200;
/// How many of a set's names the evaluator sends.
pub const NAMES_SHOWN: usize = 2000;
/// How many bytes of a string the evaluator sends.
pub const STRING_BYTES: usize = 2000;

/// One step from the root.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Segment {
    /// An attribute of a set.
    Attr(String),
    /// An element of a list.
    Index(usize),
}

/// The way from the root to a node; empty for the root.
pub type Path = Vec<Segment>;

/// What the evaluator found at a node, forced no deeper than the node itself.
#[derive(Clone, PartialEq, Eq)]
pub enum Value {
    /// A set: how many names it has, and the first [`NAMES_SHOWN`] of them.
    Set { total: usize, names: Vec<String> },
    /// A list: how many elements.
    List { total: usize },
    /// A string: its length in bytes and its first [`STRING_BYTES`] of them.
    Str { bytes: usize, text: String },
    /// An int, float, bool or null, as Nix writes it in JSON.
    Scalar(String),
    /// A path, as text. The file it names is never read.
    Path(String),
    /// A function.
    Function,
    /// A derivation, by name. It is not opened.
    Derivation(String),
    /// A leaf whose name looks secret: the evaluator was told not to send it.
    Withheld,
    /// Not the node's value but where it was set, which was what was asked.
    Origin(Box<Origin>),
    /// The files that take part, which was what was asked.
    Files(Box<FileList>),
    /// What one file sets.
    FileRows(Box<FileRows>),
    /// Whether one file's definition of an option counts.
    Marked(Box<Marked>),
    /// One machine's side of a comparison, which was what was asked.
    Compared(Box<Compared>),
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Set { .. } => "Set(..)",
            Self::List { .. } => "List(..)",
            Self::Str { .. } => "Str(..)",
            Self::Scalar(_) => "Scalar(..)",
            Self::Path(_) => "Path(..)",
            Self::Function => "Function",
            Self::Derivation(_) => "Derivation(..)",
            Self::Withheld => "Withheld",
            Self::Origin(_) => "Origin(..)",
            Self::Files(_) => "Files(..)",
            Self::FileRows(_) => "FileRows(..)",
            Self::Marked(_) => "Marked(..)",
            Self::Compared(_) => "Compared(..)",
        })
    }
}

/// What the evaluator answers for one node.
#[derive(Clone, PartialEq, Eq)]
pub struct Answer {
    /// Which revision of the flake is being evaluated, once it is known.
    pub source: Option<String>,
    /// The node, or why it could not be evaluated.
    pub node: Result<Value, String>,
    /// The evaluator that answered, when one did.
    pub loaded: Option<Loaded>,
}

/// An evaluator and the flake it loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// Another number is another process.
    pub repl: u32,
    /// The locked revision, or the hash of a dirty tree. `None` when nix gave neither.
    pub fingerprint: Option<String>,
}

impl Answer {
    /// An answer that is only a failure.
    #[must_use]
    pub fn failed(why: impl Into<String>) -> Self {
        Self {
            source: None,
            node: Err(why.into()),
            loaded: None,
        }
    }
}

impl fmt::Debug for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // An error can quote the value it is about.
        match &self.node {
            Ok(v) => write!(f, "Answer({v:?})"),
            Err(_) => f.write_str("Answer(failed)"),
        }
    }
}

/// Reads one evaluator answer: a JSON header and the payload that followed it.
///
/// # Errors
///
/// When the header is not one the evaluator writes.
pub fn parse_answer(header: &str, payload: &str) -> Result<Value, String> {
    let bad = || "the evaluator's answer was not understood".to_owned();
    let header: Json = serde_json::from_str(header).map_err(|_| bad())?;
    let kind = header.get("t").and_then(Json::as_str).ok_or_else(bad)?;
    let count = || {
        header
            .get("n")
            .and_then(Json::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(bad)
    };
    if header.get("hidden").and_then(Json::as_bool) == Some(true) {
        return Ok(Value::Withheld);
    }
    Ok(match kind {
        "set" => Value::Set {
            total: count()?,
            names: serde_json::from_str(payload).map_err(|_| bad())?,
        },
        "list" => Value::List { total: count()? },
        "string" => Value::Str {
            bytes: count()?,
            text: payload.to_owned(),
        },
        "int" | "float" | "bool" | "null" => Value::Scalar(payload.to_owned()),
        "path" => Value::Path(payload.to_owned()),
        "function" => Value::Function,
        "drv" => Value::Derivation(payload.to_owned()),
        _ => return Err(bad()),
    })
}

/// The words of a name: split at `_`, `-`, `.`, spaces and where camelCase starts a new one.
fn words(name: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut lower = false;
    for c in name.chars() {
        let split = matches!(c, '_' | '-' | ' ' | '.') || (lower && c.is_uppercase());
        lower = c.is_lowercase() || c.is_numeric();
        if split {
            out.push(String::new());
        }
        if !matches!(c, '_' | '-' | ' ' | '.')
            && let Some(word) = out.last_mut()
        {
            word.extend(c.to_lowercase());
        }
    }
    out
}

/// Whether a name looks like it holds a secret.
#[must_use]
pub fn looks_secret(name: &str) -> bool {
    let words = words(name);
    // `pass` as a word or the end of one (`dbpass`): `passthru`, `bypass`, `compass` and
    // `trespass` are not secrets.
    let pass = |w: &String| {
        w.ends_with("pass")
            && !["bypass", "compass", "trespass"]
                .iter()
                .any(|not| w.ends_with(not))
    };
    if words.iter().any(|w| w == "pw" || pass(w)) {
        return true;
    }
    let plain = words.concat();
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "privatekey",
        "presharedkey",
        "apikey",
        "accesskey",
        "credential",
        "cookie",
        "psk",
    ]
    .iter()
    .any(|w| plain.contains(w))
}

/// Whether anything on the way to a node looks secret: what is under `secrets` is secret too.
#[must_use]
pub fn secret_path(path: &[Segment]) -> bool {
    path.iter()
        .any(|s| matches!(s, Segment::Attr(a) if looks_secret(a)))
}

/// What an error of a node kept back says, instead of what nix said.
pub const HIDDEN_ERROR: &str =
    "could not be evaluated (the text is hidden: it may hold the secret)";

/// A line made safe for a terminal, its indentation kept.
fn keep_indent(line: &str) -> String {
    let rest = line.trim_start_matches([' ', '\t']);
    let indent = line.len() - rest.len();
    format!("{:indent$}{}", "", sanitize_line(rest))
}

/// A value's texts made safe, once, as it arrives.
fn cleaned(value: Value) -> Value {
    match value {
        Value::Str { bytes, text } => Value::Str {
            bytes,
            text: text
                .split('\n')
                .map(keep_indent)
                .collect::<Vec<_>>()
                .join("\n"),
        },
        Value::Scalar(t) => Value::Scalar(sanitize_line(&t)),
        Value::Path(t) => Value::Path(sanitize_line(&t)),
        Value::Derivation(t) => Value::Derivation(sanitize_line(&t)),
        other => other,
    }
}

/// A name as Nix would write it in a path: quoted when it is not a plain identifier.
fn shown_name(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\''));
    if plain {
        name.to_owned()
    } else {
        format!(
            "\"{}\"",
            sanitize_line(
                &name
                    .replace('\\', "\\\\")
                    .replace('\n', "\\n")
                    .replace('"', "\\\""),
            )
        )
    }
}

/// A path as text, under `root`.
#[must_use]
pub fn show_path(root: &str, path: &[Segment]) -> String {
    let mut out = root.to_owned();
    for segment in path {
        match segment {
            Segment::Attr(a) => {
                out.push('.');
                out.push_str(&shown_name(a));
            }
            Segment::Index(i) => {
                out.push('[');
                out.push_str(&i.to_string());
                out.push(']');
            }
        }
    }
    out
}

#[derive(Clone, Default)]
enum State {
    #[default]
    Unevaluated,
    Queued,
    Evaluating,
    Done(Value),
    Failed(String),
    /// Cancelled by the operator while it ran.
    GivenUp,
}

#[derive(Clone, Default)]
struct Node {
    state: State,
    open: bool,
    revealed: bool,
    /// Whether its name or one above it looks secret, worked out once.
    secret: bool,
    /// When the operator last opened it: a later one's children are evaluated first.
    opened: u64,
    children: Vec<(Segment, Self)>,
}

impl Node {
    fn child(&self, segment: &Segment) -> Option<&Self> {
        self.children
            .iter()
            .find(|(s, _)| s == segment)
            .map(|(_, n)| n)
    }

    /// Forgets every value, keeping what was open.
    fn forget(&mut self) {
        self.state = State::Unevaluated;
        self.revealed = false;
        if self.open {
            for (_, child) in &mut self.children {
                child.forget();
            }
        } else {
            self.children.clear();
        }
    }

    const fn has_children(&self) -> bool {
        matches!(
            self.state,
            State::Done(Value::Set { .. } | Value::List { .. })
        )
    }
}

/// How a row is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// A set or a list.
    Branch,
    /// A value.
    Leaf,
    /// A value kept back.
    Hidden,
    /// Not looked at yet, or being looked at.
    Waiting,
    /// It could not be evaluated.
    Error,
    /// Not a node: something was cut.
    Note,
}

/// One row of the tree as a shell draws it. Every text is already safe for a terminal.
#[derive(Clone, PartialEq, Eq)]
pub struct Row {
    /// Levels below the root.
    pub depth: usize,
    /// The name, or `[3]`.
    pub label: String,
    pub kind: RowKind,
    /// A branch that is open.
    pub open: bool,
    /// The value or state on one line.
    pub summary: String,
    /// The whole value or error, a line each.
    pub detail: Vec<String>,
}

impl fmt::Debug for Row {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Row({}, {:?})", self.label, self.kind)
    }
}

/// The rows, and which one the cursor is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rows {
    pub rows: Vec<Row>,
    pub cursor: usize,
}

#[derive(Clone)]
enum PanelState {
    Wanted,
    Asking,
    Done(Box<Origin>),
    Failed(String),
    GivenUp,
}

/// The panel that says where one node's value was set.
#[derive(Clone)]
struct Panel {
    path: Path,
    /// Whether the values of a secret-looking path were asked for.
    revealed: bool,
    state: PanelState,
}

/// The panel as a shell draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelView {
    /// The node it is about.
    pub title: String,
    pub lines: Vec<PanelLine>,
    /// Whether it still waits for its answer.
    pub waiting: bool,
}

/// The inspector's tree.
#[derive(Clone)]
pub struct Tree {
    name: String,
    root: Node,
    cursor: Path,
    filter: String,
    /// Asked for by hand: these go first.
    asked: VecDeque<Path>,
    /// The children of open nodes, a batch per node, the one opened last first.
    queue: Vec<Batch>,
    current: Option<Path>,
    panel: Option<Panel>,
    /// What the request out asks.
    what: What,
    /// The view of what files set, under the panel when both are open.
    by_file: Option<Box<ByFile>>,
    /// The panels `f` was pressed in, each with the files view it was over.
    behind: Vec<(Panel, Option<Box<ByFile>>)>,
    /// A row's path the cursor is on its way to, opening what leads there.
    goto: Option<Path>,
    /// How many times a node has been opened.
    opens: u64,
    /// The evaluator that answered last.
    loaded: Option<Loaded>,
    notice: Option<String>,
}

#[derive(Clone)]
struct Batch {
    opened: u64,
    paths: VecDeque<Path>,
}

impl fmt::Debug for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Tree({})", self.name)
    }
}

/// A node to draw: its path, or a note under it.
struct Line<'a> {
    path: Path,
    node: &'a Node,
    note: Option<String>,
    open: bool,
}

impl Tree {
    /// A tree whose root (shown as `name`) is waiting to be evaluated and opened.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            root: Node {
                state: State::Queued,
                open: true,
                ..Node::default()
            },
            cursor: Vec::new(),
            filter: String::new(),
            asked: VecDeque::from([Vec::new()]),
            queue: Vec::new(),
            current: None,
            panel: None,
            what: What::Node,
            by_file: None,
            behind: Vec::new(),
            goto: None,
            opens: 0,
            loaded: None,
            notice: None,
        }
    }

    fn node(&self, path: &[Segment]) -> Option<&Node> {
        path.iter().try_fold(&self.root, |n, s| n.child(s))
    }

    fn node_mut(&mut self, path: &[Segment]) -> Option<&mut Node> {
        path.iter().try_fold(&mut self.root, |n, segment| {
            n.children
                .iter_mut()
                .find(|(s, _)| s == segment)
                .map(|(_, n)| n)
        })
    }

    /// The next node to evaluate, and whether its value may be sent. `None` while one is out or
    /// nothing is wanted.
    pub fn next_request(&mut self) -> Option<(Path, bool)> {
        if self.current.is_some() {
            return None;
        }
        // The panel and the files go ahead of what is queued: the operator is looking at them.
        if let Some(panel) = &mut self.panel
            && matches!(panel.state, PanelState::Wanted)
        {
            panel.state = PanelState::Asking;
            let reveal = !secret_path(&panel.path) || panel.revealed;
            let path = panel.path.clone();
            self.current = Some(path.clone());
            self.what = What::Origin;
            return Some((path, reveal));
        }
        if self.panel.is_none()
            && let Some((what, path, reveal)) = self.by_file.as_mut().and_then(|b| b.next())
        {
            self.current = Some(path.clone());
            self.what = what;
            return Some((path, reveal));
        }
        while let Some(path) = self.pop() {
            let secret = secret_path(&path);
            let Some(node) = self.node_mut(&path) else {
                continue;
            };
            if !matches!(node.state, State::Queued) {
                continue;
            }
            node.state = State::Evaluating;
            let reveal = !secret || node.revealed;
            self.current = Some(path.clone());
            self.what = What::Node;
            return Some((path, reveal));
        }
        None
    }

    fn pop(&mut self) -> Option<Path> {
        if let Some(path) = self.asked.pop_front() {
            return Some(path);
        }
        loop {
            let batch = self.queue.first_mut()?;
            if let Some(path) = batch.paths.pop_front() {
                return Some(path);
            }
            self.queue.remove(0);
        }
    }

    /// Takes `answer` for the node asked about. An evaluator other than the last one, with a
    /// flake that is not certainly the same, reloads the tree from its root instead.
    pub fn receive(&mut self, answer: Answer) {
        if let Some(now) = answer.loaded {
            let before = self.loaded.replace(now.clone());
            if before.is_some_and(|before| {
                before.repl != now.repl
                    && (now.fingerprint.is_none() || now.fingerprint != before.fingerprint)
            }) {
                self.reload();
                return;
            }
        }
        self.answered(answer.node);
    }

    fn reload(&mut self) {
        self.current = None;
        self.goto = None;
        // The store paths of the files are the old flake's.
        self.behind.clear();
        if !self.by_file.as_mut().is_none_or(|b| b.reload()) {
            self.by_file = None;
        }
        // Another flake may have another secret there: `v` is asked for again.
        if let Some(panel) = &mut self.panel {
            panel.revealed = false;
            panel.state = PanelState::Wanted;
        }
        self.queue.clear();
        self.root.forget();
        self.root.state = State::Queued;
        self.asked = VecDeque::from([Vec::new()]);
        self.notice = Some("the flake may have changed: reloaded from the root".to_owned());
    }

    /// Whether a node is being evaluated.
    #[must_use]
    pub const fn busy(&self) -> bool {
        self.current.is_some()
    }

    /// Gives up the node being evaluated: its row says so, and `r` tries it again.
    pub fn give_up(&mut self) {
        let Some(path) = self.current.take() else {
            return;
        };
        match std::mem::take(&mut self.what) {
            What::Node => {}
            What::Origin => {
                if let Some(panel) = &mut self.panel {
                    panel.state = PanelState::GivenUp;
                }
                return;
            }
            what => {
                if let Some(by) = &mut self.by_file {
                    by.give_up(&what);
                }
                return;
            }
        }
        if let Some(node) = self.node_mut(&path) {
            node.children = Vec::new();
            node.state = State::GivenUp;
        }
    }

    /// What the operator should be told about the tree.
    #[must_use]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// What the evaluator found for the node [`Self::next_request`] named.
    pub fn answered(&mut self, result: Result<Value, String>) {
        let Some(path) = self.current.take() else {
            return;
        };
        match std::mem::take(&mut self.what) {
            What::Node => {}
            What::Origin => {
                self.panel_answered(result);
                return;
            }
            what => {
                if let Some(by) = &mut self.by_file {
                    let result = match result {
                        Err(_) if secret_path(&path) => Err(HIDDEN_ERROR.to_owned()),
                        other => other,
                    };
                    by.answered(&what, &path, result);
                }
                return;
            }
        }
        let Some(node) = self.node_mut(&path) else {
            return;
        };
        let secret = secret_path(&path);
        let revealed = node.revealed;
        match result {
            // Hidden again while it was on its way: it is not kept.
            Ok(Value::Str { .. } | Value::Scalar(_) | Value::Path(_) | Value::Derivation(_))
                if secret && !revealed =>
            {
                node.state = State::Done(Value::Withheld);
            }
            // Asked for while the answer without it was on its way: ask again.
            Ok(Value::Withheld) if revealed => {
                node.state = State::Done(Value::Withheld);
                self.want_first(&path);
                return;
            }
            Ok(value) => {
                let value = cleaned(value);
                let segments: Vec<Segment> = match &value {
                    Value::Set { names, .. } => names.iter().cloned().map(Segment::Attr).collect(),
                    Value::List { total } => {
                        (0..(*total).min(LIST_SHOWN)).map(Segment::Index).collect()
                    }
                    _ => Vec::new(),
                };
                let mut old: HashMap<Segment, Node> =
                    std::mem::take(&mut node.children).into_iter().collect();
                node.children = segments
                    .into_iter()
                    .map(|s| {
                        let mut child = old.remove(&s).unwrap_or_default();
                        child.secret = secret || matches!(&s, Segment::Attr(a) if looks_secret(a));
                        (s, child)
                    })
                    .collect();
                node.state = State::Done(value);
            }
            Err(why) => {
                node.children = Vec::new();
                if secret && !revealed {
                    node.state = State::Failed(HIDDEN_ERROR.to_owned());
                } else if secret && why == HIDDEN_ERROR {
                    // Asked for while it was out without `v`: ask again.
                    node.state = State::Failed(why);
                    self.want_first(&path);
                    return;
                } else {
                    let lines: Vec<String> = why
                        .lines()
                        .map(keep_indent)
                        .filter(|l| !l.trim().is_empty())
                        .collect();
                    node.state = State::Failed(lines.join("\n"));
                }
            }
        }
        if self.node(&path).is_some_and(|n| n.open) {
            self.want_children(&path);
        }
        self.advance();
    }

    fn panel_answered(&mut self, result: Result<Value, String>) {
        let Some(panel) = &mut self.panel else {
            return;
        };
        // Asked again while this was out: its answer is not the one wanted.
        if !matches!(panel.state, PanelState::Asking) {
            return;
        }
        let kept_back = secret_path(&panel.path) && !panel.revealed;
        panel.state = match result {
            Ok(Value::Origin(mut origin)) => {
                if kept_back {
                    origin.withhold(HIDDEN_ERROR);
                }
                PanelState::Done(origin)
            }
            Ok(_) => PanelState::Failed("the evaluator's answer was not understood".to_owned()),
            Err(_) if kept_back => PanelState::Failed(HIDDEN_ERROR.to_owned()),
            Err(why) => PanelState::Failed(why),
        };
    }

    /// `p`: opens the panel for the node under the cursor.
    pub fn open_panel(&mut self) {
        if self.panel.is_some() {
            return;
        }
        let path = match &self.by_file {
            Some(by) => by.row_path(),
            None => self.on(),
        };
        if let Some(path) = path {
            self.panel = Some(Panel {
                path,
                revealed: false,
                state: PanelState::Wanted,
            });
        }
    }

    /// Closes the panel. What it was waiting for is no longer wanted.
    pub fn close_panel(&mut self) {
        self.panel = None;
        if self.what == What::Origin {
            self.what = What::Node;
            self.current = None;
        }
    }

    #[must_use]
    pub const fn has_panel(&self) -> bool {
        self.panel.is_some()
    }

    /// Whether what [`Self::next_request`] named last is the panel's question.
    #[must_use]
    pub fn asking_panel(&self) -> bool {
        self.what == What::Origin
    }

    /// What [`Self::next_request`] named last asks.
    #[must_use]
    pub const fn what(&self) -> &What {
        &self.what
    }

    /// Whether the keys are the files view's.
    #[must_use]
    pub const fn in_files(&self) -> bool {
        self.by_file.is_some() && self.panel.is_none()
    }

    /// The view of what files set.
    #[must_use]
    pub fn files(&self) -> Option<FilesView> {
        self.by_file.as_ref().map(|b| b.view())
    }

    /// `f`: the files that take part; from the panel, those of its definitions.
    pub fn open_files(&mut self) {
        if self.in_files() {
            return;
        }
        self.notice = None;
        let by = match &self.panel {
            None => Ok(ByFile::all()),
            Some(Panel {
                state: PanelState::Done(found),
                ..
            }) => ByFile::of(found).ok_or("no file is known to define it"),
            Some(_) => Err("the panel has no answer yet"),
        };
        let by = match by {
            Ok(by) => by,
            Err(why) => {
                self.notice = Some(why.to_owned());
                return;
            }
        };
        self.goto = None;
        let under = self.by_file.replace(Box::new(by));
        if let Some(panel) = self.panel.take() {
            self.behind.push((panel, under));
        }
    }

    /// Esc in the files view: one step back.
    pub fn back(&mut self) {
        let Some(by) = &mut self.by_file else {
            return;
        };
        let closed = !by.back();
        if closed {
            self.by_file = None;
            if let Some((panel, under)) = self.behind.pop() {
                self.panel = Some(panel);
                self.by_file = under;
            }
        }
        // A list or a file's rows still being found are no longer wanted. A mark is quick, and
        // ending its evaluator would cost a new load of the flake.
        if matches!(self.what, What::Files | What::FileRows(_)) {
            self.what = What::Node;
            self.current = None;
        }
    }

    /// Enter in the files view: chooses a file, or goes to a row's option in the tree.
    pub fn choose(&mut self) {
        let Some(by) = &mut self.by_file else {
            return;
        };
        let Some(path) = by.row_path() else {
            by.choose();
            return;
        };
        self.by_file = None;
        self.behind.clear();
        self.filter.clear();
        self.cursor.clone_from(&path);
        self.goto = Some(path);
        self.advance();
    }

    /// `a` in the list of files: nixpkgs' modules too, or not.
    pub fn toggle_nixpkgs(&mut self) {
        if let Some(by) = &mut self.by_file {
            by.toggle_nixpkgs();
        }
    }

    /// Opens what leads to the node the cursor is to go to, as far as it is known.
    fn advance(&mut self) {
        let Some(path) = self.goto.clone() else {
            return;
        };
        for depth in 0..=path.len() {
            let here = &path[..depth];
            let Some(node) = self.node(here) else {
                break;
            };
            let next = path.get(depth).map(|s| node.child(s).is_some());
            match (&node.state, next) {
                (State::Unevaluated | State::Queued, next) => {
                    if next.is_some()
                        && let Some(node) = self.node_mut(here)
                    {
                        node.open = true;
                    }
                    self.want_first(here);
                    if next.is_none() {
                        self.goto = None;
                    }
                    return;
                }
                (State::Evaluating, Some(_)) => {
                    if let Some(node) = self.node_mut(here) {
                        node.open = true;
                    }
                    return;
                }
                (State::Done(_), Some(true)) => {
                    self.opens += 1;
                    let opens = self.opens;
                    if let Some(node) = self.node_mut(here) {
                        node.open = true;
                        node.opened = opens;
                    }
                    self.want_children(here);
                }
                (State::Done(_), Some(false)) => {
                    self.notice = Some(format!("{} is not there", show_path(&self.name, &path)));
                    self.cursor = here.to_vec();
                    break;
                }
                _ => break,
            }
        }
        self.goto = None;
    }

    /// `r` in the files view: asks again.
    pub fn files_again(&mut self) {
        if let Some(by) = &mut self.by_file {
            by.again();
        }
    }

    /// `r` in the panel: asks again.
    pub fn panel_again(&mut self) {
        if let Some(panel) = &mut self.panel
            && !matches!(panel.state, PanelState::Asking)
        {
            panel.state = PanelState::Wanted;
        }
    }

    /// `v` in the panel: asks for the values of a secret-looking path, or forgets them.
    pub fn panel_reveal(&mut self) {
        let Some(panel) = &mut self.panel else {
            return;
        };
        if !secret_path(&panel.path) {
            return;
        }
        panel.revealed = !panel.revealed;
        if panel.revealed {
            panel.state = PanelState::Wanted;
        } else {
            match &mut panel.state {
                PanelState::Done(origin) => origin.withhold(HIDDEN_ERROR),
                PanelState::Failed(why) => HIDDEN_ERROR.clone_into(why),
                PanelState::Asking => panel.state = PanelState::Wanted,
                PanelState::Wanted | PanelState::GivenUp => {}
            }
        }
    }

    /// The panel to draw, when one is open.
    #[must_use]
    pub fn panel(&self) -> Option<PanelView> {
        let panel = self.panel.as_ref()?;
        let line = |tone, text: &str| PanelLine {
            tone,
            text: sanitize_line(text),
        };
        let waiting = matches!(panel.state, PanelState::Wanted | PanelState::Asking);
        let lines = match &panel.state {
            PanelState::Wanted if self.current.is_some() && self.what != What::Origin => {
                let what = if matches!(self.what, What::FileRow(_)) {
                    "waiting for the row being marked…"
                } else {
                    "waiting for the tree's evaluation…"
                };
                vec![line(origin::Tone::Dim, what)]
            }
            PanelState::Wanted | PanelState::Asking => {
                vec![line(origin::Tone::Dim, "finding where it was set…")]
            }
            PanelState::Done(found) => found.lines(&panel.path),
            PanelState::Failed(why) => why
                .lines()
                .map(|l| PanelLine {
                    tone: origin::Tone::Error,
                    text: keep_indent(l),
                })
                .collect(),
            PanelState::GivenUp => {
                vec![line(origin::Tone::Dim, "given up (r tries again)")]
            }
        };
        Some(PanelView {
            title: show_path(&self.name, &panel.path),
            lines,
            waiting,
        })
    }

    /// Queues the children of an open node that have not been looked at, in their order,
    /// ahead of those of nodes opened before it.
    fn want_children(&mut self, path: &[Segment]) {
        if path.len() >= MAX_DEPTH {
            return;
        }
        let Some(node) = self.node_mut(path) else {
            return;
        };
        let opened = node.opened;
        let mut wanted = VecDeque::new();
        for (segment, child) in &mut node.children {
            if matches!(child.state, State::Unevaluated | State::Queued) {
                child.state = State::Queued;
                let mut p = path.to_vec();
                p.push(segment.clone());
                wanted.push_back(p);
            }
        }
        for batch in &mut self.queue {
            batch
                .paths
                .retain(|p| !(p.len() == path.len() + 1 && p.starts_with(path)));
        }
        self.queue.retain(|b| !b.paths.is_empty());
        wanted.retain(|p| !self.asked.contains(p));
        if !wanted.is_empty() {
            let at = self
                .queue
                .iter()
                .position(|b| b.opened <= opened)
                .unwrap_or(self.queue.len());
            self.queue.insert(
                at,
                Batch {
                    opened,
                    paths: wanted,
                },
            );
        }
    }

    /// Puts `path` in front of everything waiting.
    fn want_first(&mut self, path: &[Segment]) {
        if let Some(node) = self.node_mut(path)
            && !matches!(node.state, State::Evaluating)
        {
            node.state = State::Queued;
            for batch in &mut self.queue {
                batch.paths.retain(|p| p != path);
            }
            self.asked.retain(|p| p != path);
            self.asked.push_front(path.to_vec());
        }
    }

    /// The row the cursor is highlighted on, which a filter or a closed node can make another
    /// than where it was: the cursor goes there, so a key never acts on a row out of sight.
    fn visible(&self) -> Option<Path> {
        let paths = self.paths();
        paths.get(position(&paths, &self.cursor)).cloned()
    }

    fn paths(&self) -> Vec<Path> {
        self.lines()
            .into_iter()
            .filter(|l| l.note.is_none())
            .map(|l| l.path)
            .collect()
    }

    /// Where an operator's key acts. `None` with no row.
    fn on(&mut self) -> Option<Path> {
        let path = self.visible()?;
        self.cursor.clone_from(&path);
        self.notice = None;
        self.goto = None;
        Some(path)
    }

    /// The option `c` compares: the panel's, the file's row under the cursor, or the tree's
    /// node. `None` on the root and on a list of files.
    pub fn subject(&mut self) -> Option<Path> {
        let path = if let Some(panel) = &self.panel {
            Some(panel.path.clone())
        } else if let Some(by) = &self.by_file {
            by.row_path()
        } else {
            self.on()
        };
        let path = path.filter(|p| !p.is_empty());
        self.notice = path
            .is_none()
            .then(|| "c compares an option: move to one".to_owned());
        path
    }

    /// Enter: opens a set or list, or looks at a node that has not been looked at.
    pub fn open(&mut self) {
        let Some(path) = self.on() else {
            return;
        };
        if path.len() >= MAX_DEPTH {
            return;
        }
        self.opens += 1;
        let opens = self.opens;
        let Some(node) = self.node_mut(&path) else {
            return;
        };
        node.open = true;
        node.opened = opens;
        match node.state {
            State::Unevaluated | State::Queued => self.want_first(&path),
            State::Done(_) => self.want_children(&path),
            State::Evaluating | State::Failed(_) | State::GivenUp => {}
        }
    }

    /// Left: closes an open node, or goes to the parent of a closed one.
    pub fn close(&mut self) {
        let Some(path) = self.on() else {
            return;
        };
        let Some(node) = self.node_mut(&path) else {
            return;
        };
        if node.open && node.has_children() {
            node.open = false;
            self.drop_queued(&path);
            if self.what == What::Node
                && self
                    .current
                    .as_ref()
                    .is_some_and(|c| c.len() > path.len() && c.starts_with(&path))
            {
                self.give_up();
            }
        } else {
            self.cursor.pop();
        }
    }

    /// Forgets what was queued under `path`.
    fn drop_queued(&mut self, path: &[Segment]) {
        let mut gone = Vec::new();
        let mut keep = |p: &Path| {
            let under = p.len() > path.len() && p.starts_with(path);
            if under {
                gone.push(p.clone());
            }
            !under
        };
        self.asked.retain(&mut keep);
        for batch in &mut self.queue {
            batch.paths.retain(&mut keep);
        }
        self.queue.retain(|b| !b.paths.is_empty());
        for p in gone {
            if let Some(node) = self.node_mut(&p) {
                node.state = State::Unevaluated;
            }
        }
    }

    /// `r`: evaluates the node under the cursor again, and what is open under it.
    pub fn again(&mut self) {
        let Some(path) = self.on() else {
            return;
        };
        if matches!(
            self.node(&path).map(|n| &n.state),
            Some(State::Evaluating) | None
        ) {
            return;
        }
        // What is running under it is about to be forgotten.
        if self.what == What::Node
            && self
                .current
                .as_ref()
                .is_some_and(|c| c.len() > path.len() && c.starts_with(&path))
        {
            self.give_up();
        }
        self.drop_queued(&path);
        if let Some(node) = self.node_mut(&path) {
            node.children = Vec::new();
        }
        self.want_first(&path);
    }

    /// `v`: shows a secret-looking leaf, or hides it again (and forgets its value).
    pub fn reveal(&mut self) {
        let Some(path) = self.on() else {
            return;
        };
        if !secret_path(&path) {
            return;
        }
        let Some(node) = self.node_mut(&path) else {
            return;
        };
        if node.has_children() {
            return;
        }
        node.revealed = !node.revealed;
        if node.revealed {
            if matches!(node.state, State::Done(Value::Withheld) | State::Failed(_)) {
                self.want_first(&path);
            }
        } else if matches!(node.state, State::Done(_)) {
            node.state = State::Done(Value::Withheld);
        } else if matches!(node.state, State::Failed(_)) {
            node.state = State::Failed(HIDDEN_ERROR.to_owned());
        }
    }

    /// `/`: shows the loaded nodes whose name contains `filter`, and the way to them.
    pub fn set_filter(&mut self, filter: &str) {
        if let Some(by) = &mut self.by_file {
            by.set_filter(filter);
            return;
        }
        self.goto = None;
        filter.clone_into(&mut self.filter);
        self.notice = None;
        // Onto the first match, so Enter and the arrows start where the eye is.
        if !filter.is_empty() {
            let needle = filter.to_lowercase();
            let hit = self.lines().into_iter().find(|l| {
                l.note.is_none()
                    && l.path
                        .last()
                        .is_some_and(|s| label(s).to_lowercase().contains(&needle))
            });
            if let Some(path) = hit.map(|l| l.path) {
                self.cursor = path;
            }
        }
    }

    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// The node being evaluated, as a path under the root's name.
    #[must_use]
    pub fn evaluating(&self) -> Option<String> {
        self.current
            .as_deref()
            .map(|p| ByFile::asking(&self.what, p).unwrap_or_else(|| show_path(&self.name, p)))
    }

    /// The highlighted node, as a path under the root's name.
    #[must_use]
    pub fn selected(&self) -> String {
        self.visible().map_or_else(
            || "no loaded name matches".to_owned(),
            |p| show_path(&self.name, &p),
        )
    }

    /// Moves the cursor `by` rows, stopping at either end.
    pub fn move_by(&mut self, by: isize) {
        if let Some(files) = &mut self.by_file {
            files.move_by(by);
            return;
        }
        self.goto = None;
        let paths = self.paths();
        if paths.is_empty() {
            return;
        }
        let at = position(&paths, &self.cursor);
        let to = at.saturating_add_signed(by).min(paths.len() - 1);
        self.cursor.clone_from(&paths[to]);
        self.notice = None;
    }

    pub fn first(&mut self) {
        self.move_by(isize::MIN);
    }

    pub fn last(&mut self) {
        self.move_by(isize::MAX);
    }

    /// The rows to draw.
    #[must_use]
    pub fn rows(&self) -> Rows {
        let lines = self.lines();
        let nodes: Vec<Path> = lines
            .iter()
            .filter(|l| l.note.is_none())
            .map(|l| l.path.clone())
            .collect();
        let on = nodes.get(position(&nodes, &self.cursor));
        let cursor = lines
            .iter()
            .position(|l| l.note.is_none() && Some(&l.path) == on)
            .unwrap_or(0);
        let rows = lines.into_iter().map(|l| self.row(&l)).collect();
        Rows { rows, cursor }
    }

    fn lines(&self) -> Vec<Line<'_>> {
        let mut out = Vec::new();
        let filter = self.filter.to_lowercase();
        walk(&self.root, &mut Vec::new(), &filter, false, &mut out);
        out
    }

    fn row(&self, line: &Line<'_>) -> Row {
        if let Some(note) = &line.note {
            return Row {
                depth: line.path.len() + 1,
                label: String::new(),
                kind: RowKind::Note,
                open: false,
                summary: note.clone(),
                detail: Vec::new(),
            };
        }
        let node = line.node;
        let label = line.path.last().map_or_else(|| self.name.clone(), label);
        let secret = node.secret;
        let revealed = node.revealed;
        let (kind, summary, detail) = match &node.state {
            State::Unevaluated => (RowKind::Waiting, String::new(), Vec::new()),
            State::Queued => (RowKind::Waiting, "…".to_owned(), Vec::new()),
            State::Evaluating => (RowKind::Waiting, "evaluating…".to_owned(), Vec::new()),
            State::Failed(_) if secret && !revealed => (
                RowKind::Error,
                "error (hidden, v shows it)".to_owned(),
                vec![HIDDEN_ERROR.to_owned()],
            ),
            State::GivenUp => (
                RowKind::Waiting,
                "given up (r tries again)".to_owned(),
                Vec::new(),
            ),
            State::Failed(why) => {
                let detail: Vec<String> = why.lines().map(str::to_owned).collect();
                // Nix says what went wrong on its `error:` line, and where on the ones after.
                let short = detail
                    .iter()
                    .find(|l| l.starts_with("error:") && l.len() > "error:".len())
                    .or_else(|| detail.first())
                    .cloned()
                    .unwrap_or_else(|| "error".to_owned());
                (RowKind::Error, short, detail)
            }
            State::Done(value) => describe(value),
        };
        Row {
            depth: line.path.len(),
            label,
            kind,
            open: line.open,
            summary,
            detail,
        }
    }
}

fn label(segment: &Segment) -> String {
    match segment {
        Segment::Attr(a) => shown_name(a),
        Segment::Index(i) => format!("[{i}]"),
    }
}

/// Where the cursor is among `paths` (which holds the root): itself, or its nearest ancestor.
fn position(paths: &[Path], cursor: &[Segment]) -> usize {
    (0..=cursor.len())
        .rev()
        .find_map(|n| paths.iter().position(|p| p.as_slice() == &cursor[..n]))
        .unwrap_or(0)
}

/// Appends `node`'s lines. With a filter, only what matched, the way to it and, `under` an open
/// node that matched, everything open. Returns whether anything here matched.
fn walk<'a>(
    node: &'a Node,
    path: &mut Path,
    filter: &str,
    under: bool,
    out: &mut Vec<Line<'a>>,
) -> bool {
    let at = out.len();
    out.push(Line {
        path: path.clone(),
        node,
        note: None,
        open: false,
    });
    let filtering = !filter.is_empty();
    let mut matched = filtering
        && path
            .last()
            .is_some_and(|s| label(s).to_lowercase().contains(filter));
    let all = filtering && node.open && (matched || under);
    if node.open || filtering {
        for (segment, child) in &node.children {
            path.push(segment.clone());
            matched |= walk(child, path, filter, all, out);
            path.pop();
        }
        if !filtering || all {
            let cut = match &node.state {
                State::Done(Value::Set { total, names }) => total.saturating_sub(names.len()),
                State::Done(Value::List { total }) => total.saturating_sub(node.children.len()),
                _ => 0,
            };
            if cut > 0 {
                out.push(Line {
                    path: path.clone(),
                    node,
                    note: Some(format!("… {cut} more not shown")),
                    open: false,
                });
            }
        }
    }
    let below = out.len() > at + 1;
    if let Some(line) = out.get_mut(at) {
        line.open = node.has_children() && if filtering { below } else { node.open };
    }
    if filtering && !matched && !under {
        out.truncate(at);
    }
    matched
}

fn describe(value: &Value) -> (RowKind, String, Vec<String>) {
    let leaf = |summary: String| (RowKind::Leaf, summary.clone(), vec![summary]);
    match value {
        Value::Set { total, .. } => (RowKind::Branch, format!("{{{total}}}"), Vec::new()),
        Value::List { total } => (RowKind::Branch, format!("[{total}]"), Vec::new()),
        Value::Str { bytes, text } => {
            let mut detail: Vec<String> = text.split('\n').map(str::to_owned).collect();
            let cut = *bytes > STRING_BYTES;
            let mut summary = format!("\"{}\"", detail.join("⏎"));
            if cut {
                let note = format!("… (cut, {bytes} bytes)");
                summary.push_str(&note);
                detail.push(note);
            }
            (RowKind::Leaf, summary, detail)
        }
        Value::Scalar(text) | Value::Path(text) => leaf(text.clone()),
        Value::Function => leaf("«function»".to_owned()),
        // A node's state never holds one: it is the panel's.
        Value::Origin(_)
        | Value::Files(_)
        | Value::FileRows(_)
        | Value::Marked(_)
        | Value::Compared(_) => leaf(String::new()),
        Value::Derivation(name) => leaf(format!("«derivation {name}»")),
        Value::Withheld => (
            RowKind::Hidden,
            "hidden (v shows it)".to_owned(),
            Vec::new(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(value: &str) -> Value {
        Value::Origin(Box::new(origin::Origin {
            meta: Some(Ok(Some(origin::Meta {
                loc: vec![value.to_owned()],
                used: 0,
                ..origin::Meta::default()
            }))),
            ..origin::Origin::default()
        }))
    }

    fn panel_text(tree: &Tree) -> String {
        let lines = tree.panel().map(|p| p.lines).unwrap_or_default();
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn an_answer_asked_for_before_v_is_not_taken() {
        let mut tree = holding("password");
        tree.answered(Ok(Value::Withheld));
        tree.move_by(1);
        tree.open_panel();
        assert!(tree.next_request().is_some());
        tree.panel_reveal();
        tree.answered(Ok(found("stale")));
        assert!(!panel_text(&tree).contains("stale"));
        assert_eq!(
            tree.next_request(),
            Some((vec![Segment::Attr("password".to_owned())], true))
        );
    }

    #[test]
    fn an_edited_flake_asks_the_panel_again() {
        let answer = |repl, fingerprint: &str, node| Answer {
            source: None,
            node: Ok(node),
            loaded: Some(Loaded {
                repl,
                fingerprint: Some(fingerprint.to_owned()),
            }),
        };
        let mut tree = Tree::new("config");
        tree.next_request();
        tree.receive(answer(
            1,
            "a",
            Value::Set {
                total: 0,
                names: Vec::new(),
            },
        ));
        tree.open_panel();
        tree.next_request();
        tree.receive(answer(1, "a", found("before")));
        assert!(panel_text(&tree).contains("before"));
        tree.panel_again();
        tree.next_request();
        tree.receive(answer(2, "b", found("after")));
        assert!(!panel_text(&tree).contains("after"));
        assert!(tree.next_request().is_some() && tree.asking_panel());
    }

    /// A tree whose root holds `name`, its first child being evaluated.
    fn holding(name: &str) -> Tree {
        let mut tree = Tree::new("config");
        tree.next_request();
        tree.answered(Ok(Value::Set {
            total: 1,
            names: vec![name.to_owned()],
        }));
        tree.next_request();
        tree
    }

    #[test]
    fn a_derivation_under_a_secret_name_is_not_kept() {
        let mut tree = holding("password");
        tree.answered(Ok(Value::Derivation("HUNTER".to_owned())));
        let rows = tree.rows().rows;
        assert_eq!(rows[1].kind, RowKind::Hidden);
        assert!(!rows.iter().any(|r| r.summary.contains("HUNTER")));
    }

    #[test]
    fn r_above_the_node_being_evaluated_gives_it_up() {
        let mut tree = holding("a");
        assert!(tree.busy());
        tree.again();
        assert!(!tree.busy(), "what ran below is given up");
        assert_eq!(tree.next_request(), Some((Vec::new(), true)));
    }

    #[test]
    fn a_backslash_in_a_name_cannot_pass_for_an_escape() {
        let shown = |name: &str| show_path("c", &[Segment::Attr(name.to_owned())]);
        assert_ne!(shown("a\nb"), shown("a\\nb"));
        assert_eq!(shown("a\\nb"), r#"c."a\\nb""#);
    }

    #[test]
    fn a_reload_hides_a_revealed_secret_again() {
        let answer = |repl, fingerprint: &str, node| Answer {
            source: None,
            node: Ok(node),
            loaded: Some(Loaded {
                repl,
                fingerprint: Some(fingerprint.to_owned()),
            }),
        };
        let mut tree = Tree::new("config");
        tree.next_request();
        tree.receive(answer(1, "a", set_of(&["password"])));
        tree.next_request();
        tree.receive(answer(1, "a", Value::Withheld));
        tree.move_by(1);
        tree.open_panel();
        tree.panel_reveal();
        assert!(tree.next_request().is_some_and(|(_, reveal)| reveal));
        tree.receive(answer(2, "b", found("new")));
        // The root comes back first.
        let asked: Vec<bool> = std::iter::from_fn(|| {
            let (path, reveal) = tree.next_request()?;
            tree.receive(answer(2, "b", set_of(&["password"])));
            Some((path, reveal))
        })
        .take(2)
        .filter(|(path, _)| !path.is_empty())
        .map(|(_, reveal)| reveal)
        .collect();
        assert_eq!(asked, [false]);
    }

    fn set_of(names: &[&str]) -> Value {
        Value::Set {
            total: names.len(),
            names: names.iter().map(|n| (*n).to_owned()).collect(),
        }
    }

    #[test]
    fn a_panels_error_keeps_its_indentation() {
        let mut tree = Tree::new("config");
        tree.next_request();
        tree.answered(Ok(set_of(&["a"])));
        tree.move_by(1);
        tree.open_panel();
        tree.next_request();
        tree.answered(Err("error: boom\n  at /nix/store/x:1:1:".to_owned()));
        let lines: Vec<String> = tree
            .panel()
            .map(|p| p.lines)
            .unwrap_or_default()
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(lines, ["error: boom", "  at /nix/store/x:1:1:"]);
    }

    fn rows_of(paths: &[&[&str]]) -> Value {
        Value::FileRows(Box::new(FileRows {
            modules: 1,
            rows: paths
                .iter()
                .map(|p| files::RowFound {
                    path: p.iter().map(|n| (*n).to_owned()).collect(),
                    found: files::Found::Option,
                })
                .collect(),
            ..FileRows::default()
        }))
    }

    /// A tree with the files of a panel that knows one definition, opened on its rows.
    fn on_rows(paths: &[&[&str]]) -> Tree {
        let mut tree = Tree::new("config");
        tree.next_request();
        tree.answered(Ok(set_of(&["a"])));
        tree.next_request();
        tree.answered(Ok(set_of(&["b", "e"])));
        tree.move_by(1);
        tree.open_panel();
        tree.next_request();
        tree.answered(Ok(Value::Origin(Box::new(origin::Origin {
            winners: Some(Ok(vec!["/f.nix".to_owned()])),
            ..origin::Origin::default()
        }))));
        tree.open_files();
        assert!(tree.in_files());
        assert!(tree.next_request().is_some());
        assert_eq!(tree.what(), &What::FileRows("/f.nix".to_owned()));
        tree.answered(Ok(rows_of(paths)));
        tree
    }

    #[test]
    fn esc_goes_back_a_step_at_a_time() {
        let mut tree = on_rows(&[&["a", "b"]]);
        tree.open_panel();
        assert!(tree.has_panel() && tree.files().is_some());
        tree.close_panel();
        assert!(tree.in_files());
        tree.back();
        // Opened from the panel on its one file: back to that panel.
        assert!(tree.files().is_none() && tree.has_panel());
        tree.close_panel();
        assert!(!tree.has_panel());
    }

    #[test]
    fn f_over_a_rows_panel_comes_back_to_those_rows() {
        let mut tree = on_rows(&[&["a", "b"]]);
        tree.open_panel();
        while tree.next_request().is_some() {
            if tree.asking_panel() {
                tree.answered(Ok(Value::Origin(Box::new(origin::Origin {
                    winners: Some(Ok(vec!["/g.nix".to_owned()])),
                    ..origin::Origin::default()
                }))));
                break;
            }
            tree.answered(Err("no".to_owned()));
        }
        tree.open_files();
        assert_eq!(
            tree.files().map(|f| f.title),
            Some("set by /g.nix".to_owned())
        );
        tree.back();
        tree.close_panel();
        assert_eq!(
            tree.files().map(|f| f.title),
            Some("set by /f.nix".to_owned())
        );
    }

    #[test]
    fn enter_on_a_row_opens_what_leads_to_it() {
        let mut tree = on_rows(&[&["a", "c", "d"]]);
        tree.choose();
        assert!(tree.files().is_none() && !tree.has_panel());
        // `a` is known to hold `b` only.
        assert_eq!(tree.notice(), Some("config.a.c.d is not there"));
        assert_eq!(tree.selected(), "config.a");

        let mut tree = on_rows(&[&["a", "b", "d"]]);
        while tree.next_request().is_some() {
            assert!(matches!(tree.what(), What::FileRow(_)));
            tree.answered(Err("no".to_owned()));
        }
        tree.choose();
        assert_eq!(
            tree.next_request(),
            Some((vec![attr("a"), attr("b")], true))
        );
        tree.answered(Ok(set_of(&["d"])));
        assert_eq!(tree.selected(), "config.a.b.d");
        // What was opened on the way shows all it holds, as if opened by hand.
        let mut then = Vec::new();
        while let Some((path, _)) = tree.next_request() {
            then.push(path);
            tree.answered(Ok(Value::Scalar("1".to_owned())));
        }
        assert!(then.contains(&vec![attr("a"), attr("e")]), "{then:?}");
    }

    #[test]
    fn p_goes_before_any_waiting_mark() {
        let mut tree = on_rows(&[&["a", "b"], &["a", "c"]]);
        tree.next_request();
        assert!(matches!(tree.what(), What::FileRow(_)));
        tree.open_panel();
        let waiting = tree.panel().map(|p| p.lines).unwrap_or_default();
        assert!(waiting.iter().any(|l| l.text.contains("row being marked")));
        tree.answered(Err("no".to_owned()));
        tree.next_request();
        assert!(tree.asking_panel());
    }

    #[test]
    fn enter_leaves_no_panel_behind() {
        let mut tree = on_rows(&[&["a", "b"]]);
        tree.choose();
        while tree.next_request().is_some() {
            tree.answered(Ok(Value::Scalar("1".to_owned())));
        }
        tree.open_files();
        tree.back();
        assert!(tree.files().is_none() && !tree.has_panel());
    }

    #[test]
    fn a_secret_rows_error_is_hidden() {
        let mut tree = on_rows(&[&["password"]]);
        tree.next_request();
        tree.answered(Err("HUNTER".to_owned()));
        let note = tree.files().and_then(|f| f.lines.first().cloned());
        let note = note.map(|l| l.note).unwrap_or_default();
        assert!(note.contains(HIDDEN_ERROR), "{note}");
        assert!(!note.contains("HUNTER"), "{note}");
    }

    #[test]
    fn closing_a_tree_node_does_not_give_up_a_mark() {
        let mut tree = on_rows(&[&["a", "b"]]);
        tree.next_request();
        tree.open();
        tree.close();
        assert!(tree.busy());
    }

    #[test]
    fn a_reload_leaves_a_file_that_may_be_gone() {
        let mut tree = on_rows(&[&["a", "b"]]);
        tree.reload();
        assert!(tree.files().is_none(), "opened directly: there is no list");

        let mut tree = Tree::new("config");
        tree.open_files();
        tree.reload();
        assert!(tree.in_files());
    }

    #[test]
    fn leaving_a_list_still_being_found_gives_it_up_and_a_mark_runs_on() {
        let mut tree = Tree::new("config");
        tree.next_request();
        tree.answered(Ok(set_of(&[])));
        tree.open_files();
        tree.next_request();
        tree.back();
        assert!(!tree.busy() && tree.files().is_none());

        let mut tree = on_rows(&[&["a", "b"]]);
        tree.next_request();
        tree.back();
        assert!(tree.busy());
    }

    #[test]
    fn a_secrets_panel_drops_what_was_not_asked_for() {
        let mut tree = Tree::new("config");
        tree.next_request();
        tree.answered(Ok(Value::Set {
            total: 1,
            names: vec!["password".to_owned()],
        }));
        tree.move_by(1);
        tree.open_panel();
        assert_eq!(
            tree.next_request(),
            Some((vec![Segment::Attr("password".to_owned())], false))
        );
        assert!(tree.asking_panel());
        // An evaluator that sent the value all the same.
        tree.answered(Ok(Value::Origin(Box::new(origin::Origin {
            meta: Some(Ok(Some(origin::Meta {
                loc: vec!["password".to_owned()],
                used: 1,
                ..origin::Meta::default()
            }))),
            winners: Some(Ok(vec!["a.nix".to_owned()])),
            winner_values: Some(Ok(vec!["HUNTER".to_owned()])),
            ..origin::Origin::default()
        }))));
        let lines = tree.panel().map(|p| p.lines).unwrap_or_default();
        assert!(lines.iter().any(|l| l.text.contains("a.nix")));
        assert!(!lines.iter().any(|l| l.text.contains("HUNTER")));
    }

    #[expect(clippy::unnecessary_wraps, reason = "what `answered` takes")]
    fn set(names: &[&str]) -> Result<Value, String> {
        Ok(Value::Set {
            total: names.len(),
            names: names.iter().map(|n| (*n).to_owned()).collect(),
        })
    }

    #[expect(clippy::unnecessary_wraps, reason = "what `answered` takes")]
    fn text(s: &str) -> Result<Value, String> {
        Ok(Value::Str {
            bytes: s.len(),
            text: s.to_owned(),
        })
    }

    fn attr(s: &str) -> Segment {
        Segment::Attr(s.to_owned())
    }

    fn summaries(t: &Tree) -> Vec<(String, String)> {
        t.rows()
            .rows
            .into_iter()
            .map(|r| (r.label, r.summary))
            .collect()
    }

    /// config { a = "x"; boom; services { n = 1 }; password }
    fn loaded() -> Tree {
        let mut t = Tree::new("config");
        assert_eq!(t.next_request(), Some((vec![], true)));
        t.answered(set(&["a", "boom", "password", "services"]));
        assert_eq!(t.next_request(), Some((vec![attr("a")], true)));
        t.answered(text("x"));
        assert_eq!(t.next_request(), Some((vec![attr("boom")], true)));
        t.answered(Err("error: boom\n at x".to_owned()));
        assert_eq!(t.next_request(), Some((vec![attr("password")], false)));
        t.answered(Ok(Value::Withheld));
        assert_eq!(t.next_request(), Some((vec![attr("services")], true)));
        t.answered(set(&["n"]));
        assert_eq!(t.next_request(), None);
        t
    }

    #[test]
    fn opening_evaluates_children_one_at_a_time_and_an_error_stays_in_place() {
        let t = loaded();
        assert_eq!(
            summaries(&t),
            [
                ("config", "{4}"),
                ("a", "\"x\""),
                ("boom", "error: boom"),
                ("password", "hidden (v shows it)"),
                ("services", "{1}"),
            ]
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
        );
    }

    #[test]
    fn a_closed_set_is_not_evaluated_until_opened() {
        let mut t = loaded();
        t.last();
        t.open();
        assert_eq!(
            t.next_request(),
            Some((vec![attr("services"), attr("n")], true))
        );
        t.answered(Ok(Value::Scalar("1".to_owned())));
        t.close();
        assert_eq!(t.rows().rows.len(), 5);
        t.close();
        assert_eq!(t.selected(), "config");
    }

    #[test]
    fn closing_drops_what_was_waiting() {
        let mut t = Tree::new("config");
        t.next_request();
        t.answered(set(&["a", "b"]));
        t.close();
        assert_eq!(t.next_request(), None);
        t.open();
        assert_eq!(t.next_request(), Some((vec![attr("a")], true)));
    }

    #[test]
    fn a_secret_is_fetched_only_when_asked_and_forgotten_when_hidden() {
        let mut t = loaded();
        t.move_by(3);
        t.reveal();
        assert_eq!(t.next_request(), Some((vec![attr("password")], true)));
        t.answered(text("hunter2"));
        assert_eq!(summaries(&t)[3].1, "\"hunter2\"");
        assert!(!format!("{t:?} {:?}", t.rows()).contains("hunter2"));
        t.reveal();
        assert_eq!(summaries(&t)[3].1, "hidden (v shows it)");
        assert!(matches!(
            t.node(&[attr("password")]).map(|n| &n.state),
            Some(State::Done(Value::Withheld))
        ));
    }

    #[test]
    fn a_secret_hidden_or_asked_for_while_in_flight_ends_as_asked() {
        let mut t = loaded();
        t.move_by(3);
        t.reveal();
        t.next_request();
        t.reveal();
        t.answered(text("hunter2"));
        assert!(matches!(
            t.node(&[attr("password")]).map(|n| &n.state),
            Some(State::Done(Value::Withheld))
        ));

        t.again();
        assert_eq!(t.next_request(), Some((vec![attr("password")], false)));
        t.reveal();
        t.answered(Ok(Value::Withheld));
        assert_eq!(t.next_request(), Some((vec![attr("password")], true)));
    }

    #[test]
    fn names_that_look_secret_include_what_is_below_them() {
        for name in [
            "password",
            "hashedPassword",
            "client_secret",
            "apiToken",
            "private-key",
            "PresharedKeyFile",
        ] {
            assert!(looks_secret(name), "{name}");
        }
        assert!(!looks_secret("publicKey"));
        assert!(secret_path(&[
            attr("secrets"),
            attr("x"),
            Segment::Index(0)
        ]));
    }

    #[test]
    fn filtering_shows_matches_and_the_way_to_them() {
        let mut t = loaded();
        t.last();
        t.open();
        t.next_request();
        t.answered(Ok(Value::Scalar("1".to_owned())));
        t.first();
        t.close();
        t.set_filter("N");
        let labels: Vec<String> = t.rows().rows.into_iter().map(|r| r.label).collect();
        assert_eq!(labels, ["config", "services", "n"]);
        assert_eq!(t.selected(), "config.services.n");
        t.set_filter("zzz");
        assert_eq!(t.rows().rows, []);
    }

    /// The path the next request is for.
    fn next(t: &mut Tree) -> String {
        t.next_request()
            .map_or_else(String::new, |(p, _)| show_path("", &p))
    }

    #[test]
    fn secret_names() {
        for name in [
            "psk",
            "pskRaw",
            "credential",
            "credentialsFile",
            "accessKey",
            "access_key_id",
            "cookie",
            "pass",
            "passFile",
            "smtpPass",
            "smtp_pass",
            "SMTP-PASS",
            "userpass",
            "dbpass",
            "dbPassFile",
            "pw",
            "userPw",
            "root_pw",
        ] {
            assert!(looks_secret(name), "{name}");
        }
        for name in [
            "passthru",
            "bypass",
            "compass",
            "passive",
            "bypassCache",
            "compassUrl",
            "publicKey",
            "access",
            "keyFile",
            "trespass",
            "bypass_cache",
            "pwd",
            "pwm",
        ] {
            assert!(!looks_secret(name), "{name}");
        }
    }

    #[test]
    fn the_node_opened_last_goes_first_and_one_asked_by_hand_before_it() {
        let mut t = Tree::new("c");
        t.next_request();
        t.answered(set(&["big", "small"]));
        next(&mut t);
        t.answered(set(&["x", "y"]));
        next(&mut t);
        t.answered(set(&["m", "n"]));
        // `big` was opened first: nothing is open in it yet.
        t.move_by(1);
        t.open();
        t.move_by(3);
        assert_eq!(t.selected(), "c.small");
        t.open();
        assert_eq!(next(&mut t), ".small.m");
        t.answered(text("1"));
        // Opened again: its waiting children come to the front.
        t.first();
        t.move_by(1);
        t.open();
        assert_eq!(next(&mut t), ".big.x");
        t.answered(text("1"));
        t.last();
        t.again();
        assert_eq!(next(&mut t), ".small.n");
    }

    #[test]
    fn children_of_a_later_open_overtake_and_a_node_asked_for_overtakes_both() {
        let mut t = Tree::new("c");
        t.next_request();
        t.answered(set(&["a", "b"]));
        next(&mut t);
        t.answered(set(&["x", "y"]));
        next(&mut t);
        t.answered(set(&["m", "n"]));
        t.first();
        t.move_by(1);
        t.open();
        t.last();
        t.open();
        assert_eq!(next(&mut t), ".b.m");
        t.answered(text("1"));
        t.first();
        t.move_by(2);
        assert_eq!(t.selected(), "c.a.x");
        t.move_by(1);
        t.again();
        assert_eq!(next(&mut t), ".a.y");
    }

    #[test]
    fn a_filter_shows_what_is_open_under_a_match() {
        let mut t = loaded();
        t.set_filter("services");
        t.open();
        t.next_request();
        t.answered(Ok(Value::Scalar("1".to_owned())));
        let labels: Vec<String> = t.rows().rows.into_iter().map(|r| r.label).collect();
        assert_eq!(labels, ["config", "services", "n"]);
    }

    #[test]
    fn keys_act_on_the_highlighted_row_and_on_nothing_without_one() {
        let mut t = loaded();
        t.move_by(3);
        assert_eq!(t.selected(), "config.password");
        t.set_filter("zzz");
        assert_eq!(t.rows().rows, []);
        t.reveal();
        t.again();
        t.open();
        t.close();
        t.move_by(1);
        assert_eq!(t.next_request(), None);
        // A match elsewhere: the key acts there, not on the row out of sight.
        t.set_filter("boom");
        assert_eq!(t.selected(), "config.boom");
        t.set_filter("");
        t.move_by(2);
        t.set_filter("a");
        let rows = t.rows();
        assert_eq!(rows.rows[rows.cursor].label, "a");
        t.reveal();
        t.again();
        assert_eq!(next(&mut t), ".a");
    }

    #[test]
    fn the_error_of_a_secret_is_not_kept_until_asked_for() {
        let mut t = loaded();
        t.move_by(3);
        t.again();
        t.next_request();
        t.answered(Err("error: LEAK".to_owned()));
        let shows = |t: &Tree| {
            t.rows()
                .rows
                .iter()
                .any(|r| r.summary.contains("LEAK") || r.detail.iter().any(|l| l.contains("LEAK")))
        };
        assert!(!shows(&t));
        assert!(matches!(
            t.node(&[attr("password")]).map(|n| &n.state),
            Some(State::Failed(why)) if why == HIDDEN_ERROR
        ));
        // `v` asks again, and shows what comes.
        t.reveal();
        assert_eq!(t.next_request(), Some((vec![attr("password")], true)));
        t.answered(Err("error: LEAK".to_owned()));
        assert!(shows(&t));
        t.reveal();
        assert!(!shows(&t));
    }

    #[test]
    fn error_text_is_made_safe_on_arrival() {
        let mut t = loaded();
        t.move_by(1);
        t.again();
        t.next_request();
        t.answered(Err("error: \u{1b}[2Jbad\u{202e}\n  in\u{7}".to_owned()));
        let row = t.rows().rows[1].clone();
        assert_eq!(row.summary, "error: bad");
        assert_eq!(row.detail, ["error: bad", "  in"]);
    }

    #[test]
    fn a_multi_line_string_keeps_its_indentation() {
        let mut t = loaded();
        t.move_by(1);
        t.again();
        t.next_request();
        t.answered(text("a {\n  b\u{1b}[2J\n}"));
        assert_eq!(t.rows().rows[1].detail, ["a {", "  b", "}"]);
    }

    #[test]
    fn v_on_a_set_marks_nothing_revealed() {
        let mut t = Tree::new("c");
        t.next_request();
        t.answered(set(&["secrets"]));
        t.next_request();
        t.answered(set(&[]));
        t.last();
        t.reveal();
        t.again();
        assert_eq!(t.next_request(), Some((vec![attr("secrets")], false)));
    }

    #[test]
    fn evaluating_again_forgets_the_children_it_had() {
        let mut t = loaded();
        t.again();
        assert_eq!(t.rows().rows.len(), 1);
        t.next_request();
        t.answered(set(&["a"]));
        assert_eq!(next(&mut t), ".a");
    }

    #[test]
    fn closing_the_parent_of_a_running_node_gives_it_up() {
        let mut t = Tree::new("c");
        t.next_request();
        t.answered(set(&["a", "b"]));
        next(&mut t);
        assert!(t.busy());
        t.close();
        assert!(!t.busy());
        assert_eq!(t.next_request(), None);
        t.open();
        assert_eq!(t.rows().rows[1].summary, "given up (r tries again)");
        assert_eq!(next(&mut t), ".b");
        t.give_up();
        t.move_by(1);
        t.again();
        assert_eq!(next(&mut t), ".a");
    }

    fn from(repl: u32, print: Option<&str>, node: Result<Value, String>) -> Answer {
        Answer {
            source: None,
            node,
            loaded: Some(Loaded {
                repl,
                fingerprint: print.map(str::to_owned),
            }),
        }
    }

    #[test]
    fn a_new_evaluator_reloads_unless_the_flake_is_certainly_the_same() {
        let open_services = |print: Option<&str>| {
            let mut t = Tree::new("c");
            t.next_request();
            t.receive(from(1, print, set(&["services", "z"])));
            t.next_request();
            t.receive(from(1, print, set(&["n"])));
            t.next_request();
            t.receive(from(1, print, text("z")));
            t.move_by(1);
            t.open();
            t.next_request();
            t.receive(from(1, print, text("old")));
            t.last();
            t.again();
            t.next_request();
            t
        };
        let mut same = open_services(Some("a"));
        same.receive(from(2, Some("a"), text("new z")));
        assert_eq!(same.notice(), None);
        assert_eq!(same.next_request(), None);
        for (before, after) in [(Some("a"), Some("b")), (Some("a"), None), (None, None)] {
            let mut t = open_services(before);
            t.receive(from(2, after, text("new z")));
            assert!(t.notice().is_some(), "{before:?} {after:?}");
            assert_eq!(t.next_request(), Some((vec![], true)));
            t.receive(from(2, after, set(&["services", "z"])));
            // `services` was open: it stays open and its children are asked for again.
            assert_eq!(next(&mut t), ".services");
            t.receive(from(2, after, set(&["n"])));
            let mut asked = vec![next(&mut t)];
            t.receive(from(2, after, text("new")));
            asked.push(next(&mut t));
            asked.sort();
            assert_eq!(asked, [".services.n", ".z"]);
        }
    }

    #[test]
    fn evaluating_again_drops_the_old_children() {
        let mut t = loaded();
        t.again();
        assert_eq!(t.next_request(), Some((vec![], true)));
        t.answered(set(&["z"]));
        assert_eq!(t.next_request(), Some((vec![attr("z")], true)));
    }

    #[test]
    fn long_lists_and_strings_show_the_cut() {
        let mut t = Tree::new("config");
        t.next_request();
        t.answered(Ok(Value::List { total: 1000 }));
        let rows = t.rows().rows;
        assert_eq!(rows.len(), LIST_SHOWN + 2);
        assert_eq!(rows.last().unwrap().summary, "… 800 more not shown");
        t.last();
        assert_eq!(t.selected(), "config[199]");

        let long = describe(&Value::Str {
            bytes: 5000,
            text: "a\nb".to_owned(),
        });
        assert_eq!(long.1, "\"a⏎b\"… (cut, 5000 bytes)");
    }

    #[test]
    fn depth_is_bounded() {
        let mut t = Tree::new("config");
        for _ in 0..MAX_DEPTH + 5 {
            if t.next_request().is_some() {
                t.answered(set(&["x"]));
            }
            t.last();
            t.open();
        }
        assert_eq!(t.rows().rows.len(), MAX_DEPTH + 1);
    }

    #[test]
    fn hostile_text_is_made_safe() {
        let mut t = Tree::new("config");
        t.next_request();
        t.answered(set(&["a\u{1b}[2J", "b.c"]));
        t.next_request();
        t.answered(text("\u{1b}]0;title\u{7}ok\u{202e}"));
        let rows = t.rows().rows;
        assert_eq!(rows[1].label, "\"a\"");
        assert_eq!(rows[1].summary, "\"ok\"");
        assert_eq!(rows[2].label, "\"b.c\"");
    }

    #[test]
    fn answers_parse() {
        assert!(matches!(
            parse_answer(r#"{"t":"set","n":1}"#, r#"["a"]"#),
            Ok(Value::Set { total: 1, .. })
        ));
        assert_eq!(
            parse_answer(r#"{"t":"string","hidden":true}"#, ""),
            Ok(Value::Withheld)
        );
        assert!(parse_answer("nonsense", "").is_err());
    }
}
