//! What the inputs view (`:inputs`) says: a row for each direct input of the fleet's flake.

use auspex_core::{InputsRead, InputsState, InputsView};
use auspex_domain::inputs::{Age, Input, Inputs, Locked, Target, age, date};
use auspex_domain::text::sanitize_line;
use unicode_width::UnicodeWidthStr as _;

/// The one sentence on what an age means.
const MEANING: &str = "An age is the date of the locked commit (for a tarball or a path, of its newest \
                       file): not when the lock was updated, and not whether anything newer exists.";

/// The widest name column of the table; a longer name has the rows stacked.
const NAME_CELLS: usize = 24;

/// What a line is, for styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An input.
    Row,
    /// auspex's own words.
    Note,
    /// Something to look at: no lock to read, an age that is not known or not believable.
    Trouble,
}

fn age_words(now: i64, modified: i64) -> String {
    match age(now, modified) {
        Age::Days(0) => "<1 d".to_owned(),
        Age::Days(n) => format!("{n} d"),
        Age::Future => "in the future".to_owned(),
    }
}

/// The view's title: how many inputs, and the oldest age.
#[must_use]
pub fn title(view: &InputsView) -> String {
    let InputsState::Read(InputsRead { inputs, now }) = &view.state else {
        return "flake inputs".to_owned();
    };
    if inputs.direct == 0 {
        return "flake inputs: 0".to_owned();
    }
    let oldest = inputs
        .oldest
        .map_or_else(|| "unknown".to_owned(), |t| age_words(*now, t));
    let unknown = match inputs.unknown {
        n if n > 0 && inputs.oldest.is_some() => format!(", {n} unknown"),
        _ => String::new(),
    };
    format!("flake inputs: {} · oldest {oldest}{unknown}", inputs.direct)
}

/// One row's parts.
struct Parts {
    kind: Kind,
    name: String,
    /// Age, date, revision and `pinned`; `None` for a row that is only words.
    columns: Option<[String; 4]>,
    /// The source, or the words.
    last: String,
}

fn parts(input: &Input, now: i64) -> Parts {
    let name = sanitize_line(&input.name);
    let words = |kind, name, last| Parts {
        kind,
        name,
        columns: None,
        last,
    };
    match &input.locked {
        Locked::Node {
            modified,
            source,
            rev,
            pinned,
        } => {
            let kind = match modified {
                Some(t) if *t <= now => Kind::Row,
                _ => Kind::Trouble,
            };
            let or_dash = |s: &str| {
                if s.is_empty() {
                    "-".to_owned()
                } else {
                    sanitize_line(s)
                }
            };
            Parts {
                kind,
                name,
                columns: Some([
                    modified.map_or_else(|| "unknown".to_owned(), |t| age_words(now, t)),
                    modified.map_or_else(|| "-".to_owned(), date),
                    or_dash(rev),
                    if *pinned { "pinned" } else { "" }.to_owned(),
                ]),
                last: or_dash(source),
            }
        }
        Locked::Follows { path, target } => {
            let path = sanitize_line(path);
            let what = if path.is_empty() {
                "follows the flake itself".to_owned()
            } else {
                format!("follows {path}")
            };
            match target {
                Target::Found => words(Kind::Note, name, what),
                Target::Nowhere => words(Kind::Trouble, name, format!("{what} (leads nowhere)")),
                Target::Loops => words(Kind::Trouble, name, format!("{what} (goes round)")),
            }
        }
        Locked::Missing => words(
            Kind::Trouble,
            name,
            "unknown: not in the lock file".to_owned(),
        ),
    }
}

fn pad(text: &str, cells: usize) -> String {
    format!("{text}{}", " ".repeat(cells.saturating_sub(text.width())))
}

/// One line a row when every row fits, else the name and its age above the rest.
fn rows(
    inputs: &Inputs,
    now: i64,
    width: usize,
    wrap: &impl Fn(&str, usize) -> Vec<String>,
) -> Vec<(Kind, String)> {
    let all: Vec<Parts> = inputs.rows.iter().map(|i| parts(i, now)).collect();
    let widest = |f: &dyn Fn(&Parts) -> usize| all.iter().map(f).max().unwrap_or(0);
    let names = widest(&|p| p.name.width());
    let column = |i: usize| widest(&|p| p.columns.as_ref().map_or(0, |c| c[i].width()));
    let cells = [column(0), column(1), column(2), column(3)];
    let table: Vec<String> = all
        .iter()
        .map(|p| {
            let mut line = pad(&p.name, names);
            if let Some(columns) = &p.columns {
                for (text, cells) in columns.iter().zip(cells) {
                    if cells > 0 {
                        line.push(' ');
                        line.push_str(&pad(text, cells));
                    }
                }
            }
            line.push(' ');
            line.push_str(&p.last);
            line
        })
        .collect();
    if names <= NAME_CELLS && table.iter().all(|l| l.width() <= width) {
        return all.iter().map(|p| p.kind).zip(table).collect();
    }
    let mut out = Vec::new();
    for p in all {
        let (head, rest) = match &p.columns {
            Some([age, date, rev, pinned]) => (
                format!("{}  {age}  {pinned}", p.name),
                format!("{date}  {rev}  {}", p.last),
            ),
            None => (p.name.clone(), p.last.clone()),
        };
        out.extend(
            wrap(head.trim_end(), width)
                .into_iter()
                .map(|l| (p.kind, l)),
        );
        let room = width.saturating_sub(2).max(1);
        out.extend(
            wrap(&rest, room)
                .into_iter()
                .map(|l| (p.kind, format!("  {l}"))),
        );
    }
    out
}

/// The view's lines at `width` cells.
#[must_use]
pub fn lines(
    view: &InputsView,
    width: usize,
    wrap: impl Fn(&str, usize) -> Vec<String>,
) -> Vec<(Kind, String)> {
    let said = |kind, text: &str| -> Vec<(Kind, String)> {
        wrap(text, width).into_iter().map(|l| (kind, l)).collect()
    };
    let (inputs, now) = match &view.state {
        InputsState::Loading => return said(Kind::Note, "reading flake.lock…"),
        InputsState::Failed(why) => return said(Kind::Trouble, &sanitize_line(why)),
        InputsState::Read(read) => (&read.inputs, read.now),
    };
    let mut out = said(Kind::Note, MEANING);
    if inputs.direct == 0 {
        out.extend(said(Kind::Note, "the flake has no inputs"));
    }
    out.extend(rows(inputs, now, width, &wrap));
    let more = inputs.direct.saturating_sub(inputs.rows.len());
    if more > 0 {
        out.extend(said(
            Kind::Note,
            &format!("{more} more inputs, the newest or only following, are not shown"),
        ));
    }
    match inputs.transitive {
        0 => {}
        1 => out.extend(said(Kind::Note, "and 1 transitive input, not listed")),
        n => out.extend(said(
            Kind::Note,
            &format!("and {n} transitive inputs, not listed"),
        )),
    }
    out
}
