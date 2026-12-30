//! Where a value was set: what the panel (`p`) knows about one option, and how it says it.
//!
//! Each field was asked for on its own, so each is a result of its own: one that throws shows
//! its error and the others stay. A definition's value is a value: for a secret-looking path it
//! is not asked for until `v`, and [`Origin::withhold`] drops it again.
//!
//! [`std::fmt::Debug`] prints nothing: values and errors can hold secrets.

use std::fmt;

use serde_json::Value as Json;

use super::{Segment, show_path, shown_name};
use crate::text::sanitize_line;

/// What a field that was asked for gave: its answer, or why there is none.
pub type Field<T> = Result<T, String>;

/// The priority nix gives an option that nothing defines.
const UNDEFINED: i64 = 9999;
/// The priority of an option's own default.
const OPTION_DEFAULT: i64 = 1500;
/// The most of a description that is shown.
const DESCRIPTION_LINES: usize = 40;

/// A place an option is declared.
#[derive(Clone, PartialEq, Eq)]
pub struct Declaration {
    pub file: String,
    pub line: Option<u64>,
}

/// The option the node belongs to.
#[derive(Clone, Default, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "what nix says of one option")]
pub struct Meta {
    /// The option's full path, a name each.
    pub loc: Vec<String>,
    /// How many of the node's segments lead to the option: fewer than the node has, and the
    /// node is below it.
    pub used: usize,
    /// Whether the option is inside a submodule.
    pub submodule: bool,
    pub type_name: Option<String>,
    pub has_default: bool,
    pub has_default_text: bool,
    /// The option changes its value after merging, so what is defined is not what it holds.
    pub has_apply: bool,
    pub declarations: Vec<Declaration>,
}

/// One definition.
#[derive(Clone, PartialEq, Eq)]
pub struct Definition {
    pub file: String,
    pub priority: i64,
}

/// A definition of one entry below an option.
#[derive(Clone, PartialEq, Eq)]
pub struct EntryDefinition {
    pub file: String,
    /// The priority it had at the option and at each level below, outermost first. Nix settles
    /// them in that order, so the smallest wins.
    pub priorities: Vec<i64>,
}

/// What is known about the option above a node. A field that is `None` was not asked for.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Origin {
    /// `None` inside: no option lies on the way to the node.
    pub meta: Option<Field<Option<Meta>>>,
    /// The winning priority, and whether it is defined at all.
    pub state: Option<Field<(i64, bool)>>,
    /// The files of the winning definitions.
    pub winners: Option<Field<Vec<String>>>,
    pub winner_values: Option<Field<Vec<String>>>,
    /// The default's value, or the text of a computed one.
    pub default: Option<Field<String>>,
    pub description: Option<Field<String>>,
    /// Every definition found by going through the modules again, the winners among them.
    pub all: Option<Field<Vec<Definition>>>,
    /// The values of those of `all` that lost, in their order.
    pub loser_values: Option<Field<Vec<String>>>,
    /// The definitions of the entry the node is, below the option. `None` inside where the type
    /// does not settle priority entry by entry, or not in a way auspex knows.
    pub entry: Option<Field<Option<Vec<EntryDefinition>>>>,
    /// The values of `entry`, in its order.
    pub entry_values: Option<Field<Vec<String>>>,
    /// No option is on the way, and the node is a set of options.
    pub group: bool,
    /// Store paths that are certainly the fleet (its name empty) or a lock file input.
    pub roots: Vec<(String, String)>,
    /// Whether values were kept back.
    pub hidden: bool,
}

impl fmt::Debug for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Origin(..)")
    }
}

fn not_understood() -> String {
    "the evaluator's answer was not understood".to_owned()
}

fn string(v: &Json) -> Field<String> {
    v.as_str().map(str::to_owned).ok_or_else(not_understood)
}

fn list(json: &[u8]) -> Field<Vec<Json>> {
    serde_json::from_slice(json).map_err(|_| not_understood())
}

/// The option's description, as the evaluator writes it.
///
/// # Errors
///
/// When it is not what the evaluator writes.
pub fn parse_meta(json: &[u8]) -> Field<(Option<Meta>, bool)> {
    let v: Json = serde_json::from_slice(json).map_err(|_| not_understood())?;
    if v.get("none").and_then(Json::as_bool) == Some(true) {
        return Ok((None, v.get("group").and_then(Json::as_bool) == Some(true)));
    }
    let flag = |k: &str| v.get(k).and_then(Json::as_bool).unwrap_or(false);
    let array = |k: &str| v.get(k).and_then(Json::as_array).ok_or_else(not_understood);
    Ok((
        Some(Meta {
            loc: array("loc")?.iter().map(string).collect::<Field<_>>()?,
            used: v
                .get("used")
                .and_then(Json::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(not_understood)?,
            submodule: flag("sub"),
            type_name: v.get("type").and_then(Json::as_str).map(str::to_owned),
            has_default: flag("hasDefault"),
            has_default_text: flag("hasDefaultText"),
            declarations: array("decl")?
                .iter()
                .map(|d| {
                    Ok(Declaration {
                        file: string(d.get("file").unwrap_or(&Json::Null))?,
                        line: d.get("line").and_then(Json::as_u64),
                    })
                })
                .collect::<Field<_>>()?,
            has_apply: flag("hasApply"),
        }),
        false,
    ))
}

/// `{prio, defined}`.
///
/// # Errors
///
/// When it is not that.
pub fn parse_state(json: &[u8]) -> Field<(i64, bool)> {
    let v: Json = serde_json::from_slice(json).map_err(|_| not_understood())?;
    match (
        v.get("prio").and_then(Json::as_i64),
        v.get("defined").and_then(Json::as_bool),
    ) {
        (Some(prio), Some(defined)) => Ok((prio, defined)),
        _ => Err(not_understood()),
    }
}

/// A list of file names.
///
/// # Errors
///
/// When it is not one.
pub fn parse_files(json: &[u8]) -> Field<Vec<String>> {
    list(json)?.iter().map(string).collect()
}

/// A list of `{file, prio}`.
///
/// # Errors
///
/// When it is not one.
pub fn parse_definitions(json: &[u8]) -> Field<Vec<Definition>> {
    list(json)?
        .iter()
        .map(|d| {
            Ok(Definition {
                file: string(d.get("file").unwrap_or(&Json::Null))?,
                priority: d
                    .get("prio")
                    .and_then(Json::as_i64)
                    .ok_or_else(not_understood)?,
            })
        })
        .collect()
}

/// A list of `{file, prios}`, or `null`.
///
/// # Errors
///
/// When it is neither.
pub fn parse_entry(json: &[u8]) -> Field<Option<Vec<EntryDefinition>>> {
    let v: Json = serde_json::from_slice(json).map_err(|_| not_understood())?;
    if v.is_null() {
        return Ok(None);
    }
    v.as_array()
        .ok_or_else(not_understood)?
        .iter()
        .map(|d| {
            Ok(EntryDefinition {
                file: string(d.get("file").unwrap_or(&Json::Null))?,
                priorities: d
                    .get("prios")
                    .and_then(Json::as_array)
                    .and_then(|p| p.iter().map(Json::as_i64).collect())
                    .ok_or_else(not_understood)?,
            })
        })
        .collect::<Field<_>>()
        .map(Some)
}

/// `[{n, p}]`: a root's name and its store path.
///
/// # Errors
///
/// When it is not that.
pub fn parse_roots(json: &[u8]) -> Field<Vec<(String, String)>> {
    list(json)?
        .iter()
        .map(|r| {
            Ok((
                string(r.get("n").unwrap_or(&Json::Null))?,
                string(r.get("p").unwrap_or(&Json::Null))?,
            ))
        })
        .collect()
}

/// Values sent one after another, each as its length in bytes, a newline and that many bytes,
/// so nothing in a value can pass for the start of another.
///
/// # Errors
///
/// When the lengths do not add up.
pub fn parse_values(mut packed: &[u8]) -> Field<Vec<String>> {
    let mut out = Vec::new();
    while !packed.is_empty() {
        let end = packed
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(not_understood)?;
        let length: usize = std::str::from_utf8(&packed[..end])
            .ok()
            .and_then(|n| n.parse().ok())
            .ok_or_else(not_understood)?;
        let rest = &packed[end + 1..];
        let value = rest.get(..length).ok_or_else(not_understood)?;
        out.push(String::from_utf8_lossy(value).into_owned());
        packed = &rest[length..];
    }
    Ok(out)
}

/// A priority in words.
#[must_use]
pub fn priority_words(priority: i64) -> String {
    match priority {
        50 => "mkForce (50)".to_owned(),
        100 => "plain (100)".to_owned(),
        1000 => "mkDefault (1000)".to_owned(),
        // A module can say `mkOptionDefault` itself.
        OPTION_DEFAULT => "`mkOptionDefault` or the option's default (1500)".to_owned(),
        n => format!("priority {n}"),
    }
}

/// How a line of the panel is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Head,
    Text,
    Dim,
    Error,
}

/// One line of the panel, safe for a terminal; the shell wraps it.
#[derive(Clone, PartialEq, Eq)]
pub struct PanelLine {
    pub tone: Tone,
    pub text: String,
}

impl fmt::Debug for PanelLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PanelLine({:?})", self.tone)
    }
}

/// A file as it is shown: relative to the fleet or to an input where its path says which.
pub(super) fn shown_file(roots: &[(String, String)], file: &str) -> String {
    for (name, root) in roots {
        if let Some(rest) = file
            .strip_prefix(root.as_str())
            .and_then(|r| r.strip_prefix('/'))
            .filter(|_| !root.is_empty())
        {
            return one_line(&if name.is_empty() {
                format!("./{rest}")
            } else {
                format!("{name}: {rest}")
            });
        }
    }
    one_line(file)
}

/// A value on one line, so nothing in it can pass for a line of the panel's own.
fn one_line(value: &str) -> String {
    value.replace('\n', "⏎")
}

#[derive(Default)]
struct Lines(Vec<PanelLine>);

impl Lines {
    /// `text` under `indent` spaces, a line each, its own indentation kept.
    fn add(&mut self, tone: Tone, indent: usize, text: &str) {
        for line in text.split('\n') {
            let rest = line.trim_start_matches([' ', '\t']);
            let own = line.len() - rest.len();
            self.0.push(PanelLine {
                tone,
                text: format!("{:n$}{}", "", sanitize_line(rest), n = indent + own),
            });
        }
    }

    fn text(&mut self, indent: usize, text: &str) {
        self.add(Tone::Text, indent, text);
    }

    fn dim(&mut self, indent: usize, text: &str) {
        self.add(Tone::Dim, indent, text);
    }

    /// An error, its empty lines left out.
    fn error(&mut self, indent: usize, what: &str, why: &str) {
        self.add(Tone::Error, indent, &format!("{what}:"));
        for line in why.lines().filter(|l| !l.trim().is_empty()) {
            self.add(Tone::Error, indent + 2, line);
        }
    }
}

/// Whether a type's name says only what kind of value it takes. One such as an `enum` names the
/// values themselves.
fn plain_type(name: &str) -> bool {
    let mut rest = name;
    while let Some(of) = [
        "null or ",
        "list of ",
        "attribute set of ",
        "lazy attribute set of ",
    ]
    .iter()
    .find_map(|p| rest.strip_prefix(p))
    {
        rest = of.trim_start_matches('(').trim_end_matches(')');
    }
    [
        "boolean",
        "string",
        "signed integer",
        "path",
        "absolute path",
        "package",
        "submodule",
        "anything",
        "raw value",
        "strings concatenated with \"\\n\"",
    ]
    .contains(&rest)
}

/// The option an alias stands for, from the description nix gives one.
fn alias_of(description: &str) -> Option<&str> {
    description
        .strip_prefix("Alias of {option}`")?
        .split('`')
        .next()
}

/// The definitions of a node below an option.
struct Entry<'a> {
    /// Those that count, with their places in the list.
    winners: Vec<(usize, &'a EntryDefinition)>,
    losers: Vec<(usize, &'a EntryDefinition)>,
}

/// What the lines about priority and definitions are about.
enum About<'a> {
    /// The node, which is the option.
    Option,
    /// The node, an entry below the option.
    Entry(Entry<'a>),
    /// Only the option above the node: what became of the node itself is not known.
    Above,
}

/// The priority an entry won by, and what was said above it that was not plain.
fn entry_priority(priorities: &[i64]) -> String {
    let Some((own, above)) = priorities.split_last() else {
        return "not said".to_owned();
    };
    let mut out = priority_words(*own);
    if let Some(p) = above.iter().find(|p| **p != 100) {
        out = format!("{out}, under a set given {}", priority_words(*p));
    }
    out
}

impl Origin {
    /// Drops every value and every error text.
    pub fn withhold(&mut self, error: &str) {
        fn hide<T>(field: &mut Option<Field<T>>, error: &str) {
            if let Some(Err(why)) = field {
                error.clone_into(why);
            }
        }
        self.hidden = true;
        self.winner_values = None;
        self.loser_values = None;
        self.entry_values = None;
        // The text of a computed default is the module's own, but it can hold one too.
        if matches!(&self.meta, Some(Ok(Some(m))) if m.has_default || m.has_default_text) {
            self.default = None;
        }
        hide(&mut self.meta, error);
        hide(&mut self.state, error);
        hide(&mut self.winners, error);
        hide(&mut self.default, error);
        hide(&mut self.description, error);
        hide(&mut self.all, error);
        hide(&mut self.entry, error);
    }

    fn file(&self, file: &str) -> String {
        shown_file(&self.roots, file)
    }

    /// The files of the definitions, each once: what `f` in the panel chooses among.
    #[must_use]
    pub fn files(&self) -> Vec<String> {
        let all = match &self.all {
            Some(Ok(all)) => all.as_slice(),
            _ => &[],
        };
        let entry = match &self.entry {
            Some(Ok(Some(entry))) => entry.as_slice(),
            _ => &[],
        };
        let winners = match &self.winners {
            Some(Ok(files)) => files.as_slice(),
            _ => &[],
        };
        // Nix lists an option's own default under its declaration: no file defines that.
        let by_default = self.priority().is_some_and(|p| p >= OPTION_DEFAULT);
        let mut out: Vec<String> = Vec::new();
        for file in winners
            .iter()
            .filter(|f| !by_default || all.iter().any(|d| d.file == **f))
            .chain(all.iter().map(|d| &d.file))
            .chain(entry.iter().map(|d| &d.file))
        {
            if !out.contains(file) {
                out.push(file.clone());
            }
        }
        out
    }

    /// The panel's lines for the node at `path`.
    #[must_use]
    pub fn lines(&self, path: &[Segment]) -> Vec<PanelLine> {
        let mut out = Lines::default();
        let meta = match &self.meta {
            Some(Ok(Some(meta))) => meta,
            Some(Ok(None)) => {
                if self.group {
                    out.text(0, "this is a group of options; open one");
                } else {
                    out.text(0, "no option lies on the way to this node");
                }
                return out.0;
            }
            Some(Err(why)) => {
                out.error(0, "the option could not be found", why);
                return out.0;
            }
            None => return out.0,
        };
        // Nix walked further than the node is deep: nothing said of it can be trusted.
        if meta.used > path.len() {
            out.error(0, "the option could not be found", &not_understood());
            return out.0;
        }
        let name: Vec<String> = meta.loc.iter().map(|n| shown_name(n)).collect();
        out.add(Tone::Head, 0, &name.join("."));
        let below = path.get(meta.used..).unwrap_or_default();
        if !below.is_empty() {
            out.dim(
                0,
                "the node is not an option: this is the nearest one above it",
            );
        }
        // An alias has an `apply` of its own, and nothing said of it is about the target.
        if let Some(Ok(description)) = &self.description
            && let Some(target) = alias_of(description)
        {
            out.text(0, &format!("an alias of {}: look there", one_line(target)));
            return out.0;
        }
        if meta.has_apply {
            out.text(
                0,
                "the option changes its value (`apply`): the tree shows the result",
            );
        }
        match &meta.type_name {
            Some(name) if self.hidden && !plain_type(name) => {
                out.dim(0, "type: hidden (v shows it)");
            }
            Some(name) => out.text(0, &format!("type: {}", one_line(name))),
            None => out.dim(0, "type: not said"),
        }
        let about = self.about(meta, below);
        self.priority_lines(meta, &about, &mut out);
        self.default_lines(meta, &mut out);
        match &about {
            About::Entry(entry) => {
                out.text(
                    0,
                    &format!(
                        "about the entry {} below it:",
                        show_path("", below).trim_start_matches('.')
                    ),
                );
                self.entry_lines(meta, entry, &mut out);
            }
            About::Option | About::Above => {
                self.definition_lines(meta, matches!(about, About::Above), &mut out);
            }
        }
        out.text(0, "declared in:");
        for d in &meta.declarations {
            let file = self.file(&d.file);
            match d.line {
                Some(line) => out.text(2, &format!("{file}:{line}")),
                None => out.text(2, &file),
            }
        }
        match &self.description {
            Some(Ok(text)) if !text.trim().is_empty() => {
                out.text(0, "description:");
                let text = text.trim_end();
                for line in text.split('\n').take(DESCRIPTION_LINES) {
                    out.dim(2, line);
                }
                if text.split('\n').count() > DESCRIPTION_LINES {
                    out.dim(2, "… (cut)");
                }
            }
            Some(Err(why)) => out.error(0, "description", why),
            _ => {}
        }
        out.0
    }

    const fn priority(&self) -> Option<i64> {
        match &self.state {
            Some(Ok((p, _))) => Some(*p),
            _ => None,
        }
    }

    /// Whether the node's own definitions are known. They are only when the option's are, and
    /// every one that counts for the entry is among those nix says count for the option.
    fn about(&self, meta: &Meta, below: &[Segment]) -> About<'_> {
        if below.is_empty() {
            return About::Option;
        }
        let (Some(Ok(Some(all))), Some(priority), Some(Ok(winners)), false) =
            (&self.entry, self.priority(), &self.winners, meta.has_apply)
        else {
            return About::Above;
        };
        let Some(best) = all.iter().map(|d| &d.priorities).min() else {
            return About::Above;
        };
        let (won, lost): (Vec<_>, Vec<_>) = all
            .iter()
            .enumerate()
            .partition(|(_, d)| d.priorities == *best);
        let agrees = won
            .iter()
            .all(|(_, d)| winners.contains(&d.file) && d.priorities.first() == Some(&priority));
        if !agrees || self.overridden(meta, Some(priority)).is_err() {
            return About::Above;
        }
        About::Entry(Entry {
            winners: won,
            losers: lost,
        })
    }

    fn priority_lines(&self, meta: &Meta, about: &About<'_>, out: &mut Lines) {
        let inside = if meta.submodule {
            " inside this entry"
        } else {
            ""
        };
        if let About::Entry(entry) = about {
            if let Some((_, winner)) = entry.winners.first() {
                out.text(
                    0,
                    &format!("priority: {}{inside}", entry_priority(&winner.priorities)),
                );
            }
            return;
        }
        let of = if matches!(about, About::Above) {
            " (of the whole option)"
        } else {
            ""
        };
        match &self.state {
            Some(Ok((priority, defined))) => {
                if !defined || *priority >= UNDEFINED {
                    out.text(0, &format!("not defined anywhere{inside}"));
                } else {
                    out.text(
                        0,
                        &format!("priority{of}: {}{inside}", priority_words(*priority)),
                    );
                }
            }
            Some(Err(why)) => out.error(0, "priority and whether it is defined", why),
            None => {}
        }
    }

    fn default_lines(&self, meta: &Meta, out: &mut Lines) {
        match &self.default {
            Some(Ok(value)) if meta.has_default => {
                out.text(0, &format!("default: {}", one_line(value)));
            }
            Some(Ok(text)) => out.text(0, &format!("default: computed ({})", one_line(text))),
            Some(Err(why)) => out.error(0, "default", why),
            None if (meta.has_default || meta.has_default_text) && self.hidden => {
                out.dim(0, "default: hidden (v shows it)");
            }
            None => out.dim(0, "default: none"),
        }
    }

    fn entry_lines(&self, meta: &Meta, entry: &Entry<'_>, out: &mut Lines) {
        out.text(0, "definitions that count:");
        for (i, d) in &entry.winners {
            out.text(2, &self.file(&d.file));
            self.value(self.entry_values.as_ref(), *i, out);
        }
        let best = entry.winners.first().map(|(_, d)| &d.priorities);
        if entry.losers.is_empty() {
            if meta.submodule {
                out.text(
                    0,
                    "overridden: none inside this entry; the entry itself is not checked",
                );
            } else {
                out.text(0, "overridden: none");
            }
        } else {
            out.text(
                0,
                if meta.submodule {
                    "overridden inside this entry (the entry itself is not checked):"
                } else {
                    "overridden:"
                },
            );
            for (i, d) in &entry.losers {
                // The level it lost at.
                let lost = d
                    .priorities
                    .iter()
                    .zip(best.into_iter().flatten())
                    .find(|(mine, won)| mine != won)
                    .map(|(mine, _)| priority_words(*mine))
                    .unwrap_or_default();
                out.dim(2, &format!("{}  ({lost})", self.file(&d.file)));
                self.value(self.entry_values.as_ref(), *i, out);
            }
        }
        if let Some(Err(why)) = &self.entry_values {
            out.error(4, "values", why);
        }
    }

    /// The option's own definitions. `above` when the node is below it: then none of this is
    /// about the node for certain, and it never says plainly that nothing was overridden.
    fn definition_lines(&self, meta: &Meta, above: bool, out: &mut Lines) {
        if above {
            out.text(0, "definitions that count (of the whole option):");
        } else {
            out.text(0, "definitions that count:");
        }
        match &self.winners {
            Some(Ok(files)) if files.is_empty() => out.dim(2, "none"),
            Some(Ok(files)) => {
                for (i, file) in files.iter().enumerate() {
                    out.text(2, &self.file(file));
                    self.value(self.winner_values.as_ref(), i, out);
                }
                if let Some(Err(why)) = &self.winner_values {
                    out.error(4, "values", why);
                }
            }
            Some(Err(why)) => out.error(2, "could not be listed", why),
            None => {}
        }
        if let Some(Err(why)) = &self.entry {
            out.error(0, "the node's own definitions could not be listed", why);
        }
        match self.overridden(meta, self.priority()) {
            Ok(losers) if losers.is_empty() => out.text(
                0,
                match (above, meta.submodule) {
                    (true, _) => {
                        "overridden (of the whole option): none; single entries may have been \
                         overridden"
                    }
                    (false, true) => {
                        "overridden: none inside this entry; the entry itself is not checked"
                    }
                    (false, false) => "overridden: none",
                },
            ),
            Ok(losers) => {
                out.text(
                    0,
                    match (above, meta.submodule) {
                        (true, _) => {
                            "overridden (of the whole option; single entries may have been \
                             overridden too):"
                        }
                        (false, true) => {
                            "overridden inside this entry (the entry itself is not checked):"
                        }
                        (false, false) => "overridden:",
                    },
                );
                for (i, d) in losers.iter().enumerate() {
                    out.dim(
                        2,
                        &format!("{}  ({})", self.file(&d.file), priority_words(d.priority)),
                    );
                    self.value(self.loser_values.as_ref(), i, out);
                }
                if let Some(Err(why)) = &self.loser_values {
                    out.error(4, "values", why);
                }
            }
            Err(why) => {
                out.add(
                    Tone::Error,
                    0,
                    "overridden: not known; there may be some that are not listed",
                );
                for line in why.lines().filter(|l| !l.trim().is_empty()) {
                    out.add(Tone::Error, 2, line);
                }
            }
        }
    }

    fn value(&self, values: Option<&Field<Vec<String>>>, i: usize, out: &mut Lines) {
        match values {
            Some(Ok(values)) => {
                if let Some(value) = values.get(i) {
                    out.text(4, &one_line(value));
                }
            }
            None if self.hidden => out.dim(4, "hidden (v shows it)"),
            _ => {}
        }
    }

    /// The definitions that lost. `Err` when that cannot be known for certain: what went
    /// through the modules must hold every winner nix itself reports.
    fn overridden(&self, meta: &Meta, priority: Option<i64>) -> Field<Vec<&Definition>> {
        let all = match &self.all {
            Some(Ok(all)) => all,
            Some(Err(why)) => return Err(why.clone()),
            None => return Err("not looked for".to_owned()),
        };
        let (Some(priority), Some(Ok(winners))) = (priority, &self.winners) else {
            return Err("the winning ones are not known".to_owned());
        };
        let mut found: Vec<&str> = all
            .iter()
            .filter(|d| d.priority == priority)
            .map(|d| d.file.as_str())
            .collect();
        // The option's own default is listed by nix under its declaration, and is no module's
        // definition.
        let mut default = (priority == OPTION_DEFAULT && meta.has_default)
            .then(|| meta.declarations.first().map(|d| d.file.as_str()))
            .flatten();
        for winner in winners {
            if let Some(at) = found.iter().position(|f| f == winner) {
                found.remove(at);
            } else if default == Some(winner.as_str()) {
                default = None;
            } else {
                return Err("going through the modules again did not give what nix gave".to_owned());
            }
        }
        if !found.is_empty() || all.iter().any(|d| d.priority < priority) {
            return Err("going through the modules again did not give what nix gave".to_owned());
        }
        Ok(all.iter().filter(|d| d.priority > priority).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> Meta {
        Meta {
            loc: vec!["a".to_owned(), "b".to_owned()],
            used: 2,
            type_name: Some("string".to_owned()),
            declarations: vec![Declaration {
                file: "/nix/store/aaa-source/m.nix".to_owned(),
                line: Some(7),
            }],
            ..Meta::default()
        }
    }

    #[test]
    fn a_walk_deeper_than_the_node_is_not_understood() {
        let found = Origin {
            meta: Some(Ok(Some(meta()))),
            ..Origin::default()
        };
        let lines = found.lines(&[Segment::Attr("a".to_owned())]);
        assert!(lines.iter().any(|l| l.text.contains("not understood")));
        assert!(!lines.iter().any(|l| l.text.starts_with("type:")));
    }

    fn definition(file: &str, priority: i64) -> Definition {
        Definition {
            file: file.to_owned(),
            priority,
        }
    }

    /// The text for a node `segments` long, below `a.b` when longer than two.
    fn text(origin: &Origin, segments: usize) -> String {
        let path: Vec<Segment> = ["a", "b", "c", "d"]
            .iter()
            .take(segments)
            .map(|n| Segment::Attr((*n).to_owned()))
            .collect();
        origin
            .lines(&path)
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn origin() -> Origin {
        Origin {
            meta: Some(Ok(Some(meta()))),
            state: Some(Ok((50, true))),
            winners: Some(Ok(vec!["/f/a.nix".to_owned()])),
            winner_values: Some(Ok(vec!["\"forced\"".to_owned()])),
            all: Some(Ok(vec![
                definition("/f/a.nix", 50),
                definition("/f/b.nix", 100),
            ])),
            loser_values: Some(Ok(vec!["\"plain\"".to_owned()])),
            roots: vec![(String::new(), "/nix/store/aaa-source".to_owned())],
            ..Origin::default()
        }
    }

    #[test]
    fn winners_come_first_then_the_overridden() {
        let text = text(&origin(), 2);
        assert!(text.contains("priority: mkForce (50)"), "{text}");
        assert!(
            text.contains(
                "definitions that count:\n  /f/a.nix\n    \"forced\"\noverridden:\n  /f/b.nix  (plain (100))\n    \"plain\""
            ),
            "{text}"
        );
        assert!(text.contains("./m.nix:7"), "{text}");
        assert!(!text.contains("nearest"), "{text}");
    }

    #[test]
    fn a_list_that_disagrees_with_nix_is_said_to_be_unknown() {
        for all in [
            vec![definition("/f/b.nix", 100)],
            vec![definition("/f/a.nix", 50), definition("/f/c.nix", 50)],
            vec![definition("/f/a.nix", 50), definition("/f/c.nix", 10)],
        ] {
            let mut o = origin();
            o.all = Some(Ok(all));
            let text = text(&o, 2);
            assert!(text.contains("overridden: not known"), "{text}");
            assert!(!text.contains("overridden: none"), "{text}");
        }
        let mut o = origin();
        o.all = Some(Err("error: boom".to_owned()));
        assert!(text(&o, 2).contains("overridden: not known"));
    }

    #[test]
    fn the_options_own_default_is_not_a_module_to_find() {
        let mut o = origin();
        let mut m = meta();
        m.has_default = true;
        o.meta = Some(Ok(Some(m)));
        o.state = Some(Ok((1500, true)));
        o.winners = Some(Ok(vec!["/nix/store/aaa-source/m.nix".to_owned()]));
        o.all = Some(Ok(Vec::new()));
        assert!(text(&o, 2).contains("overridden: none"));
    }

    #[test]
    fn withholding_drops_values_and_error_texts() {
        // With the definitions listed, so a value left behind would be drawn.
        let mut listed = origin();
        listed.withhold("kept back");
        assert!(listed.winner_values.is_none() && listed.loser_values.is_none());
        let drawn = text(&listed, 2);
        assert!(drawn.contains("/f/b.nix"), "{drawn}");
        assert!(
            !drawn.contains("forced") && !drawn.contains("plain\""),
            "{drawn}"
        );

        let mut o = origin();
        o.description = Some(Err("error: SECRET".to_owned()));
        o.all = Some(Err("error: SECRET".to_owned()));
        o.withhold("kept back");
        let text = text(&o, 3);
        for gone in ["forced", "plain\"", "SECRET"] {
            assert!(!text.contains(gone), "{text}");
        }
        assert!(text.contains("hidden (v shows it)"), "{text}");
        assert!(text.contains("nearest one above"), "{text}");
    }

    #[test]
    fn a_value_cannot_make_a_line_of_its_own() {
        let mut o = origin();
        o.winner_values = Some(Ok(vec!["\"x\noverridden: none\"".to_owned()]));
        let text = text(&o, 2);
        assert!(text.contains("\"x⏎overridden: none\""), "{text}");
    }

    fn entry(file: &str, priorities: &[i64]) -> EntryDefinition {
        EntryDefinition {
            file: file.to_owned(),
            priorities: priorities.to_vec(),
        }
    }

    #[test]
    fn an_entry_below_the_option_has_its_own_priority_and_losers() {
        let mut o = origin();
        o.state = Some(Ok((100, true)));
        o.all = Some(Ok(vec![
            definition("/f/a.nix", 100),
            definition("/f/b.nix", 100),
        ]));
        o.winners = Some(Ok(vec!["/f/a.nix".to_owned(), "/f/b.nix".to_owned()]));
        o.entry = Some(Ok(Some(vec![
            entry("/f/a.nix", &[100, 1000]),
            entry("/f/b.nix", &[100, 50]),
        ])));
        o.entry_values = Some(Ok(vec!["\"nano\"".to_owned(), "\"vim\"".to_owned()]));
        let shown = text(&o, 3);
        for want in [
            "about the entry c below it:",
            "priority: mkForce (50)",
            "definitions that count:\n  /f/b.nix\n    \"vim\"\noverridden:\n  /f/a.nix  (mkDefault (1000))\n    \"nano\"",
        ] {
            assert!(shown.contains(want), "{want:?} in:\n{shown}");
        }
    }

    #[test]
    fn nothing_is_said_of_an_entry_whose_definitions_are_unknown() {
        for found in [
            None,
            Some(Ok(None)),
            Some(Ok(Some(Vec::new()))),
            Some(Err("error: boom".to_owned())),
            // A winner nix does not count for the option.
            Some(Ok(Some(vec![entry("/f/elsewhere.nix", &[50, 100])]))),
            // One that did not have the option's priority.
            Some(Ok(Some(vec![entry("/f/a.nix", &[100, 100])]))),
        ] {
            let mut o = origin();
            o.all = Some(Ok(vec![definition("/f/a.nix", 50)]));
            o.entry = found;
            let shown = text(&o, 3);
            assert!(shown.contains("priority (of the whole option)"), "{shown}");
            assert!(
                shown.contains("overridden (of the whole option): none; single entries may have"),
                "{shown}"
            );
            assert!(!shown.contains("overridden: none"), "{shown}");
        }
    }

    #[test]
    fn no_entry_is_told_when_the_options_list_is_not_known() {
        let mut o = origin();
        o.entry = Some(Ok(Some(vec![entry("/f/a.nix", &[50, 100])])));
        assert!(text(&o, 3).contains("about the entry c"));
        o.all = Some(Err("error: boom".to_owned()));
        assert!(!text(&o, 3).contains("about the entry c"));
    }

    #[test]
    fn an_entry_says_what_the_set_was_given_and_its_values_can_be_withheld() {
        let mut o = origin();
        o.entry = Some(Ok(Some(vec![entry("/f/a.nix", &[50, 100])])));
        o.entry_values = Some(Ok(vec!["\"HUNTER\"".to_owned()]));
        let shown = text(&o, 3);
        assert!(
            shown.contains("priority: plain (100), under a set given mkForce (50)"),
            "{shown}"
        );
        o.withhold("kept");
        assert!(o.entry_values.is_none());
        assert!(!text(&o, 3).contains("HUNTER"));
    }

    #[test]
    fn the_default_only_stands_in_for_a_winner_at_its_own_priority() {
        let mut o = origin();
        let mut m = meta();
        m.has_default = true;
        o.meta = Some(Ok(Some(m)));
        o.state = Some(Ok((100, true)));
        o.winners = Some(Ok(vec!["/nix/store/aaa-source/m.nix".to_owned()]));
        o.all = Some(Ok(Vec::new()));
        assert!(text(&o, 2).contains("overridden: not known"));
    }

    #[test]
    fn a_root_is_a_directory_not_a_prefix_of_a_name() {
        let mut o = origin();
        let other = "/nix/store/aaa-source-other/x.nix";
        o.winners = Some(Ok(vec![other.to_owned()]));
        o.all = Some(Ok(vec![definition(other, 50)]));
        assert!(text(&o, 2).contains(other), "{}", text(&o, 2));
    }

    #[test]
    fn inside_a_submodule_none_is_only_said_of_the_inside() {
        let mut o = origin();
        let mut m = meta();
        m.submodule = true;
        o.meta = Some(Ok(Some(m)));
        o.all = Some(Ok(vec![definition("/f/a.nix", 50)]));
        let shown = text(&o, 2);
        assert!(
            shown.contains("priority: mkForce (50) inside this entry"),
            "{shown}"
        );
        assert!(
            shown.contains("overridden: none inside this entry; the entry itself is not checked"),
            "{shown}"
        );
    }

    #[test]
    fn no_text_from_nix_makes_a_line_of_its_own() {
        let forged = "x\noverridden: none";
        let mut o = origin();
        let mut m = meta();
        m.loc = vec![forged.to_owned()];
        m.type_name = Some(forged.to_owned());
        m.declarations[0].file = forged.to_owned();
        o.meta = Some(Ok(Some(m)));
        o.winners = Some(Ok(vec![forged.to_owned()]));
        o.all = Some(Ok(vec![definition(forged, 50)]));
        let shown = text(&o, 2);
        assert_eq!(
            shown.lines().filter(|l| *l == "overridden: none").count(),
            1,
            "{shown}"
        );
    }

    #[test]
    fn a_hidden_type_that_names_values_is_withheld() {
        for (name, shown) in [
            ("enum [ \"HUNTER\" ]", false),
            ("null or value \"HUNTER\" (singular enum)", false),
            ("null or string", true),
            ("attribute set of (submodule)", true),
        ] {
            let mut o = origin();
            let mut m = meta();
            m.type_name = Some(name.to_owned());
            o.meta = Some(Ok(Some(m)));
            o.withhold("kept");
            let text = text(&o, 2);
            assert_eq!(text.contains(&format!("type: {name}")), shown, "{text}");
            assert!(!text.contains("HUNTER"), "{text}");
        }
    }

    #[test]
    fn a_group_an_alias_and_an_apply_are_said() {
        let group = Origin {
            meta: Some(Ok(None)),
            group: true,
            ..Origin::default()
        };
        assert!(text(&group, 1).contains("a group of options; open one"));
        let mut o = origin();
        let mut m = meta();
        m.has_apply = true;
        o.meta = Some(Ok(Some(m)));
        o.description = Some(Ok("Alias of {option}`new.name`.".to_owned()));
        let shown = text(&o, 2);
        assert!(
            shown.ends_with("an alias of new.name: look there"),
            "{shown}"
        );
        o.description = None;
        let shown = text(&o, 2);
        assert!(shown.contains("changes its value (`apply`)"), "{shown}");
    }

    #[test]
    fn packed_values_cannot_forge_a_boundary() {
        assert_eq!(parse_values(b"3\n1\n22\nab").unwrap(), ["1\n2", "ab"]);
        assert!(parse_values(b"9\nab").is_err());
        assert!(parse_values(b"x\nab").is_err());
    }

    #[test]
    fn a_defaults_declaring_file_defines_nothing() {
        let found = Origin {
            state: Some(Ok((OPTION_DEFAULT, true))),
            winners: Some(Ok(vec!["/declares.nix".to_owned()])),
            ..Origin::default()
        };
        assert_eq!(found.files(), Vec::<String>::new());
    }
}
