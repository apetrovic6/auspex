//! When something is worth telling a person who is not looking, and in which words.
//!
//! **What the text may hold:** machine names, the action, its result and how long it took.
//! Never command output, a journal, an alert, an address or a store path: an ntfy topic can be
//! read by anyone who knows its name. The types below have no field that could carry any of
//! those, and names are sanitised and bounded here.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

use crate::text::sanitize_line;

/// The longest a machine name is in a notification, in characters.
pub const MAX_NAME: usize = 64;

/// The most machines one "unreachable" message names; the rest are counted.
pub const MAX_NAMES: usize = 20;

/// The title of every notification.
pub const TITLE: &str = "auspex";

/// What ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// An update of one machine.
    Update,
    /// A local build of one machine's system.
    Build,
    /// A reboot of one machine.
    Reboot,
    /// A rollback of one machine to an older generation.
    Rollback,
}

/// How it ended. There is no "cancelled" and no "refused": neither is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It worked.
    Succeeded,
    /// It did not.
    Failed,
    /// It was killed at its deadline.
    TimedOut,
}

/// The machines of an update of all, counted by how each ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Updated and healthy.
    pub done: usize,
    /// Refused before anything was done to it.
    pub refused: usize,
    /// Started and failed (a timeout included).
    pub failed: usize,
    /// Not started.
    pub skipped: usize,
    /// Stopped.
    pub cancelled: usize,
}

/// One thing to say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// An update or a build of one machine is over.
    Ended {
        /// Which.
        action: Action,
        /// Of which machine.
        machine: String,
        /// How.
        outcome: Outcome,
    },
    /// A run of `U` or `:update` is over: one message, never one per machine. The tags are
    /// `:update`'s, empty for `U`.
    Rollout(Counts, Vec<String>),
    /// Machines that answered at the last look and do not now.
    Unreachable {
        /// Their names.
        machines: Vec<String>,
    },
}

impl Message {
    /// An update of all that the operator did not stop: `None` when nothing was ever started
    /// (every machine refused or skipped), which is a refusal and not an ending.
    #[must_use]
    pub fn rollout(counts: Counts, tags: Vec<String>) -> Option<Self> {
        if counts.done == 0 && counts.failed == 0 {
            None
        } else {
            Some(Self::Rollout(counts, tags))
        }
    }

    /// Whether it goes to the phone. A build is the desktop's business only.
    #[must_use]
    pub const fn goes_to_ntfy(&self) -> bool {
        !matches!(
            self,
            Self::Ended {
                action: Action::Build,
                ..
            }
        )
    }

    /// Whether a desktop notification is wanted. `focused` is `None` until the terminal has
    /// said: then only the end of something the operator started is worth an interruption.
    #[must_use]
    pub const fn goes_to_desktop(&self, focused: Option<bool>) -> bool {
        match focused {
            Some(focused) => !focused,
            None => !matches!(self, Self::Unreachable { .. }),
        }
    }

    /// The text, with how long it took when that is known.
    #[must_use]
    pub fn body(&self, took: Option<Duration>) -> String {
        let mut text = match self {
            Self::Ended {
                action,
                machine,
                outcome,
            } => {
                let end = match (action, outcome) {
                    // A reboot that timed out may not even have been asked for, and a
                    // rollback whose end was not seen may well have happened.
                    (Action::Reboot | Action::Rollback, Outcome::TimedOut) => ": not confirmed",
                    (_, Outcome::Succeeded) => " succeeded",
                    (_, Outcome::Failed) => " failed",
                    (_, Outcome::TimedOut) => " timed out",
                };
                let action = match action {
                    Action::Update => "update",
                    Action::Build => "build",
                    Action::Reboot => "reboot",
                    Action::Rollback => "rollback",
                };
                format!("{action} of {}{end}", name(machine))
            }
            Self::Rollout(c, tags) => {
                let run = if tags.is_empty() {
                    "update of all".to_owned()
                } else {
                    let words: Vec<String> =
                        tags.iter().map(|t| format!("tag={}", name(t))).collect();
                    format!("update {}", words.join(" "))
                };
                let outcome = if c.failed > 0 {
                    "failed"
                } else if c.refused + c.skipped + c.cancelled > 0 {
                    "finished"
                } else {
                    "succeeded"
                };
                format!(
                    "{run} {outcome}: {} done, {} refused, {} failed, {} skipped, \
                     {} cancelled",
                    c.done, c.refused, c.failed, c.skipped, c.cancelled
                )
            }
            Self::Unreachable { machines } => {
                let shown: Vec<String> = machines.iter().take(MAX_NAMES).map(|m| name(m)).collect();
                let mut text = format!("unreachable: {}", shown.join(", "));
                if machines.len() > MAX_NAMES {
                    let _ = write!(text, " and {} more", machines.len() - MAX_NAMES);
                }
                text
            }
        };
        if let Some(took) = took {
            let _ = write!(text, " after {}", spoken(took));
        }
        text
    }
}

fn name(machine: &str) -> String {
    sanitize_line(machine).chars().take(MAX_NAME).collect()
}

/// `42 s`, `3 m 5 s`, `2 h 4 m`.
fn spoken(took: Duration) -> String {
    let s = took.as_secs();
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s} s"),
        (0, m, s) => format!("{m} m {s} s"),
        (h, m, _) => format!("{h} h {m} m"),
    }
}

/// What a probe said about whether a machine can be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// It was observed.
    Up,
    /// It could not be reached.
    Down,
}

/// Which machines answered last time, across refreshes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watch {
    last: BTreeMap<String, Reach>,
}

impl Watch {
    /// One settled refresh. Returns the machines that went from observed to unreachable, in
    /// name order.
    ///
    /// A machine in `busy` (auspex was updating or rebooting it) that is down is left as it was,
    /// so a reboot of its own making is not news, and one that stays down is told at the next look
    /// at which it is not busy. A busy machine that is up is recorded as up. A machine that is
    /// already down is not told again until it has been seen up. A first look at a machine
    /// compares with nothing.
    pub fn settled<'a>(
        &mut self,
        seen: impl IntoIterator<Item = (&'a str, Reach)>,
        busy: &BTreeSet<String>,
    ) -> Vec<String> {
        let mut lost = Vec::new();
        for (machine, now) in seen {
            if now == Reach::Down && busy.contains(machine) {
                continue;
            }
            if self.last.insert(machine.to_owned(), now) == Some(Reach::Up) && now == Reach::Down {
                lost.push(machine.to_owned());
            }
        }
        lost.sort();
        lost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(action: Action, outcome: Outcome) -> Message {
        Message::Ended {
            action,
            machine: "terra".to_owned(),
            outcome,
        }
    }

    #[test]
    fn the_words() {
        assert_eq!(
            ended(Action::Update, Outcome::Succeeded).body(Some(Duration::from_secs(185))),
            "update of terra succeeded after 3 m 5 s"
        );
        assert_eq!(
            ended(Action::Build, Outcome::TimedOut).body(None),
            "build of terra timed out"
        );
        assert_eq!(
            ended(Action::Reboot, Outcome::TimedOut).body(Some(Duration::from_secs(9))),
            "reboot of terra: not confirmed after 9 s"
        );
        assert_eq!(
            ended(Action::Reboot, Outcome::Failed).body(None),
            "reboot of terra failed"
        );
        assert!(ended(Action::Reboot, Outcome::Failed).goes_to_ntfy());
        assert_eq!(
            ended(Action::Update, Outcome::Failed).body(Some(Duration::from_secs(7322))),
            "update of terra failed after 2 h 2 m"
        );
        let counts = Counts {
            done: 3,
            failed: 1,
            ..Counts::default()
        };
        assert_eq!(
            Message::Rollout(counts, Vec::new()).body(Some(Duration::from_secs(9))),
            "update of all failed: 3 done, 0 refused, 1 failed, 0 skipped, 0 cancelled after 9 s"
        );
        assert!(
            Message::Rollout(counts, vec!["web".to_owned()])
                .body(None)
                .starts_with("update tag=web failed: 3 done")
        );
        let skipped = Counts {
            done: 1,
            skipped: 1,
            ..Counts::default()
        };
        assert!(
            Message::Rollout(skipped, Vec::new())
                .body(None)
                .contains("all finished:")
        );
        let done = Counts {
            done: 1,
            ..Counts::default()
        };
        assert!(
            Message::Rollout(done, Vec::new())
                .body(None)
                .contains("all succeeded:")
        );
    }

    #[test]
    fn a_rollout_that_started_nothing_is_not_an_ending() {
        let refused = Counts {
            refused: 2,
            skipped: 1,
            ..Counts::default()
        };
        assert_eq!(Message::rollout(refused, Vec::new()), None);
        let failed = Counts {
            failed: 1,
            ..Counts::default()
        };
        assert!(Message::rollout(failed, Vec::new()).is_some());
    }

    #[test]
    fn channels() {
        let update = ended(Action::Update, Outcome::Failed);
        let build = ended(Action::Build, Outcome::Failed);
        let lost = Message::Unreachable {
            machines: vec!["terra".to_owned()],
        };
        assert!(update.goes_to_ntfy() && lost.goes_to_ntfy() && !build.goes_to_ntfy());
        for message in [&update, &build, &lost] {
            assert!(!message.goes_to_desktop(Some(true)));
            assert!(message.goes_to_desktop(Some(false)));
        }
        assert!(update.goes_to_desktop(None) && build.goes_to_desktop(None));
        assert!(!lost.goes_to_desktop(None));
        assert!(Message::Rollout(Counts::default(), Vec::new()).goes_to_desktop(None));
    }

    #[test]
    fn a_hostile_name_is_made_safe_and_bounded() {
        let message = Message::Unreachable {
            machines: vec![format!("a\u{1b}[31m\n\u{202e}b{}", "x".repeat(500))],
        };
        let body = message.body(None);
        assert!(body.starts_with("unreachable: abxx"), "{body}");
        assert_eq!(body.chars().count(), "unreachable: ".len() + MAX_NAME);
        let many = Message::Unreachable {
            machines: (0..MAX_NAMES + 3).map(|i| format!("m{i}")).collect(),
        };
        assert!(many.body(None).ends_with(" and 3 more"));
    }

    #[test]
    fn unreachable_is_told_once_after_being_seen() {
        let mut watch = Watch::default();
        let none = BTreeSet::new();
        let mut look = |a, b| watch.settled([("b", b), ("a", a)], &none);
        assert!(look(Reach::Down, Reach::Up).is_empty(), "first look");
        assert_eq!(look(Reach::Down, Reach::Down), ["b"]);
        assert!(look(Reach::Down, Reach::Down).is_empty(), "not again");
        assert_eq!(look(Reach::Up, Reach::Up), Vec::<String>::new());
        assert_eq!(look(Reach::Down, Reach::Down), ["a", "b"]);
    }

    #[test]
    fn a_busy_machine_keeps_its_state() {
        let mut watch = Watch::default();
        let none = BTreeSet::new();
        let busy = BTreeSet::from(["a".to_owned()]);
        watch.settled([("a", Reach::Up)], &none);
        assert_eq!(
            watch.settled([("a", Reach::Down)], &busy),
            Vec::<String>::new()
        );
        assert_eq!(watch.settled([("a", Reach::Down)], &none), ["a"]);
    }

    #[test]
    fn a_busy_machine_that_is_up_is_seen_as_up() {
        let mut watch = Watch::default();
        let none = BTreeSet::new();
        let busy = BTreeSet::from(["a".to_owned()]);
        watch.settled([("a", Reach::Down)], &none);
        watch.settled([("a", Reach::Up)], &busy);
        assert_eq!(watch.settled([("a", Reach::Down)], &none), ["a"]);
    }
}
