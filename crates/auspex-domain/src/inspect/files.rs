//! What one file sets: the files that take part in a machine, the options one of them sets and,
//! for a row, whether that counts.
//!
//! The list of rows comes from the shape of the file's `config` alone: no condition is evaluated
//! and no value read for it. A row's mark is asked for when the row comes near the cursor. No
//! value is ever part of an answer, only priorities, files and names.
//!
//! [`std::fmt::Debug`] prints nothing: names and errors come from the configuration.

use std::collections::HashMap;
use std::fmt;

use serde_json::Value as Json;

use super::origin::{Field, Origin, Tone, priority_words, shown_file};
use super::{Path, Segment, Value, secret_path, shown_name};
use crate::text::sanitize_line;

/// Whether nix takes seconds to say whether a definition of it counts.
fn slow(path: &[String]) -> bool {
    match path {
        [a] => a == "assertions" || a == "warnings",
        [a, b, ..] => a == "system" && (b == "systemBuilderCommands" || b == "build"),
        [] => false,
    }
}

/// Rows this far from the cursor get their mark, nearest first.
const WINDOW: usize = 40;
/// The priority from which nix has no definition at all.
const UNDEFINED: i64 = 9999;

/// What the evaluator is asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum What {
    /// A node of the tree.
    #[default]
    Node,
    /// Where a node's value was set.
    Origin,
    /// The files that take part.
    Files,
    /// The options a file sets.
    FileRows(String),
    /// Whether the file's definition of the option at the request's path counts.
    FileRow(String),
    /// The whole value at the path, to set beside other machines'.
    Compare,
    /// Only which state the flake is in, for `D`.
    Source,
}

/// One collected module.
#[derive(Clone, PartialEq, Eq)]
pub struct Module {
    pub file: String,
    /// Written inside another module, which gives it its file.
    pub inline: bool,
    pub declares: bool,
}

/// The modules of the machine.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FileList {
    pub modules: Vec<Module>,
    /// Where nixpkgs' own modules are; empty when not said. On nix-darwin, nix-darwin's.
    pub nixpkgs: String,
    /// Whether it is a nix-darwin machine, whose own modules [`Self::nixpkgs`] then are.
    pub darwin: bool,
    /// As [`Origin::roots`].
    pub roots: Vec<(String, String)>,
}

/// What a row of a file is, from the shape alone.
#[derive(Clone, PartialEq, Eq)]
pub enum Found {
    Option,
    /// No option of this name.
    NoOption,
    /// No option of this name, and the machine's freeform type takes it.
    Freeform,
    /// The way to what is below could not be walked, and why when nix said.
    Broken(std::option::Option<String>),
}

#[derive(Clone, PartialEq, Eq)]
pub struct RowFound {
    pub path: Vec<String>,
    pub found: Found,
}

/// What one file holds.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FileRows {
    /// How many modules have this file.
    pub modules: usize,
    pub inline: usize,
    pub declares: bool,
    pub rows: Vec<RowFound>,
    pub roots: Vec<(String, String)>,
}

/// What nix said of one file's definitions of one option.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Marked {
    /// The option's description, when it is an alias's.
    pub alias: Option<String>,
    /// The option's winning priority; not asked where the file defines nothing there.
    pub high: Option<i64>,
    /// The file and priority of each definition the file gives.
    pub defs: Vec<(String, i64)>,
    /// The files of the winners, as nix says.
    pub won: Vec<String>,
    /// Not shown in the manual and without a description, as options kept for an old name are.
    pub hidden: bool,
    /// How many names the definitions give in the option, and the first of them.
    pub named: usize,
    pub names: Vec<String>,
}

macro_rules! opaque {
    ($($t:ty),*) => {$(
        impl fmt::Debug for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($t), "(..)"))
            }
        }
    )*};
}
opaque!(Module, FileList, RowFound, Found, FileRows, Marked);

fn not_understood() -> String {
    "the evaluator's answer was not understood".to_owned()
}

fn string(v: Option<&Json>) -> Field<String> {
    v.and_then(Json::as_str)
        .map(str::to_owned)
        .ok_or_else(not_understood)
}

fn number(v: Option<&Json>) -> Field<usize> {
    v.and_then(Json::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(not_understood)
}

fn array(v: Option<&Json>) -> Field<&Vec<Json>> {
    v.and_then(Json::as_array).ok_or_else(not_understood)
}

fn object(json: &[u8]) -> Field<Json> {
    serde_json::from_slice(json).map_err(|_| not_understood())
}

fn flag(v: &Json, k: &str) -> bool {
    v.get(k).and_then(Json::as_bool) == Some(true)
}

/// `{nixpkgs, mods: [{f, a, o}]}`.
///
/// # Errors
///
/// When it is not that.
pub fn parse_file_list(json: &[u8]) -> Field<FileList> {
    let v = object(json)?;
    Ok(FileList {
        nixpkgs: string(v.get("nixpkgs"))?,
        modules: array(v.get("mods"))?
            .iter()
            .map(|m| {
                Ok(Module {
                    file: string(m.get("f"))?,
                    inline: flag(m, "a"),
                    declares: flag(m, "o"),
                })
            })
            .collect::<Field<_>>()?,
        darwin: false,
        roots: Vec::new(),
    })
}

/// `[{p, x?, f?, e?}]`.
///
/// # Errors
///
/// When it is not that.
pub fn parse_rows(rows: &Json) -> Field<Vec<RowFound>> {
    rows.as_array()
        .ok_or_else(not_understood)?
        .iter()
        .map(|r| {
            Ok(RowFound {
                path: array(r.get("p"))?
                    .iter()
                    .map(|n| string(Some(n)))
                    .collect::<Field<_>>()?,
                found: if flag(r, "e") {
                    Found::Broken(None)
                } else if flag(r, "x") && flag(r, "f") {
                    Found::Freeform
                } else if flag(r, "x") {
                    Found::NoOption
                } else {
                    Found::Option
                },
            })
        })
        .collect()
}

/// `{n, a, o, rows}`.
///
/// # Errors
///
/// When it is not that.
pub fn parse_file_rows(json: &[u8]) -> Field<FileRows> {
    let v = object(json)?;
    Ok(FileRows {
        modules: number(v.get("n"))?,
        inline: number(v.get("a"))?,
        declares: flag(&v, "o"),
        rows: parse_rows(v.get("rows").unwrap_or(&Json::Null))?,
        roots: Vec::new(),
    })
}

/// `{alias, high, defs: [{file, prio}], won, hidden, n, names}`.
///
/// # Errors
///
/// When it is not that.
pub fn parse_marked(json: &[u8]) -> Field<Marked> {
    let v = object(json)?;
    let strings = |k: &str| -> Field<Vec<String>> {
        array(v.get(k))?.iter().map(|s| string(Some(s))).collect()
    };
    Ok(Marked {
        alias: v.get("alias").and_then(Json::as_str).map(str::to_owned),
        high: v.get("high").and_then(Json::as_i64),
        defs: array(v.get("defs"))?
            .iter()
            .map(|d| {
                Ok((
                    string(d.get("file"))?,
                    d.get("prio")
                        .and_then(Json::as_i64)
                        .ok_or_else(not_understood)?,
                ))
            })
            .collect::<Field<_>>()?,
        won: strings("won")?,
        hidden: flag(&v, "hidden"),
        named: number(v.get("n"))?,
        names: strings("names")?,
    })
}

/// Whether one file's definition of an option counts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    Counts,
    Overridden,
    /// Its conditions are false.
    Off,
    Alias,
    NotKnown,
}

impl Marked {
    /// The mark, and the words of the row.
    #[must_use]
    pub fn say(&self, file: &str, roots: &[(String, String)]) -> (Mark, String) {
        let Some(mine) = self.defs.iter().map(|(_, p)| *p).min() else {
            return (Mark::Off, "not set: its condition is false".to_owned());
        };
        if let Some(description) = &self.alias {
            let target = description.split('`').nth(1).unwrap_or("another option");
            return (Mark::Alias, format!("an alias of {target}: look there"));
        }
        let unsure = || (Mark::NotKnown, "not known whether it counts".to_owned());
        let Some(high) = self.high.filter(|h| *h < UNDEFINED) else {
            return unsure();
        };
        if mine < high {
            return unsure();
        }
        let (mark, mut words) = if mine > high {
            (
                Mark::Overridden,
                format!(
                    "overridden: {}, {} wins",
                    priority_words(mine),
                    priority_words(high)
                ),
            )
        } else if self
            .defs
            .iter()
            .filter(|(_, p)| *p == high)
            .all(|(f, _)| self.won.contains(f))
        {
            (Mark::Counts, format!("counts: {}", priority_words(mine)))
        } else {
            return unsure();
        };
        if self.hidden {
            words.push_str(" · in a hidden option, perhaps an old name");
        }
        if let Some((other, _)) = self.defs.iter().find(|(f, _)| f != file) {
            words = format!("{words} · set here as {}", shown_file(roots, other));
        }
        if self.named > 0 {
            let mut names: Vec<String> = self.names.iter().map(|n| shown_name(n)).collect();
            if self.named > names.len() {
                names.push("…".to_owned());
            }
            words = format!("{words} · names {}: {}", self.named, names.join(", "));
            if mark == Mark::Counts {
                words.push_str(" (single ones may be off or overridden)");
            }
        }
        (mark, words)
    }
}

/// Where a file comes from, in the order of the list.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Fleet,
    Input,
    Other,
    Nixpkgs,
}

fn group(file: &str, list: &FileList) -> Group {
    let under = |root: &str| {
        !root.is_empty() && file.strip_prefix(root).is_some_and(|r| r.starts_with('/'))
    };
    if under(&list.nixpkgs) {
        return Group::Nixpkgs;
    }
    match list.roots.iter().find(|(_, root)| under(root)) {
        Some((name, _)) if name.is_empty() => Group::Fleet,
        Some(_) => Group::Input,
        None => Group::Other,
    }
}

/// How something asked for stands.
#[derive(Clone)]
pub(super) enum Load<T> {
    Wanted,
    Asking,
    Done(T),
    Failed(String),
    GivenUp,
}

/// The list's lines and the roots they were shortened with.
type Lines = (Vec<Listed>, Vec<(String, String)>);

struct Listed {
    file: String,
    group: Group,
    label: String,
    note: String,
}

impl Clone for Listed {
    fn clone(&self) -> Self {
        Self {
            file: self.file.clone(),
            group: self.group.clone(),
            label: self.label.clone(),
            note: self.note.clone(),
        }
    }
}

#[derive(Clone)]
struct Row {
    path: Vec<String>,
    found: Found,
    label: String,
    /// `None`: not asked for yet.
    mark: Option<Load<(Mark, String)>>,
}

#[derive(Clone)]
struct Held {
    head: Vec<String>,
    rows: Vec<Row>,
    roots: Vec<(String, String)>,
}

#[derive(Clone)]
struct Chosen {
    file: String,
    title: String,
    rows: Load<Held>,
    filter: String,
    cursor: usize,
}

impl Chosen {
    fn new(file: &str, title: String) -> Self {
        Self {
            file: file.to_owned(),
            title,
            rows: Load::Wanted,
            filter: String::new(),
            cursor: 0,
        }
    }
}

/// One line of the view, safe for a terminal.
#[derive(Clone, PartialEq, Eq)]
pub struct FileLine {
    pub label: String,
    pub note: String,
    pub tone: Tone,
}

impl fmt::Debug for FileLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FileLine({:?})", self.tone)
    }
}

/// The view as a shell draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesView {
    pub title: String,
    /// What is said about the file, above its rows.
    pub head: Vec<String>,
    pub lines: Vec<FileLine>,
    pub cursor: usize,
    /// How many are shown of how many.
    pub count: String,
    pub filter: String,
    /// What a file sets, not the list of files.
    pub rows: bool,
    /// What to say instead of rows, and whether it is an error.
    pub empty: Option<(Tone, String)>,
}

/// The files that take part, and the one chosen.
#[derive(Clone)]
pub(super) struct ByFile {
    list: Load<Lines>,
    /// The files to choose among, when the panel gave them; empty for all.
    only: Vec<String>,
    nixpkgs: bool,
    darwin: bool,
    filter: String,
    cursor: usize,
    chosen: Option<Chosen>,
    /// The chosen file was opened without the list: Esc leaves from it.
    direct: bool,
}

fn matches(label: &str, filter: &str) -> bool {
    filter.is_empty() || label.to_lowercase().contains(&filter.to_lowercase())
}

/// Whose the modules under [`FileList::nixpkgs`] are.
const fn modules_of(darwin: bool) -> &'static str {
    if darwin { "nix-darwin" } else { "nixpkgs" }
}

/// The list as shown: one line a file, in its group's order.
fn listed(list: &FileList) -> Vec<Listed> {
    let mut at: HashMap<&str, (usize, usize, bool)> = HashMap::new();
    let mut order = Vec::new();
    for module in &list.modules {
        let entry = at.entry(&module.file).or_insert_with(|| {
            order.push(module.file.as_str());
            (0, 0, false)
        });
        entry.0 += 1;
        entry.1 += usize::from(module.inline);
        entry.2 |= module.declares;
    }
    let mut out: Vec<Listed> = order
        .into_iter()
        .map(|file| {
            let (_, inline, _) = at.get(file).copied().unwrap_or_default();
            let group = group(file, list);
            let mut note = match group {
                Group::Fleet => String::new(),
                Group::Input => "input".to_owned(),
                Group::Other => "not a file of the flake or an input".to_owned(),
                Group::Nixpkgs => modules_of(list.darwin).to_owned(),
            };
            if inline > 0 {
                let sep = if note.is_empty() { "" } else { " · " };
                note = format!("{note}{sep}{inline} inline");
            }
            let mut label = shown_file(&list.roots, file);
            // A `_file` written by hand could pass for the fleet's own file of that name.
            if group == Group::Other && !label.starts_with(['/', '<']) {
                label = format!("_file = \"{label}\"");
            }
            Listed {
                file: file.to_owned(),
                label: sanitize_line(&label),
                group,
                note,
            }
        })
        .collect();
    out.sort_by(|a, b| (&a.group, &a.label).cmp(&(&b.group, &b.label)));
    out
}

/// What is said of a file above its rows.
fn head(found: &FileRows) -> Vec<String> {
    let mut out = Vec::new();
    if found.modules == 0 {
        out.push(
            "not a module of the machine's top level: a submodule's own, or a name a definition \
             gives (mkDefinition)"
                .to_owned(),
        );
        return out;
    }
    if found.inline > 0 {
        out.push(format!(
            "{} of its {} modules are written inline in another module and carry this name",
            found.inline, found.modules
        ));
    }
    if found.declares {
        out.push("also declares options (not listed)".to_owned());
    }
    out
}

fn held(found: FileRows) -> Held {
    let head = head(&found);
    let mut rows: Vec<Row> = found
        .rows
        .into_iter()
        .map(|r| {
            let names: Vec<String> = r.path.iter().map(|n| shown_name(n)).collect();
            Row {
                label: if names.is_empty() {
                    "config".to_owned()
                } else {
                    names.join(".")
                },
                path: r.path,
                found: r.found,
                mark: None,
            }
        })
        .collect();
    // Set twice in one file is one row; a part that could not be walked is not dropped for it.
    rows.sort_by(|a, b| {
        (&a.path, !matches!(a.found, Found::Broken(_)))
            .cmp(&(&b.path, !matches!(b.found, Found::Broken(_))))
    });
    rows.dedup_by(|b, a| a.path == b.path);
    Held {
        head,
        rows,
        roots: found.roots,
    }
}

fn waiting(what: &str) -> (Tone, String) {
    (Tone::Dim, format!("{what}…"))
}

fn failed(why: &str) -> (Tone, String) {
    let lines: Vec<String> = why.lines().map(sanitize_line).collect();
    (Tone::Error, lines.join("\n"))
}

fn given_up() -> (Tone, String) {
    (Tone::Dim, "given up (r tries again)".to_owned())
}

fn segments(path: &[String]) -> Path {
    path.iter().cloned().map(Segment::Attr).collect()
}

/// The row as a line.
fn row_line(row: &Row) -> FileLine {
    let (tone, mut note) = match (&row.found, &row.mark) {
        (Found::NoOption, _) => (Tone::Dim, "no option of this name: not walked".to_owned()),
        (Found::Freeform, _) => (Tone::Dim, "taken by the freeform type".to_owned()),
        (Found::Option, None) if slow(&row.path) => (
            Tone::Dim,
            "slow to tell: asked with the cursor on it".to_owned(),
        ),
        (Found::Broken(why), _) => (
            Tone::Error,
            why.as_ref().map_or_else(
                || "cannot be walked: an error on the way".to_owned(),
                |why| format!("cannot be walked: {why}"),
            ),
        ),
        (Found::Option, None | Some(Load::Wanted | Load::Asking)) => (Tone::Dim, "…".to_owned()),
        (Found::Option, Some(Load::Done((mark, words)))) => (
            match mark {
                Mark::Counts => Tone::Text,
                Mark::Overridden | Mark::Off | Mark::Alias => Tone::Dim,
                Mark::NotKnown => Tone::Error,
            },
            words.clone(),
        ),
        (Found::Option, Some(Load::Failed(why))) => (Tone::Error, format!("not known: {why}")),
        (Found::Option, Some(Load::GivenUp)) => (Tone::Dim, "given up (r tries again)".to_owned()),
    };
    if row.path.first().is_some_and(|n| n == "_module") {
        note.push_str(" · of the module system, not a setting of the machine");
    }
    FileLine {
        label: row.label.clone(),
        note: sanitize_line(&note.replace('\n', " ")),
        tone,
    }
}

impl ByFile {
    pub(super) const fn all() -> Self {
        Self {
            list: Load::Wanted,
            only: Vec::new(),
            nixpkgs: false,
            darwin: false,
            filter: String::new(),
            cursor: 0,
            chosen: None,
            direct: false,
        }
    }

    /// Among the files of `found`'s definitions; `None` when there is none.
    pub(super) fn of(found: &Origin) -> Option<Self> {
        let files = found.files();
        let mut by = Self::all();
        match files.as_slice() {
            [] => return None,
            [one] => {
                by.direct = true;
                by.chosen = Some(Chosen::new(
                    one,
                    sanitize_line(&shown_file(&found.roots, one)),
                ));
            }
            _ => by.only = files,
        }
        Some(by)
    }

    /// What to ask next: what, at which path, and whether an error may be shown.
    pub(super) fn next(&mut self) -> Option<(What, Path, bool)> {
        let Some(chosen) = &mut self.chosen else {
            if matches!(self.list, Load::Wanted) {
                self.list = Load::Asking;
                return Some((What::Files, Vec::new(), true));
            }
            return None;
        };
        if matches!(chosen.rows, Load::Wanted) {
            chosen.rows = Load::Asking;
            return Some((What::FileRows(chosen.file.clone()), Vec::new(), true));
        }
        let Load::Done(held) = &mut chosen.rows else {
            return None;
        };
        let visible: Vec<usize> = held
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| matches(&r.label, &chosen.filter))
            .map(|(i, _)| i)
            .collect();
        let cursor = chosen.cursor.min(visible.len().saturating_sub(1));
        let wanted = |i: &usize| {
            held.rows
                .get(*i)
                .is_some_and(|r| r.found == Found::Option && r.mark.is_none())
        };
        // A slow one is asked only with the cursor on it, and after all that is near.
        let at = (0..=WINDOW)
            .flat_map(|d| [cursor.checked_add(d), cursor.checked_sub(d)])
            .flatten()
            .filter_map(|i| visible.get(i).copied())
            .find(|i| wanted(i) && held.rows.get(*i).is_some_and(|r| !slow(&r.path)))
            .or_else(|| visible.get(cursor).copied().filter(wanted))?;
        let row = held.rows.get_mut(at)?;
        row.mark = Some(Load::Asking);
        let path = segments(&row.path);
        let reveal = !secret_path(&path);
        Some((What::FileRow(chosen.file.clone()), path, reveal))
    }

    pub(super) fn answered(
        &mut self,
        what: &What,
        path: &[Segment],
        result: Result<Value, String>,
    ) {
        match what {
            What::Files => {
                if matches!(self.list, Load::Asking) {
                    self.list = match result {
                        Ok(Value::Files(found)) => {
                            let lines = listed(&found);
                            self.darwin = found.darwin;
                            Load::Done((lines, found.roots.clone()))
                        }
                        Ok(_) => Load::Failed(not_understood()),
                        Err(why) => Load::Failed(why),
                    };
                }
            }
            What::FileRows(file) => {
                let Some(chosen) = self.chosen.as_mut().filter(|c| c.file == *file) else {
                    return;
                };
                if matches!(chosen.rows, Load::Asking) {
                    chosen.rows = match result {
                        Ok(Value::FileRows(found)) => Load::Done(held(*found)),
                        Ok(_) => Load::Failed(not_understood()),
                        Err(why) => Load::Failed(why),
                    };
                }
            }
            What::FileRow(file) => {
                let Some(chosen) = self.chosen.as_mut().filter(|c| c.file == *file) else {
                    return;
                };
                let Load::Done(held) = &mut chosen.rows else {
                    return;
                };
                let roots = &held.roots;
                let Some(row) = held
                    .rows
                    .iter_mut()
                    .find(|r| matches!(r.mark, Some(Load::Asking)) && segments(&r.path) == path)
                else {
                    return;
                };
                row.mark = Some(match result {
                    Ok(Value::Marked(found)) => Load::Done(found.say(file, roots)),
                    Ok(_) => Load::Failed(not_understood()),
                    Err(why) => Load::Failed(why),
                });
            }
            What::Node | What::Origin | What::Compare | What::Source => {}
        }
    }

    /// The request out was given up.
    pub(super) fn give_up(&mut self, what: &What) {
        match what {
            What::Files => self.list = Load::GivenUp,
            What::FileRows(_) => {
                if let Some(c) = &mut self.chosen {
                    c.rows = Load::GivenUp;
                }
            }
            What::FileRow(_) => {
                if let Some(Chosen {
                    rows: Load::Done(held),
                    ..
                }) = &mut self.chosen
                {
                    for row in &mut held.rows {
                        if matches!(row.mark, Some(Load::Asking)) {
                            row.mark = Some(Load::GivenUp);
                        }
                    }
                }
            }
            What::Node | What::Origin | What::Compare | What::Source => {}
        }
    }

    /// `r`: asks again for what is shown.
    pub(super) fn again(&mut self) {
        match &mut self.chosen {
            Some(chosen) => {
                if !matches!(chosen.rows, Load::Asking) {
                    chosen.rows = Load::Wanted;
                }
            }
            None => {
                if !matches!(self.list, Load::Asking) {
                    self.list = Load::Wanted;
                }
            }
        }
    }

    /// The flake may be another one: its files have other store paths. `false` when nothing is
    /// left to show.
    pub(super) fn reload(&mut self) -> bool {
        if self.direct {
            return false;
        }
        self.chosen = None;
        self.only = Vec::new();
        self.list = Load::Wanted;
        true
    }

    /// Esc, one step back. `false` when the view is to be closed.
    pub(super) fn back(&mut self) -> bool {
        if self.direct {
            return false;
        }
        self.chosen.take().is_some()
    }

    pub(super) const fn toggle_nixpkgs(&mut self) {
        if self.chosen.is_none() {
            self.nixpkgs = !self.nixpkgs;
            self.cursor = 0;
        }
    }

    /// The list's lines that are shown, and how many there are in all.
    fn shown_files(&self) -> (Vec<&Listed>, usize, usize) {
        let Load::Done((lines, _)) = &self.list else {
            return (Vec::new(), 0, 0);
        };
        let among: Vec<&Listed> = lines
            .iter()
            .filter(|l| self.only.is_empty() || self.only.contains(&l.file))
            .collect();
        let hidden =
            |l: &&Listed| !self.nixpkgs && self.only.is_empty() && l.group == Group::Nixpkgs;
        let kept = among.iter().filter(|l| hidden(l)).count();
        let total = among.len();
        let shown = among
            .into_iter()
            .filter(|l| !hidden(l) && matches(&l.label, &self.filter))
            .collect();
        (shown, total, kept)
    }

    /// Definition files of the panel that are no module's: they are offered all the same.
    fn others(&self) -> Vec<Listed> {
        let Load::Done((lines, roots)) = &self.list else {
            return Vec::new();
        };
        self.only
            .iter()
            .filter(|f| !lines.iter().any(|l| l.file == **f))
            .filter(|f| matches(&shown_file(roots, f), &self.filter))
            .map(|f| Listed {
                file: f.clone(),
                group: Group::Other,
                label: sanitize_line(&shown_file(roots, f)),
                note: "no module of the top level".to_owned(),
            })
            .collect()
    }

    fn visible_rows(&self) -> Vec<&Row> {
        match &self.chosen {
            Some(Chosen {
                rows: Load::Done(held),
                filter,
                ..
            }) => held
                .rows
                .iter()
                .filter(|r| matches(&r.label, filter))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn len(&self) -> usize {
        if self.chosen.is_some() {
            self.visible_rows().len()
        } else {
            self.shown_files().0.len() + self.others().len()
        }
    }

    pub(super) fn move_by(&mut self, by: isize) {
        let last = self.len().saturating_sub(1);
        let cursor = match &mut self.chosen {
            Some(c) => &mut c.cursor,
            None => &mut self.cursor,
        };
        *cursor = (*cursor).min(last).saturating_add_signed(by).min(last);
    }

    pub(super) fn set_filter(&mut self, text: &str) {
        let (filter, cursor) = self
            .chosen
            .as_mut()
            .map_or((&mut self.filter, &mut self.cursor), |c| {
                (&mut c.filter, &mut c.cursor)
            });
        text.clone_into(filter);
        *cursor = 0;
    }

    /// Enter on the list: chooses the file under the cursor.
    pub(super) fn choose(&mut self) {
        if self.chosen.is_some() {
            return;
        }
        let others = self.others();
        let (shown, ..) = self.shown_files();
        let at = self
            .cursor
            .min((shown.len() + others.len()).saturating_sub(1));
        let picked = shown
            .get(at)
            .copied()
            .or_else(|| others.get(at.saturating_sub(shown.len())));
        if let Some(line) = picked {
            self.chosen = Some(Chosen::new(&line.file, line.label.clone()));
        }
    }

    /// The path of the row under the cursor.
    pub(super) fn row_path(&self) -> Option<Path> {
        let cursor = self.chosen.as_ref()?.cursor;
        let rows = self.visible_rows();
        rows.get(cursor.min(rows.len().saturating_sub(1)))
            .map(|r| segments(&r.path))
    }

    pub(super) fn view(&self) -> FilesView {
        let mut view = self
            .chosen
            .as_ref()
            .map_or_else(|| self.list_view(), |c| self.rows_view(c));
        view.cursor = view.cursor.min(view.lines.len().saturating_sub(1));
        view
    }

    fn rows_view(&self, chosen: &Chosen) -> FilesView {
        let lines: Vec<FileLine> = self.visible_rows().into_iter().map(row_line).collect();
        let (head, total, empty) = match &chosen.rows {
            Load::Wanted | Load::Asking => (Vec::new(), 0, Some(waiting("finding what it sets"))),
            Load::Done(held) => {
                let empty = if held.rows.is_empty() {
                    Some("it sets no option (it may only declare options or import others)")
                } else if lines.is_empty() {
                    Some("no option matches")
                } else {
                    None
                };
                let empty = empty.map(|e| (Tone::Dim, e.to_owned()));
                (held.head.clone(), held.rows.len(), empty)
            }
            Load::Failed(why) => (Vec::new(), 0, Some(failed(why))),
            Load::GivenUp => (Vec::new(), 0, Some(given_up())),
        };
        FilesView {
            title: format!("set by {}", chosen.title),
            head,
            cursor: chosen.cursor,
            count: format!("{} of {total}", lines.len()),
            lines,
            filter: chosen.filter.clone(),
            rows: true,
            empty,
        }
    }

    fn list_view(&self) -> FilesView {
        let (shown, total, hidden) = self.shown_files();
        let others = self.others();
        let total = total + others.len();
        let lines: Vec<FileLine> = shown
            .into_iter()
            .chain(others.iter())
            .map(|l| FileLine {
                label: l.label.clone(),
                note: l.note.clone(),
                tone: if l.group == Group::Fleet {
                    Tone::Text
                } else {
                    Tone::Dim
                },
            })
            .collect();
        let empty = match &self.list {
            Load::Wanted | Load::Asking => Some(waiting("finding the files")),
            Load::Done(_) if lines.is_empty() => Some((Tone::Dim, "no file matches".to_owned())),
            Load::Done(_) => None,
            Load::Failed(why) => Some(failed(why)),
            Load::GivenUp => Some(given_up()),
        };
        let title = if self.only.is_empty() {
            "files that take part"
        } else {
            "files that define it"
        };
        let mut count = format!("{} of {total}", lines.len());
        if hidden > 0 {
            count = format!("{count}, {hidden} of {} hidden", modules_of(self.darwin));
        }
        FilesView {
            title: title.to_owned(),
            head: Vec::new(),
            cursor: self.cursor,
            count,
            lines,
            filter: self.filter.clone(),
            rows: false,
            empty,
        }
    }

    /// What is being asked, for the progress line.
    pub(super) fn asking(what: &What, path: &[Segment]) -> Option<String> {
        match what {
            What::Files => Some("the list of files".to_owned()),
            What::FileRows(_) => Some("what the file sets".to_owned()),
            What::FileRow(_) => Some(format!(
                "whether {} counts",
                super::show_path("", path).trim_start_matches('.')
            )),
            What::Node | What::Origin | What::Compare | What::Source => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "/s/a.nix";

    fn marked(high: i64, defs: &[i64], won: bool) -> Marked {
        Marked {
            high: Some(high),
            defs: defs.iter().map(|p| (FILE.to_owned(), *p)).collect(),
            won: if won {
                vec![FILE.to_owned()]
            } else {
                Vec::new()
            },
            ..Marked::default()
        }
    }

    #[test]
    fn a_mark_is_sure_only_when_nix_agrees() {
        let mark = |m: Marked| m.say(FILE, &[]).0;
        assert_eq!(mark(marked(100, &[100], true)), Mark::Counts);
        assert_eq!(mark(marked(100, &[1000, 100], true)), Mark::Counts);
        assert_eq!(mark(marked(50, &[100], false)), Mark::Overridden);
        // Nix does not list it among the winners, or says a weaker priority won.
        assert_eq!(mark(marked(100, &[100], false)), Mark::NotKnown);
        assert_eq!(mark(marked(100, &[50], true)), Mark::NotKnown);
        assert_eq!(mark(marked(UNDEFINED, &[100], true)), Mark::NotKnown);
        assert_eq!(mark(marked(100, &[], false)), Mark::Off);
        // A renamed option the file's condition leaves alone is not set at all.
        let alias = |defs: &[i64]| Marked {
            alias: Some("Alias of {option}`new`.".to_owned()),
            ..marked(100, defs, false)
        };
        assert_eq!(mark(alias(&[])), Mark::Off);
        assert_eq!(mark(alias(&[100])), Mark::Alias);
    }

    #[test]
    fn names_a_set_gives_are_not_called_counted() {
        let mut m = marked(100, &[100], true);
        m.named = 3;
        m.names = vec!["a".to_owned(), "b.c".to_owned()];
        let words = m.say(FILE, &[]).1;
        assert!(words.contains("names 3: a, \"b.c\", …"), "{words}");
        assert!(words.contains("may be off or overridden"), "{words}");
    }

    fn file_list() -> FileList {
        let module = |file: &str, inline| Module {
            file: file.to_owned(),
            inline,
            declares: false,
        };
        FileList {
            modules: vec![
                module("/np/nixos/modules/z.nix", false),
                module("<unknown-file>", true),
                module("/in/m.nix", false),
                module("/fleet/b.nix", false),
                module("/fleet/a.nix", false),
                module("/fleet/a.nix", true),
            ],
            nixpkgs: "/np/nixos/modules".to_owned(),
            darwin: false,
            roots: vec![
                (String::new(), "/fleet".to_owned()),
                ("extra".to_owned(), "/in".to_owned()),
                ("nixpkgs".to_owned(), "/np".to_owned()),
            ],
        }
    }

    fn listed_view(by: &ByFile) -> Vec<String> {
        by.view().lines.iter().map(|l| l.label.clone()).collect()
    }

    #[test]
    fn the_fleet_comes_first_and_nixpkgs_behind_a_key() {
        let mut by = ByFile::all();
        assert_eq!(by.next(), Some((What::Files, Vec::new(), true)));
        by.answered(&What::Files, &[], Ok(Value::Files(Box::new(file_list()))));
        assert_eq!(
            listed_view(&by),
            ["./a.nix", "./b.nix", "extra: m.nix", "<unknown-file>"]
        );
        assert_eq!(by.view().count, "4 of 5, 1 of nixpkgs hidden");
        assert_eq!(by.view().lines[0].note, "1 inline");
        by.toggle_nixpkgs();
        assert_eq!(
            listed_view(&by).last().unwrap(),
            "nixpkgs: nixos/modules/z.nix"
        );
        by.set_filter("b.nix");
        assert_eq!(listed_view(&by), ["./b.nix"]);
        by.choose();
        assert_eq!(
            by.next(),
            Some((What::FileRows("/fleet/b.nix".to_owned()), Vec::new(), true))
        );
        assert!(by.back(), "to the list");
        assert!(!by.back(), "and out");
    }

    fn row(path: &[&str], found: Found) -> RowFound {
        RowFound {
            path: path.iter().map(|p| (*p).to_owned()).collect(),
            found,
        }
    }

    fn chosen(rows: Vec<RowFound>) -> ByFile {
        let mut by = ByFile::all();
        by.chosen = Some(Chosen::new(FILE, "a".to_owned()));
        by.next();
        by.answered(
            &What::FileRows(FILE.to_owned()),
            &[],
            Ok(Value::FileRows(Box::new(FileRows {
                modules: 1,
                rows,
                ..FileRows::default()
            }))),
        );
        by
    }

    #[test]
    fn marks_are_asked_near_the_cursor_and_a_secret_keeps_its_error() {
        let mut rows: Vec<RowFound> = (0..200)
            .map(|i| row(&[&format!("o{i:03}")], Found::Option))
            .collect();
        rows.push(row(&["password"], Found::Option));
        let mut by = chosen(rows);
        by.move_by(isize::MAX);
        let mut asked = Vec::new();
        while let Some((what, path, reveal)) = by.next() {
            asked.push((path.clone(), reveal));
            by.answered(&what, &path, Err("boom".to_owned()));
        }
        assert_eq!(asked.len(), WINDOW + 1);
        assert_eq!(asked[0].0, [Segment::Attr("password".to_owned())]);
        assert!(!asked[0].1 && asked[1].1);
    }

    #[test]
    fn a_part_that_cannot_be_walked_stays_a_row() {
        let mut by = chosen(vec![
            row(&["a"], Found::Option),
            row(&["a"], Found::Broken(None)),
            row(&["b"], Found::NoOption),
            row(&["_module", "args"], Found::Option),
        ]);
        let lines = by.view().lines;
        assert_eq!(lines.len(), 3);
        assert!(lines[0].note.contains("not a setting"), "{}", lines[0].note);
        assert!(lines[1].note.starts_with("cannot be walked"));
        assert!(lines[2].note.starts_with("no option"));
        assert_eq!(by.next().map(|(_, p, _)| p.len()), Some(2));
        by.set_filter("b");
        assert_eq!(by.row_path(), Some(vec![Segment::Attr("b".to_owned())]));
    }

    #[test]
    fn a_late_mark_of_another_file_is_not_this_ones() {
        let mut by = chosen(vec![row(&["a"], Found::Option)]);
        let (_, path, _) = by.next().unwrap();
        let counts = Value::Marked(Box::new(marked(100, &[100], true)));
        by.answered(
            &What::FileRow("/s/b.nix".to_owned()),
            &path,
            Ok(counts.clone()),
        );
        assert_eq!(by.view().lines[0].note, "…");
        by.answered(&What::FileRow(FILE.to_owned()), &path, Ok(counts));
        assert_eq!(by.view().lines[0].note, "counts: plain (100)");
    }

    #[test]
    fn a_row_says_where_else_it_was_set_and_an_old_name() {
        let mut m = marked(100, &[100], true);
        m.defs.push(("/other.nix".to_owned(), 100));
        m.won.push("/other.nix".to_owned());
        assert!(m.say(FILE, &[]).1.contains("set here as /other.nix"));
        assert!(!m.say(FILE, &[]).1.contains("old name"));
        m.hidden = true;
        let (mark, words) = m.say(FILE, &[]);
        assert_eq!(mark, Mark::Counts);
        assert!(words.contains("perhaps an old name"), "{words}");
    }

    #[test]
    fn slow_marks_wait_for_the_cursor_and_go_last() {
        let mut by = chosen(vec![
            row(&["assertions"], Found::Option),
            row(&["boot"], Found::Option),
            row(&["system", "build"], Found::Option),
            row(&["warnings"], Found::Option),
        ]);
        let asked = |by: &mut ByFile| {
            let mut out = Vec::new();
            while let Some((what, path, _)) = by.next() {
                out.push(super::super::show_path("", &path));
                by.answered(&what, &path, Err("no".to_owned()));
            }
            out
        };
        // The cursor is on the first row, a slow one: it is asked after the others.
        assert_eq!(asked(&mut by), [".boot", ".assertions"]);
        assert!(by.view().lines[3].note.starts_with("slow to tell"));
        by.move_by(3);
        assert_eq!(asked(&mut by), [".warnings"]);
    }

    #[test]
    fn a_given_up_mark_is_not_left_waiting() {
        let mut by = chosen(vec![row(&["a"], Found::Option)]);
        let (what, ..) = by.next().unwrap();
        by.give_up(&what);
        assert!(by.view().lines[0].note.starts_with("given up"));
    }

    #[test]
    fn a_new_filter_starts_at_its_first_row() {
        let mut by = chosen(vec![
            row(&["a"], Found::Option),
            row(&["ab"], Found::Option),
        ]);
        by.move_by(1);
        by.set_filter("a");
        assert_eq!(by.view().cursor, 0);
    }

    #[test]
    fn a_definition_file_that_is_no_module_is_offered() {
        let found = Origin {
            winners: Some(Ok(vec!["/fleet/a.nix".to_owned(), "/gone.nix".to_owned()])),
            ..Origin::default()
        };
        let mut by = ByFile::of(&found).unwrap();
        by.next();
        by.answered(&What::Files, &[], Ok(Value::Files(Box::new(file_list()))));
        assert_eq!(listed_view(&by), ["./a.nix", "/gone.nix"]);
        assert_eq!(by.view().lines[1].note, "no module of the top level");
    }

    #[test]
    fn other_names_are_not_taken_for_the_fleets() {
        let mut list = file_list();
        list.modules.clear();
        for file in ["/fleet-x/a.nix", "./c.nix"] {
            list.modules.push(Module {
                file: file.to_owned(),
                inline: false,
                declares: false,
            });
        }
        list.darwin = true;
        list.modules.push(Module {
            file: "/np/nixos/modules/z.nix".to_owned(),
            inline: false,
            declares: false,
        });
        let mut by = ByFile::all();
        by.next();
        by.answered(&What::Files, &[], Ok(Value::Files(Box::new(list))));
        assert_eq!(listed_view(&by), ["/fleet-x/a.nix", "_file = \"./c.nix\""]);
        assert!(
            by.view()
                .lines
                .iter()
                .all(|l| l.note.starts_with("not a file"))
        );
        assert!(by.view().count.ends_with("of nix-darwin hidden"));
    }
}
