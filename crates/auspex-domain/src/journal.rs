//! A failed unit's journal: which names may be asked for, the script that asks, and what the
//! answer means.
//!
//! The name comes from the machine's own probe, so it is **outside text that goes back into a
//! remote shell**. It is only ever written into the script as a [`UnitName`], quoted by
//! [`single_quote`].

use crate::text::{sanitize_line, sanitized_tail, single_quote};

/// How many journal entries are asked for, and the most lines that are shown. An entry may be
/// several lines, so older entries can drop out.
pub const JOURNAL_LINES: usize = 200;

/// The longest line shown, in characters; a longer one is cut there, and the `…` that says so
/// is one character more.
pub const MAX_JOURNAL_LINE: usize = 1000;

/// The most leading blanks kept: a continuation line is indented under its message.
const MAX_INDENT: usize = 60;

/// The longest unit name systemd allows (`UNIT_NAME_MAX`).
const MAX_UNIT_NAME: usize = 255;

/// The unit types of `systemd.unit(5)`.
pub(crate) const SUFFIXES: [&str; 11] = [
    ".service",
    ".socket",
    ".device",
    ".mount",
    ".automount",
    ".swap",
    ".target",
    ".path",
    ".timer",
    ".slice",
    ".scope",
];

/// A unit name that may be written into the journal script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitName(String);

impl UnitName {
    /// Accepts systemd's unit-name characters (`[A-Za-z0-9:_.\@-]`, `\` for its `\x2d`
    /// escapes), at most 255 bytes, with a unit type's suffix and a stem before it.
    ///
    /// Glob characters are not in the set, which matters beyond the shell: `journalctl -u`
    /// expands `*?[` itself. A leading `-` is refused too, though `--unit=` would take it: no
    /// unit an operator needs starts with one, save the root `-.mount` and `-.slice`.
    ///
    /// # Errors
    ///
    /// One line, which does not quote the name.
    pub fn parse(name: &str) -> Result<Self, String> {
        if name.len() > MAX_UNIT_NAME {
            return Err(format!(
                "the unit name is longer than {MAX_UNIT_NAME} bytes"
            ));
        }
        if name.starts_with('-') {
            return Err("the unit name starts with `-`".to_owned());
        }
        if !name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'\\' | b'@' | b'-')
        }) {
            return Err(
                "the unit name has a character outside systemd's set (letters, digits, \
                 : _ . \\ @ -)"
                    .to_owned(),
            );
        }
        if !SUFFIXES
            .iter()
            .any(|s| name.len() > s.len() && name.ends_with(s))
        {
            return Err("the unit name has no known unit type suffix".to_owned());
        }
        Ok(Self(name.to_owned()))
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The script sent on stdin to `/bin/sh -s`: one read-only query. The `PATH` extension is the
/// probe's; `exec`, so the shell is not left holding the pipe.
#[must_use]
pub fn journal_script(unit: &UnitName) -> String {
    format!(
        "PATH=/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:$PATH\n\
         export PATH\n\
         exec journalctl --no-pager --output=short-iso --lines={JOURNAL_LINES} --unit={}\n",
        single_quote(unit.as_str())
    )
}

/// What `journalctl` had to say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Journal {
    /// The journal's lines, oldest first.
    Lines {
        /// The newest lines, made safe for a terminal.
        lines: Vec<String>,
        /// Output was dropped or a line shortened.
        cut: bool,
        /// journalctl said this login does not see every message.
        partial: bool,
    },
    /// Asked and answered: the unit has no lines.
    Empty,
    /// This login may not read the unit's messages.
    Denied,
}

/// Whether `stderr` is journalctl saying this login cannot see other users' or the system's
/// messages (a hint with exit 0, or a refusal).
#[must_use]
pub fn permission_hint(stderr: &str) -> bool {
    stderr.contains("not seeing messages from other users")
        || stderr.contains("insufficient permissions")
}

/// Whether `stderr` is journalctl refusing outright, with no journal file opened.
///
/// Only this makes a **failed** query a permission matter. The hint and the warnings also come
/// before a real failure, which must keep its own words.
#[must_use]
pub fn permission_refused(stderr: &str) -> bool {
    stderr.contains("No journal files were opened due to insufficient permissions")
}

/// The line, safe and at most [`MAX_JOURNAL_LINE`] characters, and whether it was shortened.
pub(crate) fn shown(line: &str) -> (String, bool) {
    let indent = line
        .chars()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .take(MAX_INDENT)
        .count();
    let mut out = " ".repeat(indent);
    out.push_str(&sanitize_line(line));
    match out.char_indices().nth(MAX_JOURNAL_LINE) {
        Some((end, _)) => {
            out.truncate(end);
            out.push('…');
            (out, true)
        }
        None => (out, false),
    }
}

/// Reads the output of a `journalctl` that exited 0.
///
/// `head_cut` says the start of `stdout` was dropped at the byte cap, so its first line is only
/// an end of one. That line is left out: with its indent gone, text inside a message could pass
/// for an entry. It is kept, marked, only when there is no other.
///
/// # Errors
///
/// One line, when journalctl found no journal at all: that is not "no entries".
pub fn parse_journal(stdout: &str, stderr: &str, head_cut: bool) -> Result<Journal, String> {
    let partial = permission_hint(stderr);
    let mut cut = head_cut;
    // Judged as it will be shown: a line of control characters only says nothing.
    let says = |l: &str| !sanitize_line(l).trim().is_empty() && l.trim() != "-- No entries --";
    // Blank lines after it do not count: they are not shown, and would leave "no lines".
    let only_line = !stdout.lines().skip(1).any(says);
    let mut lines: Vec<String> = stdout
        .lines()
        .enumerate()
        .filter(|(i, l)| says(l) && (!head_cut || *i > 0 || only_line))
        .map(|(i, l)| {
            let (mut line, shortened) = shown(l);
            cut |= shortened;
            if head_cut && i == 0 {
                line.insert(0, '…');
            }
            line
        })
        .collect();
    if let Some(extra) = lines.len().checked_sub(JOURNAL_LINES).filter(|n| *n > 0) {
        lines.drain(..extra);
        cut = true;
    }
    if !lines.is_empty() {
        return Ok(Journal::Lines {
            lines,
            cut,
            partial,
        });
    }
    if partial {
        return Ok(Journal::Denied);
    }
    if stderr.contains("No journal files were found") {
        return Err(sanitized_tail(stderr, 1).pop().unwrap_or_default());
    }
    Ok(Journal::Empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HINT: &str = "Hint: You are currently not seeing messages from other users and the \
                        system.\n      Users in groups 'adm' can see all messages.\n";

    #[test]
    fn unit_names_accepted() {
        let long = format!("{}.service", "a".repeat(255 - ".service".len()));
        for ok in [
            "a.service",
            "forgejo-runner.service",
            "getty@tty1.service",
            r"dev-disk-by\x2duuid-a:b_c.mount",
            r"systemd-fsck@dev-disk-by\x2dlabel-x.service",
            "x.socket",
            "x.device",
            "x.automount",
            "x.swap",
            "x.target",
            "x.path",
            "x.timer",
            "x.slice",
            "x.scope",
            long.as_str(),
        ] {
            assert_eq!(UnitName::parse(ok).unwrap().as_str(), ok);
        }
    }

    #[test]
    fn unit_names_refused() {
        let long = format!("{}.service", "a".repeat(256 - ".service".len()));
        for bad in [
            "",
            "a'b.service",
            "a\"b.service",
            "$(reboot).service",
            "a$(id).service",
            "a`id`.service",
            "a\nb.service",
            "a.service\n",
            "a b.service",
            "a;b.service",
            "a|b.service",
            "a&b.service",
            "a/b.service",
            "*.service",
            "a?.service",
            "a[1].service",
            "-a.service",
            "--all.service",
            "-.mount",
            "a",
            "a.conf",
            ".service",
            "é.service",
            long.as_str(),
        ] {
            assert!(UnitName::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_script_is_the_one_read_only_query_with_the_name_quoted() {
        let unit = UnitName::parse(r"a\x2db.service").unwrap();
        assert_eq!(
            journal_script(&unit),
            "PATH=/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:$PATH\n\
             export PATH\n\
             exec journalctl --no-pager --output=short-iso --lines=200 \
             --unit='a\\x2db.service'\n"
        );
    }

    fn lines(journal: Journal) -> (Vec<String>, bool, bool) {
        match journal {
            Journal::Lines {
                lines,
                cut,
                partial,
            } => (lines, cut, partial),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn lines_are_sanitised_and_keep_their_indent() {
        let out = "\u{1b}[31mred\u{202e}\u{1b}[0m\r\n\n    at frame\n";
        assert_eq!(
            lines(parse_journal(out, "", false).unwrap()),
            (
                vec!["red".to_owned(), "    at frame".to_owned()],
                false,
                false
            )
        );
    }

    #[test]
    fn the_indent_is_capped() {
        let out = format!("{}deep\n", " ".repeat(MAX_INDENT + 10));
        assert_eq!(
            lines(parse_journal(&out, "", false).unwrap()).0,
            [format!("{}deep", " ".repeat(MAX_INDENT))]
        );
    }

    /// systemd's two warnings come with entries and exit 0: partial, not denied.
    #[test]
    fn warnings_about_unopened_files_read_as_partial() {
        for warning in [
            "Warning: some journal files were not opened due to insufficient permissions.",
            "Warning: journal has been rotated since unit was started and some journal files were \
             not opened due to insufficient permissions, output may be incomplete.",
        ] {
            let (got, cut, partial) = lines(parse_journal("x\n", warning, false).unwrap());
            assert_eq!((got, cut, partial), (vec!["x".to_owned()], false, true));
            assert!(!permission_refused(warning), "{warning}");
        }
        assert!(permission_refused(
            "No journal files were opened due to insufficient permissions."
        ));
        assert!(!permission_refused(HINT));
    }

    #[test]
    fn a_long_line_is_cut() {
        let exact = "é".repeat(MAX_JOURNAL_LINE);
        let (got, cut, _) = lines(parse_journal(&exact, "", false).unwrap());
        assert_eq!((got[0].as_str(), cut), (exact.as_str(), false));
        let (got, cut, _) = lines(parse_journal(&format!("{exact}é"), "", false).unwrap());
        assert_eq!(got[0], format!("{exact}…"));
        assert!(cut);
    }

    #[test]
    fn the_newest_lines_are_kept() {
        let out = (0..JOURNAL_LINES + 5)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\nl");
        let out = format!("l{out}\n");
        let (got, cut, _) = lines(parse_journal(&out, "", false).unwrap());
        assert_eq!(got.len(), JOURNAL_LINES);
        assert_eq!(got[0], "l5");
        assert_eq!(got.last().unwrap(), "l204");
        assert!(cut);
        let (got, cut, _) = lines(parse_journal("il\nwhole\n", "", true).unwrap());
        assert_eq!(got, ["whole"]);
        assert!(cut);
        // The only line stays, marked: better than "no lines".
        for alone in ["il\n", "il\n\n  \n"] {
            let (got, cut, _) = lines(parse_journal(alone, "", true).unwrap());
            assert_eq!((got, cut), (vec!["…il".to_owned()], true));
        }
    }

    #[test]
    fn no_entries_permission_and_no_journal_are_different() {
        assert_eq!(
            parse_journal("-- No entries --\n", "", false),
            Ok(Journal::Empty)
        );
        assert_eq!(
            parse_journal("-- No entries --\n", HINT, false),
            Ok(Journal::Denied)
        );
        assert!(lines(parse_journal("x\n", HINT, false).unwrap()).2);
        assert_eq!(
            parse_journal(
                "-- No entries --\n",
                "No journal files were found.\n",
                false
            ),
            Err("No journal files were found.".to_owned())
        );
        assert!(permission_hint(
            "No journal files were opened due to insufficient permissions."
        ));
        assert!(!permission_hint("Failed to add match: Invalid argument"));
    }

    /// After a cut at the start, a following line that shows as nothing must not be the reason
    /// the cut line is dropped.
    #[test]
    fn a_line_of_control_characters_does_not_count_after_a_cut() {
        let got = parse_journal("tail of an entry\n\u{1b}[0m\u{7}\n", "", true).unwrap();
        let Journal::Lines { lines, .. } = got else {
            panic!("{got:?}");
        };
        assert_eq!(lines, ["…tail of an entry"]);
    }
}
