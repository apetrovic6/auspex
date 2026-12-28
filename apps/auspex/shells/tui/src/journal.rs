//! What the journal view (`J`) says: the unit's journal lines, or in words why there are none.
//!
//! Every state of [`JournalState`] has its own sentence, so "nothing to show" never reads as
//! "nothing went wrong". Text from the machine or ssh is made safe here as well as where it
//! was obtained.

use std::fmt::Write as _;

use auspex_core::{JournalState, JournalView};
use auspex_domain::journal::{JOURNAL_LINES, Journal};
use auspex_domain::text::{sanitize_line, sanitized_tail};

/// What a line of the view is, for styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A line of the journal.
    Entry,
    /// auspex's own words.
    Note,
    /// A failure.
    Trouble,
}

/// How many lines of a failure are shown.
const REASON_LINES: usize = 5;

/// The frame's title, without the spaces around it.
///
/// `short` leaves the word "journal" out, for a narrow frame that has flags to show too.
#[must_use]
pub fn title(view: &JournalView, short: bool) -> String {
    let mut title = if short { "" } else { "journal: " }.to_owned();
    title.push_str(&view.machine);
    if let Some(unit) = &view.unit {
        title.push(' ');
        title.push_str(unit);
    }
    if let Some((at, of)) = view.position {
        let _ = write!(title, " ({at}/{of})");
    }
    title
}

/// What the frame says about an incomplete answer, where no scrolling hides it: `partial`
/// first. `wide` is the longer wording.
#[must_use]
pub fn flags(view: &JournalView, wide: bool) -> Option<String> {
    let JournalState::Read(Journal::Lines { cut, partial, .. }) = &view.state else {
        return None;
    };
    let said: Vec<&str> = [
        (*partial, "partial: not all messages", "partial"),
        (*cut, "cut: not all lines", "cut"),
    ]
    .into_iter()
    .filter(|(set, ..)| *set)
    .map(|(_, long, short)| if wide { long } else { short })
    .collect();
    (!said.is_empty()).then(|| format!("[{}]", said.join(" · ")))
}

/// Where reading the view starts, and so what its scroll offset counts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFrom {
    /// A sentence in words: its first row.
    Top,
    /// Journal lines: the newest.
    Newest,
}

/// Where reading `view` starts.
#[must_use]
pub const fn read_from(view: &JournalView) -> ReadFrom {
    match &view.state {
        JournalState::Read(Journal::Lines { lines, .. }) if !lines.is_empty() => ReadFrom::Newest,
        _ => ReadFrom::Top,
    }
}

/// The view's text, unwrapped, oldest line first.
#[must_use]
pub fn lines(view: &JournalView) -> Vec<(Kind, String)> {
    let note = |text: &str| vec![(Kind::Note, text.to_owned())];
    let trouble = |head: &str, why: &str| {
        std::iter::once(head.to_owned())
            .chain(sanitized_tail(why, REASON_LINES))
            .map(|l| (Kind::Trouble, l))
            .collect()
    };
    match &view.state {
        JournalState::Loading => note("loading…"),
        JournalState::Read(Journal::Lines {
            lines,
            cut,
            partial,
        }) => {
            let mut out = Vec::with_capacity(lines.len() + 2);
            if *cut {
                out.push((
                    Kind::Note,
                    "cut: only the newest lines are shown, long ones shortened".to_owned(),
                ));
            }
            if !*cut && lines.len() >= JOURNAL_LINES {
                // journalctl leaves older entries out without a word.
                out.push((
                    Kind::Note,
                    format!("the newest {JOURNAL_LINES} lines: there may be older ones"),
                ));
            }
            if *partial {
                out.push((
                    Kind::Note,
                    "this login does not see every message (groups adm, systemd-journal, wheel)"
                        .to_owned(),
                ));
            }
            out.extend(lines.iter().map(|l| (Kind::Entry, l.clone())));
            out
        }
        JournalState::Read(Journal::Empty) => note("no journal lines for this unit"),
        JournalState::Read(Journal::Denied) => note(
            "permission: this login may not read the unit's journal. Log in as root, or add the \
             user to the systemd-journal group",
        ),
        JournalState::Failed(why) => trouble("could not read the journal:", why),
        JournalState::NoFailedUnit => note("no failed unit on this machine"),
        JournalState::UnitsUnknown => {
            note("the probe could not read the failed-unit list, so there is no unit to ask about")
        }
        JournalState::NotProbed => note("not probed yet: press the journal key again later"),
        JournalState::Unreachable(why) => trouble(
            "the probe did not reach this machine, so its failed units are unknown:",
            why,
        ),
        JournalState::ProbeFailed(why) => trouble(
            "the probe failed on this machine, so its failed units are unknown:",
            why,
        ),
        JournalState::Mac => note("a Mac has no systemd, so there is no journal to read"),
        JournalState::Refused(why) => trouble(
            "not asked: the unit's name may not be sent to a shell:",
            &sanitize_line(why),
        ),
    }
}
