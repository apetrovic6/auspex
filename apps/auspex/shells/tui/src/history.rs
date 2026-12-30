//! What the history view (`H`) says: the timeline from this computer's log and the machine's
//! generations, or in words why there are none.
//!
//! Text from the machine was made safe where it was parsed; text from the log where it was
//! read.

use std::fmt::Write as _;

use auspex_core::{GenerationsState, HistoryView, TimelineState};
use auspex_domain::history::{
    Ended, Entry, Generations, Kind as Action, SystemGeneration, Timeline, made_by, utc,
};
use auspex_domain::observe::StorePath;
use auspex_domain::text::{sanitize_line, sanitized_tail};

/// What a line of the view is, for styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A section's name.
    Heading,
    /// A row.
    Row,
    /// auspex's own words.
    Note,
    /// A failure.
    Trouble,
}

/// How many lines of a failure are shown.
const REASON_LINES: usize = 5;

/// The frame's title, without the spaces around it.
#[must_use]
pub fn title(view: &HistoryView) -> String {
    format!("history: {}", view.machine)
}

/// The view's text, unwrapped.
#[must_use]
pub fn lines(view: &HistoryView) -> Vec<(Kind, String)> {
    let mut out = vec![(
        Kind::Heading,
        "timeline (from this computer's log)".to_owned(),
    )];
    let generations = match &view.generations {
        GenerationsState::Read(g) => Some(g),
        _ => None,
    };
    match &view.timeline {
        TimelineState::Loading => out.push((Kind::Note, "loading…".to_owned())),
        TimelineState::Failed(why) => trouble(&mut out, "could not read the log:", why),
        TimelineState::Read(t) => timeline(&mut out, t, generations),
    }
    out.push((Kind::Row, String::new()));
    out.push((Kind::Heading, "generations on the machine".to_owned()));
    match &view.generations {
        GenerationsState::Loading => out.push((
            Kind::Note,
            "waiting for ssh (approve the key if asked)".to_owned(),
        )),
        GenerationsState::NotProbed => out.push((
            Kind::Note,
            "not probed yet: press the history key again later".to_owned(),
        )),
        GenerationsState::Unreachable(why) => trouble(&mut out, "unreachable:", why),
        GenerationsState::ProbeFailed(why) => {
            trouble(&mut out, "the probe failed on this machine:", why);
        }
        GenerationsState::Failed(why) => trouble(&mut out, "could not read them:", why),
        GenerationsState::Read(g) => listed(&mut out, g, view.darwin),
    }
    out
}

fn trouble(out: &mut Vec<(Kind, String)>, head: &str, why: &str) {
    out.push((Kind::Trouble, head.to_owned()));
    out.extend(
        sanitized_tail(why, REASON_LINES)
            .into_iter()
            .map(|l| (Kind::Trouble, l)),
    );
}

fn timeline(out: &mut Vec<(Kind, String)>, t: &Timeline, generations: Option<&Generations>) {
    if t.entries.is_empty() {
        out.push((Kind::Note, "nothing logged yet".to_owned()));
    }
    for e in &t.entries {
        let failed = e.result.is_some_and(Ended::is_failure);
        let kind = if failed { Kind::Trouble } else { Kind::Row };
        let mark = if failed { "✗ " } else { "  " };
        out.push((
            kind,
            format!("{mark}{} {} {}", utc(e.started), action(e.kind), result(e)),
        ));
        out.push((Kind::Note, format!("    {}", about(e, generations))));
        // Only a deploy that did switch has a system on a failed row.
        if e.kind == Action::Deploy
            && matches!(e.result, Some(Ended::Failed | Ended::TimedOut))
            && e.system.is_some()
        {
            out.push((
                Kind::Trouble,
                "    failed, but the machine runs the new system".to_owned(),
            ));
        }
    }
    if t.older {
        out.push((Kind::Note, "older rows are not shown".to_owned()));
    }
}

const fn action(kind: Action) -> &'static str {
    match kind {
        Action::Deploy => "deploy",
        Action::Build => "build",
        Action::Reboot => "reboot",
        Action::Rollback => "rollback",
        Action::Freeze => "freeze",
        Action::Unfreeze => "unfreeze",
    }
}

fn result(e: &Entry) -> String {
    let word = match e.result {
        None => return "running".to_owned(),
        Some(Ended::Succeeded) => "ok",
        Some(Ended::Failed) => "FAILED",
        Some(Ended::Cancelled) => "cancelled",
        Some(Ended::TimedOut) => "TIMED OUT",
        Some(Ended::Interrupted) => "INTERRUPTED",
    };
    match e.finished {
        // An interrupted row ends when it was found, which says nothing about how long.
        Some(end) if e.result != Some(Ended::Interrupted) => {
            format!("{word}, {}", took(end.saturating_sub(e.started)))
        }
        _ => word.to_owned(),
    }
}

fn took(seconds: i64) -> String {
    let s = seconds.max(0);
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m{s:02}s"),
        (h, m, _) => format!("{h}h{m:02}m"),
    }
}

/// Who, from where, which commit, and for a deploy its generation and size.
fn about(e: &Entry, generations: Option<&Generations>) -> String {
    let mut out = format!("{}@{}", e.who, e.host);
    match &e.commit {
        Some(commit) => {
            let short: String = sanitize_line(commit).chars().take(9).collect();
            let _ = write!(out, "  commit {short}");
            if e.dirty == Some(true) {
                out.push_str(" (dirty)");
            }
        }
        None => out.push_str("  commit unknown"),
    }
    if e.kind != Action::Deploy {
        return out;
    }
    let made = generations.map(|g| made_by(e, g)).unwrap_or_default();
    if !made.is_empty() {
        let list: Vec<String> = made.iter().map(ToString::to_string).collect();
        let plural = if list.len() > 1 { "s" } else { "" };
        let _ = write!(out, "  generation{plural} {}", list.join(", "));
    }
    match e.closure_bytes {
        Some(bytes) => {
            let _ = write!(out, "  closure {}", size(bytes));
        }
        None => out.push_str("  closure size unknown"),
    }
    out
}

/// Tenths, without floating point.
fn size(bytes: u64) -> String {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    let (unit, name) = if bytes >= GIB {
        (GIB, "GiB")
    } else {
        (MIB, "MiB")
    };
    let tenths = bytes.saturating_mul(10) / unit;
    format!("{}.{} {name}", tenths / 10, tenths % 10)
}

fn listed(out: &mut Vec<(Kind, String)>, g: &Generations, darwin: bool) {
    if let Some(ahead) = g.clock_ahead {
        let side = if ahead > 0 { "ahead of" } else { "behind" };
        out.push((
            Kind::Trouble,
            format!(
                "the machine's clock is {} {side} this one; dates are the machine's",
                took(ahead.saturating_abs())
            ),
        ));
    }
    if g.list.is_empty() {
        out.push((Kind::Note, "no generations".to_owned()));
    }
    for generation in &g.list {
        out.push((Kind::Row, row(generation, g, darwin)));
    }
    if g.older > 0 {
        out.push((Kind::Note, format!("{} older not shown", g.older)));
    }
    for (word, path) in [("current", &g.current), ("booted", &g.booted)] {
        if let Some(path) = path
            && marked(g, Some(path)).is_empty()
        {
            let note = format!("{word}: {} (not listed)", name(path));
            out.push((Kind::Note, note));
        }
    }
    if !darwin
        && let Some(n) = g.profile
        && g.list.iter().all(|listed| listed.number != n)
    {
        out.push((
            Kind::Note,
            format!("boot default: generation {n} (not listed)"),
        ));
    }
}

/// The name after the hash.
fn name(path: &StorePath) -> &str {
    path.as_str()
        .split_once('-')
        .map_or_else(|| path.as_str(), |(_, name)| name)
}

/// The listed generations to mark as running `path`: all that hold it, or the one of them the
/// profile link names, when it is one of them (A, B, then A again share a path).
fn marked(all: &Generations, path: Option<&StorePath>) -> Vec<u64> {
    let same: Vec<u64> = all
        .list
        .iter()
        .filter(|g| path.is_some() && g.store.as_ref() == path)
        .map(|g| g.number)
        .collect();
    match all.profile {
        Some(profile) if same.contains(&profile) => vec![profile],
        _ => same,
    }
}

fn row(generation: &SystemGeneration, all: &Generations, darwin: bool) -> String {
    let date = generation
        .made
        .map_or_else(|| "date unknown".to_owned(), utc);
    let what = match (&generation.version, &generation.store) {
        (Some(v), _) if darwin => format!("darwin {v}"),
        (Some(v), _) => format!("NixOS {v}"),
        (None, Some(store)) => name(store).to_owned(),
        (None, None) => "not a store path".to_owned(),
    };
    let mut out = format!("{:>4}  {date}  {what}", generation.number);
    let is = |other: &Option<StorePath>| marked(all, other.as_ref()).contains(&generation.number);
    if is(&all.current) {
        out.push_str(" [current]");
    }
    if is(&all.booted) {
        out.push_str(" [booted]");
    }
    if !darwin && all.profile == Some(generation.number) {
        out.push_str(" [boot default]");
    }
    out
}
