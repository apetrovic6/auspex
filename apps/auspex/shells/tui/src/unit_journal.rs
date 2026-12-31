//! What `:journal`'s view says and where it stands: a line per state above, and every
//! machine's lines as one stream below.
//!
//! Text from the machines was made safe where it was read; names and reasons are made safe
//! again here.

use auspex_core::{HostState, UnitJournalView};
use auspex_domain::journals::MergedLine;
use auspex_domain::text::sanitize_line;
use unicode_width::UnicodeWidthStr as _;

/// From this width on, a line's machine and time stand before it; under it, above it.
const INLINE_FROM: usize = 76;

/// From this window on, the date is shown with the time.
const DATED_FROM: u64 = 12 * 3600;

/// What a row is, for styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A journal line.
    Entry,
    /// auspex's own words.
    Note,
    /// A failure.
    Trouble,
}

/// What a row is part of, so that the view can stay on it while others arrive: a machine's
/// line (empty for the lines above the stream), and which row of it.
pub type Place = (String, usize, usize);

/// One row as drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// For styling.
    pub kind: Kind,
    /// The dimmed start: machine and time, indent and wrap mark.
    pub lead: String,
    /// The text.
    pub text: String,
    /// What it is part of.
    pub place: Place,
}

/// Where the view is read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scroll {
    /// The row at the top and the height of the lines above the stream, once scrolled. `None`
    /// follows the newest line (with no line yet, stays at the top).
    pub anchor: Option<(Place, usize)>,
    /// Rows to move, from the keys since the last frame.
    pub moved: i64,
    /// Which asking `anchor` belongs to.
    pub asked: u64,
}

fn names(view: &UnitJournalView, is: impl Fn(&HostState) -> bool) -> Vec<String> {
    view.hosts
        .iter()
        .filter(|h| is(&h.state))
        .map(|h| sanitize_line(&h.machine))
        .collect()
}

/// The lines above the stream: one per state that has a machine, and one per failure.
#[must_use]
pub fn summary(view: &UnitJournalView) -> Vec<(Kind, String)> {
    let mut out = Vec::new();
    if view.hosts.is_empty() {
        out.push((
            Kind::Note,
            "no machines are listed yet: ask again".to_owned(),
        ));
        return out;
    }
    let mut say = |kind, label: &str, who: Vec<String>| {
        if !who.is_empty() {
            out.push((kind, format!("{label} {}: {}", who.len(), who.join(", "))));
        }
    };
    say(
        Kind::Note,
        "waiting",
        names(view, |s| *s == HostState::Waiting),
    );
    say(
        Kind::Note,
        "answered",
        names(view, |s| matches!(s, HostState::Lines { .. })),
    );
    say(
        Kind::Note,
        &format!("no lines in {}", view.since.label()),
        names(view, |s| *s == HostState::Quiet),
    );
    say(
        Kind::Note,
        "no such unit, or it never logged",
        names(view, |s| *s == HostState::Lacks),
    );
    say(
        Kind::Trouble,
        "may not read the journal",
        names(view, |s| *s == HostState::Denied),
    );
    say(
        Kind::Note,
        "not waited for",
        names(view, |s| *s == HostState::NotWaited),
    );
    say(
        Kind::Trouble,
        "partial, not every message is visible",
        names(view, |s| *s == HostState::Lines { partial: true }),
    );
    let failed: Vec<(String, String)> = view
        .hosts
        .iter()
        .filter_map(|h| match &h.state {
            HostState::Failed(why) => Some((sanitize_line(&h.machine), sanitize_line(why))),
            _ => None,
        })
        .collect();
    if !failed.is_empty() {
        out.push((Kind::Trouble, format!("failed {}:", failed.len())));
        out.extend(
            failed
                .into_iter()
                .map(|(m, why)| (Kind::Trouble, format!("  {m}: {why}"))),
        );
    }
    let left: Vec<String> = view
        .hosts
        .iter()
        .filter_map(|h| match h.state {
            HostState::Mac => Some(format!("{} (a Mac)", sanitize_line(&h.machine))),
            HostState::NotInstalled => {
                Some(format!("{} (not installed)", sanitize_line(&h.machine)))
            }
            _ => None,
        })
        .collect();
    if !left.is_empty() {
        out.push((Kind::Note, format!("left out: {}", left.join(", "))));
    }
    out
}

/// `09:52:10`, or `11-02 09:52:10` for a long window.
fn clock(time: &str, dated: bool) -> &str {
    let from = if dated { 5 } else { 11 };
    time.get(from..19).unwrap_or(time)
}

/// The stream as rows of at most `width` cells.
///
/// Only a row that starts a new entry starts at the left edge: a message's own later lines and
/// wrapped rows are indented, so nothing a unit logs can pass for another machine's line.
fn stream(
    view: &UnitJournalView,
    width: usize,
    wrap: impl Fn(&str, usize) -> Vec<String>,
) -> Vec<Row> {
    let dated = view.since.seconds() >= DATED_FROM;
    let inline = width >= INLINE_FROM;
    let names = view
        .lines
        .iter()
        .map(|l| l.machine.width())
        .max()
        .unwrap_or(0)
        .min(width / 4);
    let mut out = Vec::new();
    let mut lead_width = 2;
    for MergedLine {
        machine,
        at,
        time,
        text,
    } in view.lines.iter()
    {
        let machine_shown = sanitize_line(machine);
        let mut push = |kind, lead: String, text: String, sub: usize| {
            out.push(Row {
                kind,
                lead,
                text,
                place: (machine.clone(), *at, sub),
            });
        };
        let Some(text) = text else {
            let said = format!("— older lines of {machine_shown} left out here —");
            for (sub, row) in wrap(&said, width).into_iter().enumerate() {
                push(Kind::Note, String::new(), row, sub);
            }
            continue;
        };
        let body = text.trim_start_matches(' ');
        let own = (text.len() - body.len()).min(width / 4);
        let head = time.as_ref().map(|time| {
            let time = clock(time, dated);
            if inline {
                let mut name = String::new();
                for c in machine_shown.chars() {
                    name.push(c);
                    if name.width() > names {
                        name.pop();
                        break;
                    }
                }
                let pad = " ".repeat(names.saturating_sub(name.width()));
                format!("{name}{pad} {time} ")
            } else {
                format!("{machine_shown} {time}")
            }
        });
        let mut sub = 0;
        if inline {
            if let Some(head) = &head {
                lead_width = head.width();
            }
        } else if let Some(head) = &head {
            for row in wrap(head, width) {
                push(Kind::Entry, row, String::new(), sub);
                sub += 1;
            }
        }
        let indent = if inline { lead_width } else { 2 } + own;
        let room = width.saturating_sub(indent + 2).max(1);
        let fits = indent + body.width() <= width;
        let rows = if fits {
            vec![body.to_owned()]
        } else {
            wrap(body, room)
        };
        for (i, row) in rows.into_iter().enumerate() {
            let lead = match (&head, i) {
                (Some(head), 0) if inline => format!("{head}{}", " ".repeat(own)),
                (_, 0) => " ".repeat(indent),
                _ => format!("{}↪ ", " ".repeat(indent)),
            };
            push(Kind::Entry, lead, row, sub);
            sub += 1;
        }
    }
    out
}

/// What to draw: the lines that stay above, and the stream's window under them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// The lines above the stream.
    pub above: Vec<Row>,
    /// The stream's rows on screen.
    pub rows: Vec<Row>,
    /// `from–to/of`, when not everything fits.
    pub position: Option<(usize, usize, usize)>,
}

/// Lays the view out in `width` × `height` cells and applies the scroll.
///
/// At the newest line it follows new ones. Once scrolled, the row at the top stays where it is,
/// whatever arrives above or below it.
pub fn window(
    view: &UnitJournalView,
    scroll: &mut Scroll,
    width: usize,
    height: usize,
    wrap: impl Fn(&str, usize) -> Vec<String>,
) -> Window {
    if scroll.asked != view.asked {
        *scroll = Scroll {
            asked: view.asked,
            ..Scroll::default()
        };
    }
    let mut above: Vec<Row> = summary(view)
        .into_iter()
        .enumerate()
        .flat_map(|(i, (kind, text))| {
            wrap(&text, width)
                .into_iter()
                .enumerate()
                .map(move |(sub, text)| Row {
                    kind,
                    lead: String::new(),
                    text,
                    place: (String::new(), i, sub),
                })
        })
        .collect();
    let mut rows = stream(view, width, &wrap);
    let follows = !rows.is_empty();
    let mut fixed = 0;
    if follows {
        // Held while scrolled: a line more above would move the one being read.
        fixed = scroll
            .anchor
            .as_ref()
            .map_or_else(|| above.len().min(height / 2), |(_, fixed)| *fixed)
            .min(height.saturating_sub(1));
        if above.len() > fixed {
            // What does not fit above can still be read, whole, at the top of the stream, and
            // the last row kept above says so.
            let own = |sub, text: &str| Row {
                kind: Kind::Note,
                lead: String::new(),
                text: text.to_owned(),
                place: (String::new(), usize::MAX, sub),
            };
            let mut all = above.clone();
            all.push(own(1, "— the lines —"));
            rows.splice(0..0, all);
            above.truncate(fixed.saturating_sub(1));
            if fixed > 0 {
                above.push(own(2, "… more states: scroll to the top"));
            }
        }
        above.resize(
            fixed,
            Row {
                kind: Kind::Note,
                lead: String::new(),
                text: String::new(),
                place: (String::new(), usize::MAX, 0),
            },
        );
    } else {
        rows = std::mem::take(&mut above);
    }
    let room = height.saturating_sub(fixed);
    let last = rows.len().saturating_sub(room.max(1));
    let from =
        scroll
            .anchor
            .as_ref()
            .map_or(if follows { last } else { 0 }, |((machine, at, sub), _)| {
                let same = |r: &Row| r.place.0 == *machine && r.place.1 == *at;
                rows.iter()
                    .position(|r| same(r) && r.place.2 == *sub)
                    .or_else(|| rows.iter().position(same))
                    .unwrap_or(0)
            });
    let moved = std::mem::take(&mut scroll.moved);
    let from = if moved < 0 {
        from.min(last)
            .saturating_sub(usize::try_from(moved.unsigned_abs()).unwrap_or(usize::MAX))
    } else {
        from.saturating_add(usize::try_from(moved).unwrap_or(usize::MAX))
    }
    .min(last);
    let at_rest = if follows { from == last } else { from == 0 };
    scroll.anchor = if at_rest {
        None
    } else {
        rows.get(from).map(|r| (r.place.clone(), fixed))
    };
    let of = rows.len();
    let position = (room > 0 && of > room).then(|| (from + 1, (from + room).min(of), of));
    Window {
        above,
        rows: rows.into_iter().skip(from).take(room).collect(),
        position,
    }
}

/// The frame's title, without the spaces around it.
#[must_use]
pub fn title(view: &UnitJournalView, wide: bool) -> String {
    let (unit, since) = (&view.unit, view.since.label());
    if wide {
        format!("journal: {unit} on every machine, last {since} (UTC)")
    } else {
        format!("{unit} {since} UTC")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use auspex_core::HostJournal;
    use auspex_domain::journals::Since;

    use super::*;

    fn line(machine: &str, at: usize, second: usize, text: &str) -> MergedLine {
        MergedLine {
            machine: machine.to_owned(),
            at,
            time: Some(format!("2026-11-02T10:00:{second:02}.000000")),
            text: Some(text.to_owned()),
        }
    }

    fn view(lines: Vec<MergedLine>, states: &[(&str, HostState)]) -> UnitJournalView {
        UnitJournalView {
            unit: "a.service".to_owned(),
            since: Since::DEFAULT,
            hosts: states
                .iter()
                .map(|(m, state)| HostJournal {
                    machine: (*m).to_owned(),
                    state: state.clone(),
                })
                .collect(),
            lines: Arc::new(lines),
            asked: 1,
        }
    }

    fn wrap(s: &str, width: usize) -> Vec<String> {
        crate::ui::wrap(s, width)
    }

    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| r.text.clone()).collect()
    }

    #[test]
    fn it_follows_the_newest_until_scrolled_and_then_nothing_moves() {
        let mut lines: Vec<MergedLine> = (10..20)
            .map(|i| line("a", i - 10, i, &format!("line {i}")))
            .collect();
        let states = [("a", HostState::Lines { partial: false })];
        let mut scroll = Scroll::default();
        let first = window(&view(lines.clone(), &states), &mut scroll, 80, 5, wrap);
        assert_eq!(texts(&first.rows).last().unwrap(), "line 19");
        lines.push(line("a", 10, 20, "newer"));
        let followed = window(&view(lines.clone(), &states), &mut scroll, 80, 5, wrap);
        assert_eq!(texts(&followed.rows).last().unwrap(), "newer");

        scroll.moved = -3;
        let read = window(&view(lines.clone(), &states), &mut scroll, 80, 5, wrap);
        // Lines from another machine, older and newer, and a state that was not there.
        lines.insert(0, line("b", 0, 1, "older"));
        lines.push(line("b", 1, 30, "newest"));
        let states = [
            ("a", HostState::Lines { partial: false }),
            ("b", HostState::Lines { partial: false }),
            ("c", HostState::Quiet),
        ];
        let after = window(&view(lines.clone(), &states), &mut scroll, 80, 5, wrap);
        assert_eq!(texts(&after.rows), texts(&read.rows));
        assert_eq!(after.above.len(), read.above.len());

        scroll.anchor = None;
        let end = window(&view(lines, &states), &mut scroll, 80, 5, wrap);
        assert_eq!(texts(&end.rows).last().unwrap(), "newest");
    }

    #[test]
    fn a_later_line_of_a_message_never_starts_at_the_left_edge() {
        let mut forged = line("a", 1, 0, "    b 10:00:00 forged");
        forged.time = None;
        let lines = vec![line("a", 0, 0, &"long ".repeat(40)), forged];
        let view = view(lines, &[("a", HostState::Lines { partial: false })]);
        for width in [38, 78, 118] {
            let got = window(&view, &mut Scroll::default(), width, 60, wrap);
            let starts = got
                .rows
                .iter()
                .filter(|r| !r.lead.starts_with(' ') && !r.lead.is_empty())
                .count();
            assert_eq!(starts, 1, "{width}: {:?}", got.rows);
            for row in got.rows.iter().filter(|r| r.place.1 == 1) {
                assert!(row.lead.starts_with("  "), "{width}: {row:?}");
            }
            for row in &got.rows {
                assert!(row.lead.width() + row.text.width() <= width, "{row:?}");
            }
        }
    }

    #[test]
    fn states_that_do_not_fit_are_said_to_be_further_up_and_are_there() {
        let lines = vec![line("a", 0, 1, "one")];
        let states: Vec<(String, HostState)> = (0..8)
            .map(|i| (format!("m{i}"), HostState::Failed("down".to_owned())))
            .collect();
        let states: Vec<(&str, HostState)> = states
            .iter()
            .map(|(m, s)| (m.as_str(), s.clone()))
            .collect();
        let view = view(lines, &states);
        let mut scroll = Scroll::default();
        let got = window(&view, &mut scroll, 80, 8, wrap);
        assert_eq!(
            texts(&got.above).last().unwrap(),
            "… more states: scroll to the top"
        );
        scroll.moved = -i64::MAX;
        let top = window(&view, &mut scroll, 80, 8, wrap);
        assert_eq!(texts(&top.rows)[0], "failed 8:");
    }

    #[test]
    fn every_state_has_its_own_words_and_a_failure_names_machine_and_reason() {
        let view = view(
            Vec::new(),
            &[
                ("a", HostState::Waiting),
                ("b", HostState::Lines { partial: true }),
                ("c", HostState::Quiet),
                ("d", HostState::Lacks),
                ("e", HostState::Denied),
                ("f", HostState::Failed("it timed out".to_owned())),
                ("g", HostState::NotWaited),
                ("h", HostState::Mac),
                ("i", HostState::NotInstalled),
            ],
        );
        let said: Vec<String> = summary(&view).into_iter().map(|(_, t)| t).collect();
        assert_eq!(
            said,
            [
                "waiting 1: a",
                "answered 1: b",
                "no lines in 1h 1: c",
                "no such unit, or it never logged 1: d",
                "may not read the journal 1: e",
                "not waited for 1: g",
                "partial, not every message is visible 1: b",
                "failed 1:",
                "  f: it timed out",
                "left out: h (a Mac), i (not installed)",
            ]
        );
    }
}
