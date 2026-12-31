//! One unit's journal across the fleet (`:journal`): the words of the command, the script, what
//! each machine's answer means and how the answers become one stream.
//!
//! The ssh side and the permission rules are those of one failed unit's journal
//! ([`crate::journal`]). What is added: a time window, entries with their times, and the merge.
//!
//! Times are what each machine's own clock said, asked for in UTC so that they compare as text.

use crate::journal::{SUFFIXES, UnitName, permission_hint, shown};
use crate::text::{sanitize_line, sanitized_tail, single_quote};

/// The most lines shown of one machine; a message of several lines counts each.
pub const HOST_LINES: usize = 500;
/// The most bytes of text kept of one machine.
pub const HOST_BYTES: usize = 256 * 1024;
/// The most lines in the merged stream.
pub const TOTAL_LINES: usize = 2000;
/// The most bytes of text in the merged stream.
pub const TOTAL_BYTES: usize = 1024 * 1024;
/// The longest window that may be asked for, in seconds: 30 days.
pub const MAX_SINCE: u64 = 30 * 86_400;

/// How far back to look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Since(u64);

impl Since {
    /// One hour.
    pub const DEFAULT: Self = Self(3600);

    /// A whole number and `s`, `m`, `h` or `d`: `90s`, `15m`, `2h`, `7d`.
    ///
    /// # Errors
    ///
    /// One line, which does not quote the word.
    pub fn parse(word: &str) -> Result<Self, String> {
        let bad = || "the time is a number with s, m, h or d, such as 15m or 2h".to_owned();
        let unit = match word.chars().last() {
            Some('s') => 1,
            Some('m') => 60,
            Some('h') => 3600,
            Some('d') => 86_400,
            _ => return Err(bad()),
        };
        let number = &word[..word.len() - 1];
        // `u64::from_str` would take a leading `+`.
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        match number.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)) {
            Some(0) => Err("the time must be more than nothing".to_owned()),
            Some(secs) if secs <= MAX_SINCE => Ok(Self(secs)),
            _ => Err("the time is at most 30d".to_owned()),
        }
    }

    /// The window in seconds.
    #[must_use]
    pub const fn seconds(self) -> u64 {
        self.0
    }

    /// The window in the largest unit that holds it whole: `1h`, `90m`.
    #[must_use]
    pub fn label(self) -> String {
        let (size, letter) = [(86_400, 'd'), (3600, 'h'), (60, 'm')]
            .into_iter()
            .find(|(size, _)| self.0.is_multiple_of(*size))
            .unwrap_or((1, 's'));
        format!("{}{letter}", self.0 / size)
    }
}

/// The unit a word of `:journal` means: with no unit type's suffix, the service.
///
/// # Errors
///
/// As [`UnitName::parse`].
pub fn unit_of_word(word: &str) -> Result<UnitName, String> {
    if SUFFIXES.iter().any(|s| word.ends_with(s)) {
        UnitName::parse(word)
    } else {
        UnitName::parse(&format!("{word}.service"))
    }
}

/// The query for the entries of the last `since`, or with `None` for the newest entry of all,
/// which tells a unit with nothing lately from one the journal never heard of.
///
/// The command of [`crate::journal::journal_script`] with times in UTC to the microsecond. One
/// entry more than is shown is asked for, so that a cut is known and not guessed.
#[must_use]
pub fn script(unit: &UnitName, since: Option<Since>) -> String {
    let window = since.map_or_else(
        || "--lines=1".to_owned(),
        |s| format!("--since=-{}s --lines={}", s.seconds(), HOST_LINES + 1),
    );
    format!(
        "PATH=/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:$PATH\n\
         export PATH\n\
         exec journalctl --no-pager --utc --output=short-iso-precise {window} --unit={}\n",
        single_quote(unit.as_str())
    )
}

/// One journal entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// `YYYY-MM-DDTHH:MM:SS.ffffff`, UTC: ordered as text.
    pub time: String,
    /// The message's lines, made safe: the first without time and host name, then the indented
    /// ones.
    pub lines: Vec<String>,
}

/// What one machine's journal had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Entries, oldest first.
    Entries {
        /// The newest entries within the caps.
        entries: Vec<Entry>,
        /// Older entries were left out.
        cut: bool,
        /// journalctl said this login does not see every message.
        partial: bool,
        /// How many lines of the output were neither an entry nor a later line of one.
        unread: usize,
    },
    /// The journal has the unit, but nothing within the window.
    Quiet,
    /// The journal holds no line of the unit: it is not on this machine, or never logged.
    Lacks,
    /// This login may not read the unit's messages.
    Denied,
}

/// The time at the start of a line of `short-iso-precise`, and the rest of it.
fn stamp(line: &str) -> Option<(&str, &str)> {
    const SHAPE: &[u8] = b"0000-00-00T00:00:00.000000";
    let head = line.as_bytes().get(..SHAPE.len())?;
    let fits = head.iter().zip(SHAPE).all(|(b, s)| match s {
        b'0' => b.is_ascii_digit(),
        _ => b == s,
    });
    if !fits {
        return None;
    }
    let (time, rest) = line.split_at(SHAPE.len());
    // The offset (`+00:00` or `+0000`), then the host name, which the view says itself.
    let mut words = rest.splitn(3, ' ');
    let offset = words.next()?;
    if !(offset.starts_with('+') || offset.starts_with('-') || offset == "Z") {
        return None;
    }
    words.next()?;
    Some((time, words.next().unwrap_or_default()))
}

/// Drops the oldest until at most `lines` lines and `bytes` bytes are left; whether it did.
fn bound(entries: &mut Vec<Entry>, lines: usize, bytes: usize) -> bool {
    let mut count = 0;
    let mut size = 0;
    let mut keep = 0;
    for entry in entries.iter_mut().rev() {
        let n = entry.lines.len();
        let b: usize = entry.lines.iter().map(String::len).sum();
        if count + n > lines || size + b > bytes {
            break;
        }
        count += n;
        size += b;
        keep += 1;
    }
    // A newest entry that alone is over the caps keeps its start.
    if keep == 0
        && let Some(last) = entries.last_mut()
    {
        let mut size = 0;
        let fits = last
            .lines
            .iter()
            .take(lines)
            .take_while(|l| {
                size += l.len();
                size <= bytes
            })
            .count();
        if fits.max(1) < last.lines.len() {
            last.lines.truncate(fits.max(1));
            // Cut at its end, so said at its end.
            if let Some(line) = last.lines.last_mut() {
                line.push('…');
            }
        }
        keep = 1;
    }
    let older = entries.len().saturating_sub(keep);
    entries.drain(..older);
    older > 0
}

/// Reads the output of a `journalctl` of [`script`] that exited 0. `None`: no entry, and nothing
/// said about why, so the caller asks whether there is any at all.
///
/// `head_cut` says the start of `stdout` was dropped at the byte cap: what precedes the first
/// whole entry is left out.
///
/// # Errors
///
/// One line: no journal at all, or output with no entry that can be read.
pub fn parse(stdout: &str, stderr: &str, head_cut: bool) -> Result<Option<Found>, String> {
    let partial = permission_hint(stderr);
    let mut entries: Vec<Entry> = Vec::new();
    let mut cut = head_cut;
    let mut unread = 0;
    let mut first_unread = None;
    for (i, line) in stdout.lines().enumerate() {
        // journalctl's own marks (`-- No entries --`, `-- Boot … --`).
        if line.starts_with("-- ") || (head_cut && i == 0) {
            continue;
        }
        if let Some((time, rest)) = stamp(line) {
            // A shortened line ends in `…`; `cut` is about older lines that are gone.
            let (text, _) = shown(rest);
            entries.push(Entry {
                time: time.to_owned(),
                lines: vec![text],
            });
        } else if line.starts_with(' ') || line.starts_with('\t') {
            let (text, _) = shown(line);
            if text.trim().is_empty() {
                continue;
            }
            match entries.last_mut() {
                Some(entry) => entry.lines.push(text),
                // What is left of an entry the cut went through is said by the cut.
                None if head_cut => {}
                None => {
                    unread += 1;
                    first_unread.get_or_insert_with(|| sanitize_line(line));
                }
            }
        } else if !sanitize_line(line).is_empty() {
            unread += 1;
            first_unread.get_or_insert_with(|| sanitize_line(line));
        }
    }
    if entries.len() > HOST_LINES {
        entries.drain(..entries.len() - HOST_LINES);
        cut = true;
    }
    cut |= bound(&mut entries, HOST_LINES, HOST_BYTES);
    if !entries.is_empty() {
        return Ok(Some(Found::Entries {
            entries,
            cut,
            partial,
            unread,
        }));
    }
    if partial {
        return Ok(Some(Found::Denied));
    }
    if stderr.contains("No journal files were found") {
        return Err(sanitized_tail(stderr, 1).pop().unwrap_or_default());
    }
    if let Some(line) = first_unread {
        return Err(format!(
            "no entry could be read; lines that could not be: {unread}, the first: {line}"
        ));
    }
    if head_cut {
        return Err("the output was cut and held no whole entry".to_owned());
    }
    Ok(None)
}

/// One line of the merged stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedLine {
    /// The machine.
    pub machine: String,
    /// Which of the machine's lines this is, from 0: stays the same as other answers arrive.
    pub at: usize,
    /// The entry's time, for its first line; `None` for a continuation.
    pub time: Option<String>,
    /// The text, or `None` for the mark that says older lines of this machine were cut here.
    pub text: Option<String>,
}

/// All machines' entries in order of time; at the same time by machine name, and one machine's
/// entries in the order its journal had them.
///
/// `hosts` gives each machine's entries and whether older ones were already left out. The oldest
/// are dropped past [`TOTAL_LINES`] or [`TOTAL_BYTES`]; a mark stands where each machine's lines
/// were cut, before its first line that is left (at the top when none is).
#[must_use]
pub fn merge(hosts: &[(&str, &[Entry], bool)]) -> Vec<MergedLine> {
    let mut all: Vec<(&str, &str, usize, usize)> = hosts
        .iter()
        .enumerate()
        .flat_map(|(h, (name, entries, _))| {
            entries
                .iter()
                .enumerate()
                .map(move |(e, entry)| (entry.time.as_str(), *name, h, e))
        })
        .collect();
    all.sort_unstable_by(|a, b| (a.0, a.1, a.3).cmp(&(b.0, b.1, b.3)));
    let mut lines = 0;
    let mut bytes = 0;
    let mut from = all.len();
    for &(_, _, h, e) in all.iter().rev() {
        let entry = &hosts[h].1[e];
        lines += entry.lines.len();
        bytes += entry.lines.iter().map(String::len).sum::<usize>();
        if lines > TOTAL_LINES || bytes > TOTAL_BYTES {
            break;
        }
        from -= 1;
    }
    let mut cut: Vec<bool> = hosts.iter().map(|(_, _, cut)| *cut).collect();
    for &(_, _, h, _) in &all[..from] {
        cut[h] = true;
    }
    let mark = |h: usize| MergedLine {
        machine: hosts[h].0.to_owned(),
        at: usize::MAX,
        time: None,
        text: None,
    };
    let mut survives = vec![false; hosts.len()];
    for &(_, _, h, _) in &all[from..] {
        survives[h] = true;
    }
    let mut out: Vec<MergedLine> = (0..hosts.len())
        .filter(|&h| cut[h] && !survives[h])
        .map(mark)
        .collect();
    // Where each machine's next line stands among its own.
    let mut at: Vec<usize> = hosts.iter().map(|_| 0).collect();
    for (i, &(time, name, h, e)) in all.iter().enumerate() {
        let entry = &hosts[h].1[e];
        if i < from {
            at[h] += entry.lines.len();
            continue;
        }
        if std::mem::take(&mut cut[h]) {
            out.push(mark(h));
        }
        for (n, text) in entry.lines.iter().enumerate() {
            out.push(MergedLine {
                machine: name.to_owned(),
                at: at[h],
                time: (n == 0).then(|| time.to_owned()),
                text: Some(text.clone()),
            });
            at[h] += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(time: &str, lines: &[&str]) -> Entry {
        Entry {
            time: format!("2026-11-02T{time}"),
            lines: lines.iter().map(|l| (*l).to_owned()).collect(),
        }
    }

    fn line(time: &str, message: &str) -> String {
        format!("2026-11-02T{time}+00:00 host caddy[1]: {message}\n")
    }

    fn entries(found: Option<Found>) -> (Vec<Entry>, bool, bool) {
        match found {
            Some(Found::Entries {
                entries,
                cut,
                partial,
                ..
            }) => (entries, cut, partial),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_time_is_a_number_and_a_unit() {
        for (word, secs, label) in [
            ("90s", 90, "90s"),
            ("15m", 900, "15m"),
            ("2h", 7200, "2h"),
            ("120m", 7200, "2h"),
            ("7d", 604_800, "7d"),
            ("30d", MAX_SINCE, "30d"),
        ] {
            let since = Since::parse(word).unwrap();
            assert_eq!((since.seconds(), since.label().as_str()), (secs, label));
        }
        for bad in [
            "",
            "h",
            "2",
            "0s",
            "-1h",
            "+1h",
            "1.5h",
            "2 h",
            "31d",
            "99999999999999999999s",
            "999999999999999999d",
            "1h;reboot",
            "$(id)h",
            "1hé",
            "é",
        ] {
            assert!(Since::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_bare_word_is_the_service_and_hostile_ones_are_refused() {
        assert_eq!(unit_of_word("caddy").unwrap().as_str(), "caddy.service");
        assert_eq!(unit_of_word("a.timer").unwrap().as_str(), "a.timer");
        assert_eq!(unit_of_word("a.b").unwrap().as_str(), "a.b.service");
        for bad in [
            "",
            "$(reboot)",
            "`id`",
            "a;reboot",
            "a'b",
            "a\"b",
            "a|b",
            "a&b",
            "a>b",
            "a b",
            "a\nb",
            "*",
            "a?",
            "a[1]",
            "../etc",
            "-a",
            "--all",
            "--all.service",
            "é",
            &"a".repeat(300),
        ] {
            assert!(unit_of_word(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_scripts_are_journalctl_with_the_name_quoted() {
        let unit = UnitName::parse(r"a\x2db.service").unwrap();
        let head = "PATH=/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:$PATH\n\
                    export PATH\n\
                    exec journalctl --no-pager --utc --output=short-iso-precise ";
        assert_eq!(
            script(&unit, Some(Since::DEFAULT)),
            format!("{head}--since=-3600s --lines=501 --unit='a\\x2db.service'\n")
        );
        assert_eq!(
            script(&unit, None),
            format!("{head}--lines=1 --unit='a\\x2db.service'\n")
        );
    }

    #[test]
    fn entries_keep_their_times_and_continuations() {
        let out = format!(
            "-- Boot 123 --\n{}    at frame\n\n{}",
            line("10:00:00.000001", "boom\u{1b}[31m red\u{202e}"),
            "2026-11-02T10:00:01.000000+0000 host x: two\n",
        );
        let (got, cut, partial) = entries(parse(&out, "", false).unwrap());
        assert_eq!(
            got,
            [
                entry("10:00:00.000001", &["caddy[1]: boom red", "    at frame"]),
                entry("10:00:01.000000", &["x: two"]),
            ]
        );
        assert!(!cut && !partial);
    }

    #[test]
    fn nothing_permission_no_journal_and_garbage_differ() {
        let hint = "Hint: You are currently not seeing messages from other users and the system.";
        assert_eq!(parse("-- No entries --\n", "", false), Ok(None));
        assert_eq!(
            parse("-- No entries --\n", hint, false),
            Ok(Some(Found::Denied))
        );
        assert!(entries(parse(&line("10:00:00.000000", "x"), hint, false).unwrap()).2);
        assert_eq!(
            parse("", "No journal files were found.\n", false),
            Err("No journal files were found.".to_owned())
        );
        assert!(parse("Welcome to luna!\n", "", false).is_err());
    }

    #[test]
    fn past_the_caps_the_newest_are_kept() {
        let out: String = (0..=HOST_LINES)
            .map(|i| line(&format!("10:00:00.{i:06}"), &i.to_string()))
            .collect();
        let (got, cut, _) = entries(parse(&out, "", false).unwrap());
        assert_eq!((got.len(), cut), (HOST_LINES, true));
        assert_eq!(got[0].lines, ["caddy[1]: 1"]);
        // Lines count, not entries.
        let mut many = vec![entry("1", &["a"; 400]), entry("2", &["b"; 200])];
        assert!(bound(&mut many, HOST_LINES, HOST_BYTES));
        assert_eq!(many.len(), 1);
        // Bytes too, and an entry that alone is too big keeps its start.
        let mut big = vec![entry("1", &["aaaa"]), entry("2", &["bbbb", "cccc"])];
        assert!(bound(&mut big, 10, 6));
        assert_eq!(big, [entry("2", &["bbbb…"])]);
        // A shortened line says so itself: nothing older is gone.
        let long = line("10:00:00.000000", &"y".repeat(2000));
        let (got, cut, _) = entries(parse(&long, "", false).unwrap());
        assert!(got[0].lines[0].ends_with('…') && !cut);
        // A cut start of the output drops what is left of the first entry, even where that
        // is text inside a message that reads like a line of its own.
        let out = format!(
            "{}    more\n{}",
            line("09:00:00.000000", "not an entry"),
            line("10:00:00.000000", "whole")
        );
        let (got, cut, _) = entries(parse(&out, "", true).unwrap());
        assert_eq!(got, [entry("10:00:00.000000", &["caddy[1]: whole"])]);
        assert!(cut);
    }

    #[test]
    fn older_entries_dropped_for_bytes_are_said() {
        let long = "y".repeat(990);
        let out: String = (0..300)
            .map(|i| line(&format!("10:00:00.{i:06}"), &long))
            .collect();
        let (got, cut, _) = entries(parse(&out, "", false).unwrap());
        assert!(got.len() < 300 && cut, "{}", got.len());
    }

    #[test]
    fn a_cut_output_with_no_whole_entry_is_not_empty() {
        assert_eq!(
            parse("the end of one long line\n", "", true),
            Err("the output was cut and held no whole entry".to_owned())
        );
    }

    #[test]
    fn lines_that_cannot_be_read_are_counted() {
        let out = format!(
            "    before any entry\nnoise\n{}more noise\n-- Boot 1 --\n\n",
            line("10:00:00.000000", "x")
        );
        let Some(Found::Entries { unread, .. }) = parse(&out, "", false).unwrap() else {
            panic!("entries");
        };
        assert_eq!(unread, 3);
        let why = parse("noise\nmore\n", "", false).unwrap_err();
        assert!(why.ends_with("could not be: 2, the first: noise"), "{why}");
    }

    #[test]
    fn a_lines_number_counts_the_ones_dropped_before_it() {
        let many: Vec<Entry> = (0..TOTAL_LINES + 3)
            .map(|i| entry(&format!("2.{i:06}"), &["n"]))
            .collect();
        let got = merge(&[("m", &many, false)]);
        assert_eq!((got[0].text.as_deref(), got[1].at), (None, 3));
    }

    fn shown_of(lines: &[MergedLine]) -> Vec<String> {
        lines
            .iter()
            .map(|l| format!("{} {}", l.machine, l.text.as_deref().unwrap_or("<cut>")))
            .collect()
    }

    #[test]
    fn the_merge_is_by_time_then_name_then_the_journals_order() {
        let b = [entry("1", &["b1"]), entry("2", &["b2", " more"])];
        let a = [
            entry("2", &["a2", " x"]),
            entry("2", &["a2b"]),
            entry("3", &["a3"]),
        ];
        // The order the machines answered in does not matter.
        let one = merge(&[("b", &b, false), ("a", &a, false)]);
        assert_eq!(
            shown_of(&one),
            ["b b1", "a a2", "a  x", "a a2b", "b b2", "b  more", "a a3"]
        );
        assert_eq!(one, merge(&[("a", &a, false), ("b", &b, false)]));
        assert_eq!(one[1].at, 0);
        assert_eq!(one[2].at, 1);
        assert_eq!(one[2].time, None);
    }

    #[test]
    fn a_machines_cut_is_marked_where_its_lines_start() {
        let a = [entry("1", &["a1"])];
        let b = [entry("2", &["b2"])];
        let got = merge(&[("a", &a, false), ("b", &b, true)]);
        assert_eq!(shown_of(&got), ["a a1", "b <cut>", "b b2"]);
    }

    #[test]
    fn the_total_cap_drops_the_oldest_and_says_whose() {
        let old = [entry("1", &["old"])];
        let new: Vec<Entry> = (0..TOTAL_LINES)
            .map(|i| entry(&format!("2.{i:06}"), &["n"]))
            .collect();
        let got = merge(&[("old", &old, false), ("new", &new, false)]);
        assert_eq!(got.len(), TOTAL_LINES + 1);
        assert_eq!(shown_of(&got)[..2], ["old <cut>", "new n"]);
        let fat = "x".repeat(1000);
        let fats: Vec<Entry> = (0..1100)
            .map(|i| entry(&format!("3.{i:06}"), &[&fat]))
            .collect();
        let got = merge(&[("f", &fats, false)]);
        assert_eq!(got.len(), TOTAL_BYTES / 1000 + 1);
        assert_eq!(got[0].text, None);
    }
}
