//! The action log's writes that have not landed, so that an exit can say what the history may
//! miss (AUS-62). A quit waits for them only so long ([`super::REAP_GRACE`]), and a failure while
//! it waits goes to a status bar nobody sees any more.
//!
//! An entry is made when a log task is spawned and removed when its write lands. A write that
//! failed **before** the quit was warned about while auspex ran and is removed too; one that fails
//! **during** it is kept, with why. What is left at the end is what [`Unwritten::take_lines`] says.
//!
//! The lock is held for a map operation at a time, never across a write.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use auspex_domain::text::sanitize_line;
use auspex_effects::deploylog::{ActionKind as LoggedKind, ActionResult as LoggedResult, Outcome};
use tokio::sync::oneshot;

/// The most machines one line names: the rest are counted.
const NAMED: usize = 8;

/// How far a write got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    /// No row yet.
    NoRow,
    /// The row is open; how it ended is not written.
    Open,
    /// The row is finished; what the deploy made is not written. `row` is the row's own entry,
    /// which speaks for both while it is there.
    Made { row: u64 },
    /// Only the size of what it made is missing.
    Size,
}

#[derive(Debug, Clone)]
struct Entry {
    kind: LoggedKind,
    machine: String,
    stage: Stage,
    result: Option<LoggedResult>,
    /// Why the write will not happen; `None` while it is still under way.
    why: Option<String>,
}

/// The writes in flight.
#[derive(Debug, Default)]
pub(super) struct Unwritten {
    entries: Mutex<BTreeMap<u64, Entry>>,
    next: AtomicU64,
    /// Auspex is leaving: a failure from here on is seen by nobody unless the exit says it.
    quitting: AtomicBool,
    /// Why the log could not be opened, when that happened during the quit.
    open_failed: Mutex<Option<String>>,
}

impl Unwritten {
    fn locked(&self) -> MutexGuard<'_, BTreeMap<u64, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn quit(&self) {
        self.quitting.store(true, Ordering::SeqCst);
    }

    /// A new id; `add` makes the entry, or not (a log that is off has none).
    pub(super) fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn add(&self, id: u64, kind: LoggedKind, machine: &str, stage: Stage) {
        let entry = Entry {
            kind,
            machine: machine.to_owned(),
            stage,
            result: None,
            why: None,
        };
        self.locked().insert(id, entry);
    }

    fn change(&self, id: u64, change: impl FnOnce(&mut Entry)) {
        if let Some(entry) = self.locked().get_mut(&id) {
            change(entry);
        }
    }

    pub(super) fn stage(&self, id: u64, stage: Stage) {
        self.change(id, |e| e.stage = stage);
    }

    /// Everything landed (or there is nothing to write).
    pub(super) fn done(&self, id: u64) {
        self.locked().remove(&id);
    }

    /// The write failed, or was given up on for `why`.
    pub(super) fn failed(&self, id: u64, why: &str) {
        if self.quitting.load(Ordering::SeqCst) {
            self.change(id, |e| e.why = Some(sanitize_line(why)));
        } else {
            self.done(id);
        }
    }

    /// The log could not be opened, and that was warned about just now.
    pub(super) fn open_failed(&self, why: &str) {
        if self.quitting.load(Ordering::SeqCst) {
            *self
                .open_failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(sanitize_line(why));
        }
    }

    /// Whether the open failed during the quit.
    pub(super) fn open_failed_late(&self) -> bool {
        self.open_failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// The task of `id` has no log to write to.
    pub(super) fn unopened(&self, id: u64) {
        let late = self
            .open_failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match late {
            Some(why) => self.change(id, |e| {
                e.why = Some(format!("the log could not be opened: {why}"));
            }),
            None => self.done(id),
        }
    }

    /// The lines of what is not written, which are then forgotten: said once.
    pub(super) fn take_lines(&self) -> Vec<String> {
        lines(&std::mem::take(&mut *self.locked()))
    }

    /// [`Unwritten::take_lines`] for the panic hook: never waits longer than `wait` for the
    /// lock, which the panicking thread itself may hold.
    pub(super) fn try_take_lines(&self, wait: Duration) -> Vec<String> {
        let until = Instant::now() + wait;
        loop {
            match self.entries.try_lock() {
                Ok(mut entries) => return lines(&std::mem::take(&mut *entries)),
                Err(TryLockError::Poisoned(entries)) => {
                    return lines(&std::mem::take(&mut *entries.into_inner()));
                }
                Err(TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => {
                    return vec![
                        "action log: the history may miss entries (which ones could not be read)"
                            .to_owned(),
                    ];
                }
            }
        }
    }
}

/// Where the action's side says how it ended. The result is noted as it is sent: the log's
/// task may be blocked and never read it, and it is what the operator would otherwise lose.
#[derive(Debug)]
pub(super) struct RowSender {
    pub(super) sender: oneshot::Sender<Outcome>,
    pub(super) unwritten: Arc<Unwritten>,
    pub(super) id: u64,
}

impl RowSender {
    pub(super) fn send(self, outcome: Outcome) -> Result<(), Outcome> {
        let result = outcome.result;
        self.unwritten.change(self.id, |e| e.result = Some(result));
        self.sender.send(outcome)
    }
}

const fn noun(kind: LoggedKind) -> &'static str {
    match kind {
        LoggedKind::Deploy => "update",
        LoggedKind::Build => "build",
        LoggedKind::Reboot => "reboot",
        LoggedKind::Rollback => "rollback",
        LoggedKind::Freeze => "freeze",
        LoggedKind::Unfreeze => "unfreeze",
    }
}

/// The real result, where there is one to tell. "Interrupted" is not one: it is what auspex
/// writes when it does not know.
const fn said(result: Option<LoggedResult>) -> Option<&'static str> {
    match result {
        Some(LoggedResult::Succeeded) => Some("succeeded"),
        Some(LoggedResult::Failed) => Some("failed"),
        Some(LoggedResult::Cancelled) => Some("cancelled"),
        Some(LoggedResult::TimedOut) => Some("timed out"),
        Some(LoggedResult::Interrupted) | None => None,
    }
}

/// One line per kind of action, stage, result and reason, with every machine it is about.
fn lines(entries: &BTreeMap<u64, Entry>) -> Vec<String> {
    struct Group<'a> {
        kind: LoggedKind,
        stage: Stage,
        result: Option<&'static str>,
        why: &'a str,
        machines: Vec<String>,
        count: usize,
    }
    let mut groups: Vec<Group<'_>> = Vec::new();
    for entry in entries.values() {
        let stage = match entry.stage {
            Stage::Made { row } if entries.contains_key(&row) => continue,
            Stage::Made { .. } => Stage::Made { row: 0 },
            stage => stage,
        };
        let result = match stage {
            Stage::NoRow | Stage::Open => said(entry.result),
            Stage::Made { .. } | Stage::Size => None,
        };
        let why = entry
            .why
            .as_deref()
            .unwrap_or("the log did not answer in time");
        let machine = sanitize_line(&entry.machine);
        let at = groups
            .iter()
            .position(|g| (g.kind, g.stage, g.result, g.why) == (entry.kind, stage, result, why));
        if let Some(group) = at.and_then(|at| groups.get_mut(at)) {
            group.count += 1;
            if !group.machines.contains(&machine) {
                group.machines.push(machine);
            }
        } else {
            groups.push(Group {
                kind: entry.kind,
                stage,
                result,
                why,
                machines: vec![machine],
                count: 1,
            });
        }
    }
    groups
        .into_iter()
        .map(|g| {
            let many = g.count > 1;
            let s = if many { "s" } else { "" };
            let mut machines = g.machines[..g.machines.len().min(NAMED)].join(", ");
            if let Some(more) = g.machines.len().checked_sub(NAMED).filter(|n| *n > 0) {
                machines = format!("{machines} and {more} more");
            }
            let what = format!("the {}{s} of {machines}", noun(g.kind));
            let why = g.why;
            match g.stage {
                Stage::NoRow => {
                    let result = g.result.map_or_else(String::new, |r| format!(" ({r})"));
                    format!("action log: {what}{result} may be missing from the history ({why})")
                }
                Stage::Open => {
                    let result = g.result.map_or_else(String::new, |r| format!(" ({r})"));
                    let (its, was) = if many {
                        ("their results", "were")
                    } else {
                        ("its result", "was")
                    };
                    format!(
                        "action log: {what} may show as \"interrupted\" in the history, \
                         {its}{result} {was} not written ({why})"
                    )
                }
                Stage::Made { .. } => {
                    format!("action log: the history may lack what {what} made ({why})")
                }
                Stage::Size => {
                    format!("action log: the history may lack the size of what {what} made ({why})")
                }
            }
        })
        .collect()
}

#[cfg(test)]
impl Unwritten {
    /// How many rows are open with their result not written, for a test to wait for one.
    pub(super) fn open_rows(&self) -> usize {
        self.locked()
            .values()
            .filter(|e| e.stage == Stage::Open)
            .count()
    }

    /// Holds the lock, as a panicking thread might.
    pub(super) fn hold(&self) -> impl Drop + '_ {
        self.locked()
    }
}
