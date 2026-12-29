//! How many commits a deployed revision is behind the fleet repository's `HEAD`.
//!
//! The revision is text from a remote machine, and it ends up in a `git` argument list. So the
//! only way to have one to pass on is [`DeployedCommit::parse`]: 40 or 64 lowercase hex digits,
//! optionally with the `-dirty` suffix `self.dirtyRev` adds. A ref name, a range, an option or a
//! short id is not a commit here, however git would read it.
//!
//! Every way of not knowing is its own [`BehindUnknown`], so "unknown" is never shown as 0.

use serde::{Deserialize, Serialize};

use crate::text::sanitize_line;

/// What `self.dirtyRev` appends to the commit it was built from.
const DIRTY_SUFFIX: &str = "-dirty";

/// A deployed revision that is a commit id, checked. The field is private: nothing else can put
/// other text into the argument list of `git`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployedCommit {
    id: String,
    dirty: bool,
}

impl DeployedCommit {
    /// The commit `text` names, or `None` when it is not a full commit id (with or without
    /// `-dirty`).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (id, dirty) = text
            .strip_suffix(DIRTY_SUFFIX)
            .map_or((text, false), |id| (id, true));
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        (matches!(id.len(), 40 | 64) && id.bytes().all(hex)).then(|| Self {
            id: id.to_owned(),
            dirty,
        })
    }

    /// The commit id, without the suffix.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether it was deployed from a tree with uncommitted changes on top of [`Self::id`].
    #[must_use]
    pub const fn dirty(&self) -> bool {
        self.dirty
    }
}

/// Where a deployed commit stands against `HEAD`. `behind` 0 and `not_in_head` 0 is up to date;
/// `not_in_head` above 0 is a diverged (or newer) deployment.
///
/// A struct rather than a number so that a count of the commits touching the machine's own
/// files can be added beside these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitsBehind {
    /// Commits `HEAD` has that the deployed commit does not.
    pub behind: u64,
    /// Commits the deployed commit has that `HEAD` does not.
    pub not_in_head: u64,
    /// Deployed with uncommitted changes: both counts are about the commit it was built from.
    pub dirty: bool,
    /// The `HEAD` the counts were taken against, so that a later look at the same commits can
    /// tell that the checkout moved. Not part of the report.
    #[serde(skip)]
    pub head: String,
}

/// Why the count is unknown. The `Display` text is what the report and the panel say.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BehindUnknown {
    /// Asked, no answer yet.
    #[error("still being checked")]
    Checking,
    /// The machine reports no revision.
    #[error("no revision set: import auspex's configurationRevision module")]
    NoRevision,
    /// The machine reports something that is not a commit id. The text is not repeated.
    #[error("the deployed revision is not a commit id")]
    NotACommit,
    /// The fleet is not a local git repository.
    #[error("the fleet is not a local git repository: {0}")]
    NotARepository(String),
    /// A shallow clone has only part of the history, so a count would be too small.
    #[error("the fleet checkout is a shallow clone, where a count would be too small")]
    Shallow,
    /// The configured reference has a query, so the checkout's `HEAD` may not be what it names.
    #[error("a flake reference with a query (`?dir=`, `?ref=`, …) is not counted")]
    Query,
    /// `HEAD` of the checkout names no commit.
    #[error("HEAD of the fleet checkout has no commit")]
    NoHead,
    /// The checkout does not have the commit.
    #[error("the deployed commit is not in this checkout (a pull may help)")]
    NotInCheckout,
    /// git failed, or did not answer in time.
    #[error("{0}")]
    Git(String),
}

/// The answer for one machine.
pub type BehindAnswer = Result<CommitsBehind, BehindUnknown>;

/// The output of `git rev-list --count --left-right <id>...HEAD`: two numbers, a tab between, a
/// newline after. Returns `(not_in_head, behind)`: the left side is the deployed commit.
///
/// # Errors
///
/// One line when it is anything else, so that a count is never read out of text that is not one.
pub fn parse_left_right(out: &[u8]) -> Result<(u64, u64), String> {
    let bad = || "git rev-list printed something other than two counts".to_owned();
    let line = std::str::from_utf8(out)
        .ok()
        .and_then(|s| s.strip_suffix('\n'))
        .ok_or_else(bad)?;
    let (left, right) = line.split_once('\t').ok_or_else(bad)?;
    // `u64::from_str` also takes a leading `+`.
    let count = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
            .ok_or_else(bad)
    };
    Ok((count(left)?, count(right)?))
}

/// What the detail panel says beside the deployed revision.
///
/// `None` when there is nothing to say (the machine was not observed). `revision` is the report's
/// `deployed_revision`, which says whether it was dirty even when the count is unknown.
#[must_use]
pub fn describe(
    revision: Option<&str>,
    counts: Option<&CommitsBehind>,
    unknown: Option<&str>,
    files: Option<&str>,
) -> Option<String> {
    let commits = |n: u64| if n == 1 { "commit" } else { "commits" };
    let mut text = match (counts, unknown) {
        (Some(c), _) if c.not_in_head > 0 => format!(
            "diverged: {} {} behind HEAD, {} not in HEAD",
            c.behind,
            commits(c.behind),
            c.not_in_head
        ),
        (Some(c), _) if c.behind > 0 => {
            format!("{} {} behind HEAD", c.behind, commits(c.behind))
        }
        (Some(_), _) => "up to date with HEAD".to_owned(),
        (None, Some(why)) => format!("unknown: {}", sanitize_line(why)),
        (None, None) => return None,
    };
    // [`crate::files::describe`]'s words, about the same commits.
    if let Some(files) = files {
        text.push_str("; ");
        text.push_str(files);
    }
    if counts.is_some_and(|c| c.dirty)
        || revision
            .and_then(DeployedCommit::parse)
            .is_some_and(|c| c.dirty())
    {
        text.push_str("; deployed with uncommitted changes");
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_full_lowercase_id_is_a_commit_with_or_without_dirty() {
        let long = "a".repeat(64);
        for id in [ID, long.as_str()] {
            let clean = DeployedCommit::parse(id).unwrap();
            assert_eq!((clean.id(), clean.dirty()), (id, false));
            let dirty = DeployedCommit::parse(&format!("{id}-dirty")).unwrap();
            assert_eq!((dirty.id(), dirty.dirty()), (id, true));
        }
    }

    #[test]
    fn nothing_else_is_a_commit() {
        let mut refused: Vec<String> = [
            "",
            "-dirty",
            "HEAD",
            "main",
            "a..b",
            "-x",
            "--upload-pack=x",
            "6a2f1c0e9d",
        ]
        .map(str::to_owned)
        .into();
        refused.extend([
            ID.to_uppercase(),
            ID[..39].to_owned(),
            format!("{ID}0"),
            "a".repeat(63),
            "a".repeat(65),
            format!("-{}", &ID[1..]),
            format!("g{}", &ID[1..]),
            format!("{}\n", &ID[..39]),
            format!("{}\0", &ID[..39]),
            format!("{ID}\n"),
            format!(" {ID}"),
            format!("{ID}^"),
            format!("{ID}-dirty-dirty"),
            format!("{ID}-Dirty"),
            // 40 bytes, not 40 digits.
            format!("é{}", &ID[..38]),
        ]);
        for text in refused {
            assert_eq!(DeployedCommit::parse(&text), None, "{text:?}");
        }
    }

    #[test]
    fn counts_are_two_numbers_a_tab_and_a_newline() {
        assert_eq!(parse_left_right(b"0\t0\n"), Ok((0, 0)));
        assert_eq!(parse_left_right(b"2\t17\n"), Ok((2, 17)));
        for bad in [
            &b""[..],
            b"\n",
            b"1\t2",
            b"1 2\n",
            b"1\n",
            b"1\t\n",
            b"\t2\n",
            b"+1\t2\n",
            b"-1\t2\n",
            b"1\t2\t3\n",
            b"1\t2\n\n",
            b"1\t2\nwarning\n",
            b"warning\n1\t2\n",
            b" 1\t2\n",
            b"1\t2 \n",
            b"a\tb\n",
            b"\xff\t1\n",
            // One past u64::MAX.
            b"18446744073709551616\t0\n",
        ] {
            assert!(parse_left_right(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_answer_reads_differently() {
        let c = |behind, not_in_head| CommitsBehind {
            behind,
            not_in_head,
            dirty: false,
            head: String::new(),
        };
        let say = |counts: CommitsBehind| describe(Some(ID), Some(&counts), None, None).unwrap();
        assert_eq!(say(c(0, 0)), "up to date with HEAD");
        assert_eq!(say(c(1, 0)), "1 commit behind HEAD");
        assert_eq!(say(c(3, 0)), "3 commits behind HEAD");
        assert_eq!(
            say(c(3, 2)),
            "diverged: 3 commits behind HEAD, 2 not in HEAD"
        );
        assert_eq!(
            say(c(0, 1)),
            "diverged: 0 commits behind HEAD, 1 not in HEAD"
        );
        assert_eq!(
            describe(None, None, Some("why\u{1b}[2J"), None).unwrap(),
            "unknown: why"
        );
        assert_eq!(describe(Some(ID), None, None, None), None);
        assert_eq!(
            describe(
                Some(&format!("{ID}-dirty")),
                Some(&c(3, 0)),
                None,
                Some("x")
            )
            .unwrap(),
            "3 commits behind HEAD; x; deployed with uncommitted changes"
        );
        // Dirty is said with a count, and without one.
        let dirty = format!("{ID}-dirty");
        for text in [
            describe(Some(&dirty), Some(&c(0, 0)), None, None),
            describe(Some(&dirty), None, Some("why"), None),
            describe(
                None,
                Some(&CommitsBehind {
                    dirty: true,
                    ..c(2, 0)
                }),
                None,
                None,
            ),
        ] {
            assert!(
                text.as_ref()
                    .unwrap()
                    .ends_with("; deployed with uncommitted changes"),
                "{text:?}"
            );
        }
    }
}
