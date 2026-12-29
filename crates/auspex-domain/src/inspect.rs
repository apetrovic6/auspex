//! The config inspector's tree (`i`): what is loaded, what is open, where the cursor is, what
//! to evaluate next, and which values are kept back because their name looks secret.
//!
//! Nothing here evaluates. [`Tree::next_request`] says which node the evaluator should look at
//! and [`Tree::answered`] takes what it found, one node at a time, so an option that throws
//! marks its own node and nothing else.
//!
//! Values are never printed by [`std::fmt::Debug`]: they can hold secrets, and a `Debug` of the
//! core's model or of an event is the one way a value could reach a log by accident.

use std::collections::VecDeque;
use std::fmt;

use serde_json::Value as Json;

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
}

impl Answer {
    /// An answer that is only a failure.
    #[must_use]
    pub fn failed(why: impl Into<String>) -> Self {
        Self {
            source: None,
            node: Err(why.into()),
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

/// Whether a name looks like it holds a secret.
#[must_use]
pub fn looks_secret(name: &str) -> bool {
    let plain: String = name
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' ' | '.'))
        .flat_map(char::to_lowercase)
        .collect();
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "privatekey",
        "presharedkey",
        "apikey",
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
            sanitize_line(&name.replace('\n', "\\n").replace('"', "\\\""))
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
}

#[derive(Clone, Default)]
struct Node {
    state: State,
    open: bool,
    revealed: bool,
    children: Vec<(Segment, Self)>,
}

impl Node {
    fn child(&self, segment: &Segment) -> Option<&Self> {
        self.children
            .iter()
            .find(|(s, _)| s == segment)
            .map(|(_, n)| n)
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

/// The inspector's tree.
#[derive(Clone)]
pub struct Tree {
    name: String,
    root: Node,
    cursor: Path,
    filter: String,
    queue: VecDeque<Path>,
    current: Option<Path>,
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
            queue: VecDeque::from([Vec::new()]),
            current: None,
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
        while let Some(path) = self.queue.pop_front() {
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
            return Some((path, reveal));
        }
        None
    }

    /// What the evaluator found for the node [`Self::next_request`] named.
    pub fn answered(&mut self, result: Result<Value, String>) {
        let Some(path) = self.current.take() else {
            return;
        };
        let Some(node) = self.node_mut(&path) else {
            return;
        };
        let secret = secret_path(&path);
        let revealed = node.revealed;
        match result {
            // Hidden again while it was on its way: it is not kept.
            Ok(Value::Str { .. } | Value::Scalar(_) | Value::Path(_)) if secret && !revealed => {
                node.state = State::Done(Value::Withheld);
            }
            // Asked for while the answer without it was on its way: ask again.
            Ok(Value::Withheld) if revealed => {
                node.state = State::Done(Value::Withheld);
                self.want_first(&path);
                return;
            }
            Ok(value) => {
                let segments: Vec<Segment> = match &value {
                    Value::Set { names, .. } => names.iter().cloned().map(Segment::Attr).collect(),
                    Value::List { total } => {
                        (0..(*total).min(LIST_SHOWN)).map(Segment::Index).collect()
                    }
                    _ => Vec::new(),
                };
                let mut old = std::mem::take(&mut node.children);
                node.children = segments
                    .into_iter()
                    .map(|s| {
                        let kept = old
                            .iter_mut()
                            .find(|(o, _)| *o == s)
                            .map(|(_, n)| std::mem::take(n));
                        (s, kept.unwrap_or_default())
                    })
                    .collect();
                node.state = State::Done(value);
            }
            Err(why) => {
                node.children = Vec::new();
                node.state = State::Failed(why);
            }
        }
        if self.node(&path).is_some_and(|n| n.open) {
            self.want_children(&path);
        }
    }

    /// Queues the children of an open node that have not been looked at.
    fn want_children(&mut self, path: &[Segment]) {
        if path.len() >= MAX_DEPTH {
            return;
        }
        let Some(node) = self.node_mut(path) else {
            return;
        };
        let mut wanted = Vec::new();
        for (segment, child) in &mut node.children {
            if matches!(child.state, State::Unevaluated) {
                child.state = State::Queued;
                let mut p = path.to_vec();
                p.push(segment.clone());
                wanted.push(p);
            }
        }
        self.queue.extend(wanted);
    }

    /// Puts `path` in front of everything waiting.
    fn want_first(&mut self, path: &[Segment]) {
        if let Some(node) = self.node_mut(path)
            && !matches!(node.state, State::Evaluating)
        {
            node.state = State::Queued;
            self.queue.retain(|p| p != path);
            self.queue.push_front(path.to_vec());
        }
    }

    /// Enter: opens a set or list, or looks at a node that has not been looked at.
    pub fn open(&mut self) {
        let path = self.cursor.clone();
        if path.len() >= MAX_DEPTH {
            return;
        }
        let Some(node) = self.node_mut(&path) else {
            return;
        };
        node.open = true;
        match node.state {
            State::Unevaluated | State::Queued => self.want_first(&path),
            State::Done(_) => self.want_children(&path),
            State::Evaluating | State::Failed(_) => {}
        }
    }

    /// Left: closes an open node, or goes to the parent of a closed one.
    pub fn close(&mut self) {
        let path = self.cursor.clone();
        let Some(node) = self.node_mut(&path) else {
            return;
        };
        if node.open && node.has_children() {
            node.open = false;
            self.drop_queued(&path);
        } else {
            self.cursor.pop();
        }
    }

    /// Forgets what was queued under `path`.
    fn drop_queued(&mut self, path: &[Segment]) {
        let mut gone = Vec::new();
        self.queue.retain(|p| {
            let under = p.len() > path.len() && p.starts_with(path);
            if under {
                gone.push(p.clone());
            }
            !under
        });
        for p in gone {
            if let Some(node) = self.node_mut(&p) {
                node.state = State::Unevaluated;
            }
        }
    }

    /// `r`: evaluates the node under the cursor again, and what is open under it.
    pub fn again(&mut self) {
        let path = self.cursor.clone();
        if matches!(
            self.node(&path).map(|n| &n.state),
            Some(State::Evaluating) | None
        ) {
            return;
        }
        self.drop_queued(&path);
        if let Some(node) = self.node_mut(&path) {
            node.children = Vec::new();
        }
        self.want_first(&path);
    }

    /// `v`: shows a secret-looking leaf, or hides it again (and forgets its value).
    pub fn reveal(&mut self) {
        let path = self.cursor.clone();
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
            if matches!(node.state, State::Done(Value::Withheld)) {
                self.want_first(&path);
            }
        } else if matches!(node.state, State::Done(_)) {
            node.state = State::Done(Value::Withheld);
        }
    }

    /// `/`: shows the loaded nodes whose name contains `filter`, and the way to them.
    pub fn set_filter(&mut self, filter: &str) {
        filter.clone_into(&mut self.filter);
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
        self.current.as_deref().map(|p| show_path(&self.name, p))
    }

    /// The cursor's node, as a path under the root's name.
    #[must_use]
    pub fn selected(&self) -> String {
        show_path(&self.name, &self.cursor)
    }

    /// Moves the cursor `by` rows, stopping at either end.
    pub fn move_by(&mut self, by: isize) {
        let paths: Vec<Path> = self
            .lines()
            .into_iter()
            .filter(|l| l.note.is_none())
            .map(|l| l.path)
            .collect();
        let at = position(&paths, &self.cursor);
        let to = at.saturating_add_signed(by).min(paths.len() - 1);
        self.cursor.clone_from(&paths[to]);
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
        let on = &nodes[position(&nodes, &self.cursor)];
        let cursor = lines
            .iter()
            .position(|l| l.note.is_none() && &l.path == on)
            .unwrap_or(0);
        let rows = lines.into_iter().map(|l| self.row(&l)).collect();
        Rows { rows, cursor }
    }

    fn lines(&self) -> Vec<Line<'_>> {
        let mut out = Vec::new();
        let filter = self.filter.to_lowercase();
        walk(&self.root, &mut Vec::new(), &filter, &mut out);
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
        let secret = secret_path(&line.path);
        let revealed = node.revealed;
        let (kind, summary, detail) = match &node.state {
            State::Unevaluated => (RowKind::Waiting, String::new(), Vec::new()),
            State::Queued => (RowKind::Waiting, "…".to_owned(), Vec::new()),
            State::Evaluating => (RowKind::Waiting, "evaluating…".to_owned(), Vec::new()),
            State::Failed(_) if secret && !revealed => (
                RowKind::Error,
                "error (hidden, v shows it)".to_owned(),
                Vec::new(),
            ),
            State::Failed(why) => {
                let detail: Vec<String> = why
                    .lines()
                    .map(sanitize_line)
                    .filter(|l| !l.is_empty())
                    .collect();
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
            open: node.has_children() && (node.open || !self.filter.is_empty()),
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

/// Appends `node`'s lines. With a filter, whether anything here matched it.
fn walk<'a>(node: &'a Node, path: &mut Path, filter: &str, out: &mut Vec<Line<'a>>) -> bool {
    let at = out.len();
    out.push(Line {
        path: path.clone(),
        node,
        note: None,
    });
    let mut matched = !filter.is_empty()
        && path
            .last()
            .is_some_and(|s| label(s).to_lowercase().contains(filter));
    if node.open || !filter.is_empty() {
        for (segment, child) in &node.children {
            path.push(segment.clone());
            matched |= walk(child, path, filter, out);
            path.pop();
        }
        if filter.is_empty() {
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
                });
            }
        }
    }
    // The root stays, so there is always a row to be on.
    if !filter.is_empty() && !matched && !path.is_empty() {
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
            let mut detail: Vec<String> = text.split('\n').map(sanitize_line).collect();
            let cut = *bytes > STRING_BYTES;
            let mut summary = format!("\"{}\"", detail.join("⏎"));
            if cut {
                let note = format!("… (cut, {bytes} bytes)");
                summary.push_str(&note);
                detail.push(note);
            }
            (RowKind::Leaf, summary, detail)
        }
        Value::Scalar(text) | Value::Path(text) => leaf(sanitize_line(text)),
        Value::Function => leaf("«function»".to_owned()),
        Value::Derivation(name) => leaf(format!("«derivation {}»", sanitize_line(name))),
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
        assert_eq!(t.rows().rows.len(), 1);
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
