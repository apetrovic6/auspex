//! What `:journal`'s view says and where it stands: a line per state above, and every
//! machine's lines as one stream below.
//!
//! Text from the machines was made safe where it was read; names and reasons are made safe
//! again here.

use std::collections::{BTreeMap, BTreeSet};

use auspex_core::{HostState, UnitJournalView};
use auspex_domain::journals::MergedLine;
use auspex_domain::text::sanitize_line;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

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
    /// Its entry's time; empty for a row that is no journal line.
    pub time: String,
}

/// The row a scrolled view holds on to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    place: Place,
    /// How far below the top of the stream's window it is.
    offset: usize,
    /// Its time, to find the nearest line when it is dropped; empty for no journal line.
    time: String,
    /// The height of the lines above the stream, held while scrolled.
    fixed: usize,
}

/// Where the view is read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scroll {
    /// `None` follows the newest line (with no line yet, stays at the top).
    pub anchor: Option<Anchor>,
    /// Rows to move, from the keys since the last frame.
    pub moved: i64,
    /// Which asking `anchor` belongs to.
    pub asked: u64,
    /// The line held was dropped, and the nearest is shown; until the next move.
    pub lost: bool,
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
    // Each machine is in exactly one numbered line, so the numbers add up to the fleet.
    let mut say = |kind, label: &str, who: Vec<String>| {
        if !who.is_empty() {
            out.push((kind, format!("{label}: {} ({})", who.len(), who.join(", "))));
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
        "no line of it in this journal",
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
    let failed: Vec<(String, String)> = view
        .hosts
        .iter()
        .filter_map(|h| match &h.state {
            HostState::Failed(why) => Some((sanitize_line(&h.machine), sanitize_line(why))),
            _ => None,
        })
        .collect();
    if !failed.is_empty() {
        out.push((Kind::Trouble, format!("failed: {}", failed.len())));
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
            HostState::Mac => Some(format!("{}: a Mac", sanitize_line(&h.machine))),
            HostState::NotInstalled => {
                Some(format!("{}: not installed", sanitize_line(&h.machine)))
            }
            _ => None,
        })
        .collect();
    if !left.is_empty() {
        out.push((
            Kind::Note,
            format!("left out: {} ({})", left.len(), left.join(", ")),
        ));
    }
    remarks(view, &mut out);
    out
}

/// Remarks on machines counted above, so with no number of machines of their own.
fn remarks(view: &UnitJournalView, out: &mut Vec<(Kind, String)>) {
    let partial = names(view, |s| {
        matches!(s, HostState::Lines { partial: true, .. })
    });
    if !partial.is_empty() {
        out.push((
            Kind::Trouble,
            format!(
                "partial, not every message is visible on {}",
                partial.join(", ")
            ),
        ));
    }
    for host in &view.hosts {
        if let HostState::Lines { unread, .. } = host.state
            && unread > 0
        {
            out.push((
                Kind::Trouble,
                format!(
                    "lines of {} that could not be read: {unread}",
                    sanitize_line(&host.machine)
                ),
            ));
        }
    }
}

/// `name` in at most `cells`, cut in the middle: its end is often what tells machines apart.
fn shorten(name: &str, cells: usize) -> String {
    if name.width() <= cells {
        return name.to_owned();
    }
    let keep = cells.saturating_sub(1);
    let fit = |chars: &mut dyn Iterator<Item = char>, mut room: usize| {
        let mut out = Vec::new();
        for c in chars {
            let w = c.width().unwrap_or(0);
            if w > room {
                break;
            }
            room -= w;
            out.push(c);
        }
        out
    };
    let head: String = fit(&mut name.chars(), keep / 2).into_iter().collect();
    let mut tail = fit(&mut name.chars().rev(), keep - keep / 2);
    tail.reverse();
    format!("{head}…{}", tail.into_iter().collect::<String>())
}

/// The names as they stand before the lines, and the cells they take: no two machines alike.
/// A quarter of the width, up to half where that is what tells them apart; `None` when even
/// that does not, and the name goes above its line.
fn short_names(view: &UnitJournalView, width: usize) -> Option<(BTreeMap<&str, String>, usize)> {
    let machines: BTreeSet<&str> = view.lines.iter().map(|l| l.machine.as_str()).collect();
    let longest = machines
        .iter()
        .map(|m| sanitize_line(m).width())
        .max()
        .unwrap_or(0);
    (longest.min(width / 4)..=longest.min(width / 2)).find_map(|cells| {
        let short: BTreeMap<&str, String> = machines
            .iter()
            .map(|m| (*m, shorten(&sanitize_line(m), cells)))
            .collect();
        let distinct: BTreeSet<&String> = short.values().collect();
        (distinct.len() == short.len()).then_some((short, cells))
    })
}

/// `09:52:10`, or `11-02 09:52:10` for a long window.
fn clock(time: &str, dated: bool) -> String {
    let from = if dated { 5 } else { 11 };
    time.get(from..19).unwrap_or(time).replace('T', " ")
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
    let short = (width >= INLINE_FROM)
        .then(|| short_names(view, width))
        .flatten();
    let inline = short.is_some();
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
        let stamp = if time.is_some() {
            time.clone().unwrap_or_default()
        } else if text.is_some() {
            // A later line of the message before it, which may be another machine's row here
            // only in name: the merge keeps a message together.
            out.last().map(|r: &Row| r.time.clone()).unwrap_or_default()
        } else {
            String::new()
        };
        let mut push = |kind, lead: String, text: String, sub: usize| {
            out.push(Row {
                kind,
                lead,
                text,
                place: (machine.clone(), *at, sub),
                time: stamp.clone(),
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
            if let Some((short, cells)) = &short {
                let name = &short[machine.as_str()];
                let pad = " ".repeat(cells.saturating_sub(name.width()));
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
    /// The line that was held is gone, and the nearest one is shown.
    pub lost: bool,
}

/// The anchor of a view scrolled to the row `from`.
fn hold(rows: &[Row], from: usize, fixed: usize) -> Option<Anchor> {
    // A journal line rather than a mark: a mark moves when more is cut.
    let marked = rows
        .get(from)
        .is_some_and(|r| r.time.is_empty() && !r.place.0.is_empty());
    let held = if marked {
        rows.iter()
            .skip(from)
            .position(|r| !r.time.is_empty())
            .map_or(from, |i| from + i)
    } else {
        from
    };
    rows.get(held).map(|r| Anchor {
        place: r.place.clone(),
        offset: held - from,
        time: r.time.clone(),
        fixed,
    })
}

/// The row a scrolled view starts at now, and whether the line it held is gone.
fn held_at(rows: &[Row], a: &Anchor) -> (usize, bool) {
    let same = |r: &Row| r.place.0 == a.place.0 && r.place.1 == a.place.1;
    let held = rows
        .iter()
        .position(|r| same(r) && r.place.2 == a.place.2)
        .or_else(|| rows.iter().position(same));
    let lost = held.is_none() && !a.time.is_empty();
    let found = held.or_else(|| {
        if !lost {
            return None;
        }
        rows.iter()
            .position(|r| !r.time.is_empty() && r.time >= a.time)
            .or_else(|| rows.iter().rposition(|r| !r.time.is_empty()))
    });
    (found.map_or(0, |i| i.saturating_sub(a.offset)), lost)
}

/// Lays the view out in `width` × `height` cells and applies the scroll.
///
/// At the newest line it follows new ones. Once scrolled, the line held stays where it is,
/// whatever arrives above or below it; if it is dropped, the nearest in time takes its place.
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
    let note = |sub, kind, text: String| Row {
        kind,
        lead: String::new(),
        text,
        place: (String::new(), usize::MAX, sub),
        time: String::new(),
    };
    let mut above: Vec<Row> = summary(view)
        .into_iter()
        .enumerate()
        .flat_map(|(i, (kind, text))| {
            wrap(&text, width)
                .into_iter()
                .enumerate()
                .map(move |(sub, text)| Row {
                    place: (String::new(), i, sub),
                    ..note(0, kind, text)
                })
        })
        .collect();
    let mut rows = stream(view, width, &wrap);
    let follows = !rows.is_empty();
    let mut fixed = 0;
    // How many rows at the top of the stream repeat the states.
    let mut repeated = 0;
    if follows {
        // Held while scrolled: a line more above would move the one being read.
        fixed = scroll
            .anchor
            .as_ref()
            .map_or_else(|| above.len().min(height / 2), |a| a.fixed)
            .min(height.saturating_sub(1));
        if above.len() > fixed {
            // What does not fit above can still be read, whole, at the top of the stream, and
            // the last row kept above says so.
            let mut all = above.clone();
            all.push(note(1, Kind::Note, "— the lines —".to_owned()));
            repeated = all.len();
            rows.splice(0..0, all);
            above.truncate(fixed.saturating_sub(1));
            if fixed > 0 {
                let more = "… more states: scroll to the top".to_owned();
                above.push(note(2, Kind::Note, more));
            }
        }
        above.resize(fixed, note(0, Kind::Note, String::new()));
    } else {
        rows = std::mem::take(&mut above);
    }
    let room = height.saturating_sub(fixed);
    let last = rows.len().saturating_sub(room.max(1));
    // Where the view is when nothing was scrolled. Never in the middle of the states: they are
    // above, or one sees the lines from their start.
    // Nor in the middle of an entry, whose first row says which machine it is.
    let rest = if follows {
        let low = last.max(repeated);
        let starts = |i: usize| {
            i == 0
                || (rows[i - 1].place.0.as_str(), rows[i - 1].place.1)
                    != (rows[i].place.0.as_str(), rows[i].place.1)
        };
        (low..rows.len()).find(|&i| starts(i)).unwrap_or(low)
    } else {
        0
    };
    let moved = std::mem::take(&mut scroll.moved);
    if moved != 0 || scroll.anchor.is_none() {
        scroll.lost = false;
    }
    let mut from = match &scroll.anchor {
        None => rest,
        Some(a) => {
            let (at, dropped) = held_at(&rows, a);
            scroll.lost |= dropped;
            at
        }
    };
    if moved != 0 {
        let by = usize::try_from(moved.unsigned_abs()).unwrap_or(usize::MAX);
        let most = if follows { rest } else { last };
        from = if moved < 0 {
            from.min(most).saturating_sub(by)
        } else {
            from.saturating_add(by).min(most)
        };
    }
    scroll.anchor = if from == rest {
        scroll.lost = false;
        None
    } else {
        hold(&rows, from, fixed)
    };
    let of = rows.len();
    let position = (room > 0 && of > room).then(|| (from + 1, (from + room).min(of), of));
    Window {
        above,
        rows: rows.into_iter().skip(from).take(room).collect(),
        position,
        lost: scroll.lost,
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
        let states = [(
            "a",
            HostState::Lines {
                partial: false,
                unread: 0,
            },
        )];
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
            (
                "a",
                HostState::Lines {
                    partial: false,
                    unread: 0,
                },
            ),
            (
                "b",
                HostState::Lines {
                    partial: false,
                    unread: 0,
                },
            ),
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
        let view = view(
            lines,
            &[(
                "a",
                HostState::Lines {
                    partial: false,
                    unread: 0,
                },
            )],
        );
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
        assert_eq!(texts(&top.rows)[0], "failed: 8");
    }

    #[test]
    fn every_state_has_its_own_words_and_a_failure_names_machine_and_reason() {
        let view = view(
            Vec::new(),
            &[
                ("a", HostState::Waiting),
                (
                    "b",
                    HostState::Lines {
                        partial: true,
                        unread: 2,
                    },
                ),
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
                "waiting: 1 (a)",
                "answered: 1 (b)",
                "no lines in 1h: 1 (c)",
                "no line of it in this journal: 1 (d)",
                "may not read the journal: 1 (e)",
                "not waited for: 1 (g)",
                "failed: 1",
                "  f: it timed out",
                "left out: 2 (h: a Mac, i: not installed)",
                "partial, not every message is visible on b",
                "lines of b that could not be read: 2",
            ]
        );
    }

    fn answered(machines: &[&str]) -> Vec<(String, HostState)> {
        machines
            .iter()
            .map(|m| {
                let state = HostState::Lines {
                    partial: false,
                    unread: 0,
                };
                ((*m).to_owned(), state)
            })
            .collect()
    }

    fn of(lines: Vec<MergedLine>, machines: &[&str]) -> UnitJournalView {
        let states = answered(machines);
        let states: Vec<(&str, HostState)> = states
            .iter()
            .map(|(m, s)| (m.as_str(), s.clone()))
            .collect();
        view(lines, &states)
    }

    #[test]
    fn two_machines_never_look_the_same() {
        for machines in [
            [
                "mechanicus-forge-world-archive-node-01",
                "mechanicus-forge-world-archive-node-02",
            ],
            // They differ in the middle, where a name is cut.
            [
                "mechanicus-forge-world-a-archive-node-with-a-long-end",
                "mechanicus-forge-world-b-archive-node-with-a-long-end",
            ],
        ] {
            let lines = vec![
                line(machines[0], 0, 1, "one"),
                line(machines[1], 0, 2, "two"),
            ];
            let view = of(lines, &machines);
            for width in [38, 76, 78, 118, 198] {
                let got = window(&view, &mut Scroll::default(), width, 60, wrap);
                // Everything that names each line's machine: all before its text.
                let mut leads = Vec::new();
                let mut head = String::new();
                for row in &got.rows {
                    head.push_str(&row.lead);
                    if !row.text.is_empty() {
                        leads.push(std::mem::take(&mut head));
                    }
                }
                assert_eq!(leads.len(), 2, "{width}: {:?}", got.rows);
                let names: Vec<String> = leads
                    .iter()
                    .map(|l| l.split("10:00:0").next().unwrap().replace(' ', ""))
                    .collect();
                assert_ne!(names[0], names[1], "{width}");
            }
        }
        assert_eq!(shorten("abcdefgh", 5), "ab…gh");
    }

    /// The total cap can drop the very line being read when newer ones arrive.
    #[test]
    fn a_dropped_line_leaves_the_reader_at_the_nearest_and_says_so() {
        let all: Vec<MergedLine> = (0..40).map(|i| line("a", i, i, &format!("a{i}"))).collect();
        let mut scroll = Scroll::default();
        window(&of(all.clone(), &["a"]), &mut scroll, 80, 10, wrap);
        scroll.moved = -20;
        let read = window(&of(all.clone(), &["a"]), &mut scroll, 80, 10, wrap);
        let top = texts(&read.rows)[0].clone();
        assert!(!read.lost);
        // Everything older than a25 is gone, the line at the top with it.
        let left: Vec<MergedLine> = all[25..].to_vec();
        let after = window(&of(left.clone(), &["a"]), &mut scroll, 80, 10, wrap);
        assert!(top.as_str() < "a25", "{top}");
        assert_eq!(texts(&after.rows)[0], "a25");
        assert!(after.lost);
        // Said until the reader moves.
        assert!(window(&of(left.clone(), &["a"]), &mut scroll, 80, 10, wrap).lost);
        scroll.moved = 1;
        assert!(!window(&of(left, &["a"]), &mut scroll, 80, 10, wrap).lost);
    }

    /// A mark of a cut moves as more is cut; the line under it is what is held.
    #[test]
    fn a_mark_at_the_top_does_not_carry_the_view_away() {
        let mut lines: Vec<MergedLine> =
            (0..30).map(|i| line("a", i, i, &format!("a{i}"))).collect();
        lines.insert(
            10,
            MergedLine {
                machine: "b".to_owned(),
                at: usize::MAX,
                time: None,
                text: None,
            },
        );
        let mut scroll = Scroll::default();
        window(&of(lines.clone(), &["a"]), &mut scroll, 80, 8, wrap);
        scroll.moved = -14;
        let read = window(&of(lines.clone(), &["a"]), &mut scroll, 80, 8, wrap);
        assert!(texts(&read.rows)[0].starts_with('—'), "{read:?}");
        let mark = lines.remove(10);
        lines.insert(20, mark);
        let after = window(&of(lines, &["a"]), &mut scroll, 80, 8, wrap);
        assert_eq!(texts(&after.rows)[1], texts(&read.rows)[1]);
    }

    #[test]
    fn a_new_asking_starts_at_the_newest() {
        let lines: Vec<MergedLine> = (0..20).map(|i| line("a", i, i, &format!("a{i}"))).collect();
        let mut view = of(lines, &["a"]);
        let mut scroll = Scroll::default();
        window(&view, &mut scroll, 80, 6, wrap);
        scroll.moved = -10;
        window(&view, &mut scroll, 80, 6, wrap);
        view.asked = 2;
        let got = window(&view, &mut scroll, 80, 6, wrap);
        assert_eq!(texts(&got.rows).last().unwrap(), "a19");
    }

    #[test]
    fn a_long_window_shows_the_date() {
        let mut view = of(vec![line("a", 0, 1, "one")], &["a"]);
        for (since, dated) in [("11h", false), ("12h", true), ("7d", true)] {
            view.since = Since::parse(since).unwrap();
            let got = window(&view, &mut Scroll::default(), 80, 10, wrap);
            assert_eq!(
                got.rows[0].lead.contains("11-02 10:00:01"),
                dated,
                "{since}"
            );
        }
    }

    /// With more states than fit, what is seen first is the lines from their start, never the
    /// tail of the states.
    #[test]
    fn the_first_look_never_starts_inside_the_states() {
        let lines = vec![line("a", 0, 1, "one"), line("a", 1, 2, "two")];
        let states: Vec<(String, HostState)> = (0..12)
            .map(|i| (format!("m{i}"), HostState::Failed("down".to_owned())))
            .collect();
        let states: Vec<(&str, HostState)> = states
            .iter()
            .map(|(m, s)| (m.as_str(), s.clone()))
            .collect();
        let view = view(lines, &states);
        for height in 6..=16 {
            let mut scroll = Scroll::default();
            let got = window(&view, &mut scroll, 38, height, wrap);
            let first = &got.rows[0];
            assert!(!first.lead.starts_with(' '), "{height}: {:?}", got.rows);
            assert!(
                !first.time.is_empty() || first.text == "— the lines —",
                "{height}: {:?}",
                got.rows
            );
            // And one step up goes back into the states, not somewhere else.
            scroll.moved = -1;
            let up = window(&view, &mut scroll, 38, height, wrap);
            assert_eq!(
                up.position.unwrap().0 + 1,
                got.position.map_or(0, |p| p.0),
                "{height}"
            );
        }
    }
}
