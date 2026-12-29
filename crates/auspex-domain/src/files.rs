//! How many of the commits a machine is behind touch a file that machine imports.
//!
//! The files are measured, not guessed: `nix -v` names every Nix file it evaluates
//! (`evaluating file '<path>'`), and the ones under the fleet's own source are the machine's.
//! That message is not a stable interface, so **no line under the source is "unknown", never
//! 0**. Files read only as data (`readFile`, `readDir`, `fromJSON`, copied sources) are not
//! named; `flake.lock` is added by the caller, since a new input changes every machine.

use std::collections::BTreeSet;

/// The count, or why there is none.
pub type FilesAnswer = Result<u64, FilesUnknown>;

/// Why the count is unknown. The `Display` text is what the report and the panel say.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FilesUnknown {
    /// Asked, no answer yet.
    #[error("still being counted")]
    Computing,
    /// The machine's configuration did not evaluate, so it has no list of files.
    #[error("not counted: the configuration did not evaluate")]
    NotEvaluated,
    /// A headless run evaluates nothing for this, and nothing was cached.
    #[error("not computed: --json and --plain use a cached list only, and there is none")]
    NotComputed,
    /// nix named no file under the fleet's source.
    #[error("unknown, this nix does not name its files")]
    Unnamed,
    /// The evaluation named more files than the cap.
    #[error("the evaluation named too many files to count")]
    TooManyFiles,
    /// The history since the deployed commit is larger than the cap.
    #[error("the history since the deployed commit is too large to read")]
    HistoryTooLarge,
    /// The worktree changed while nix was evaluating.
    #[error("the worktree changed during evaluation")]
    TreeChanged,
    /// The evaluation for the list of files failed.
    #[error("listing its files failed: {0}")]
    Evaluation(String),
    /// git failed, or the fleet is not one it can be asked about.
    #[error("{0}")]
    Git(String),
}

/// The path in one line of `nix -v`'s output, when the line is `evaluating file '<path>'`.
///
/// The path is taken as it is, quotes and spaces included: nix does not escape it, so it ends
/// at the line's last `'`.
#[must_use]
pub fn evaluating_path(line: &[u8]) -> Option<&[u8]> {
    line.strip_prefix(b"evaluating file '")?.strip_suffix(b"'")
}

/// `path` relative to the source `root`, when it is below it and stays below it: no empty,
/// `.` or `..` component. Another root (an input, `«nix-internal»`) is `None`.
#[must_use]
pub fn under_root<'a>(root: &[u8], path: &'a [u8]) -> Option<&'a [u8]> {
    if root.is_empty() {
        return None;
    }
    let rel = path.strip_prefix(root)?.strip_prefix(b"/")?;
    rel.split(|&b| b == b'/')
        .all(|c| !matches!(c, b"" | b"." | b".."))
        .then_some(rel)
}

/// A commit header of [`count_touching`]'s input: `\x01` and a full commit id.
fn is_header(token: &[u8]) -> bool {
    token
        .strip_prefix(b"\x01")
        .is_some_and(|id| matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit))
}

/// How many commits name a file in `files`.
///
/// `log` is `git log -z --name-only --format=%x01%H`: per commit a header, then, when it has a
/// diff, a newline before its first name, each name ending in NUL. A commit with no diff (an
/// empty one, an ordinary merge) names nothing and does not count.
///
/// # Errors
///
/// One line when it is not that, so a count is never read out of text that is not one.
pub fn count_touching(log: &[u8], files: &BTreeSet<String>) -> Result<u64, String> {
    let bad = || "git log printed something other than commits and names".to_owned();
    if log.is_empty() {
        return Ok(0);
    }
    let log = log.strip_suffix(b"\0").ok_or_else(bad)?;
    let (mut count, mut seen, mut counted, mut first) = (0, false, false, false);
    for token in log.split(|&b| b == 0) {
        if is_header(token) {
            (seen, counted, first) = (true, false, true);
            continue;
        }
        if !seen {
            return Err(bad());
        }
        if token.is_empty() {
            // A combined (merge) diff starts its names after an empty field, with no newline.
            first = false;
            continue;
        }
        let name = if std::mem::take(&mut first) {
            token.strip_prefix(b"\n").ok_or_else(bad)?
        } else {
            token
        };
        if !counted && std::str::from_utf8(name).is_ok_and(|n| files.contains(n)) {
            counted = true;
            count += 1;
        }
    }
    Ok(count)
}

/// What the panel says about the count, after "N commits behind HEAD". `None` when there is
/// nothing to say.
#[must_use]
pub fn describe(count: Option<u64>, unknown: Option<&str>) -> Option<String> {
    Some(match (count, unknown) {
        (Some(0), _) => "none touch files this machine imports".to_owned(),
        (Some(1), _) => "1 touches files this machine imports".to_owned(),
        (Some(n), _) => format!("{n} touch files this machine imports"),
        (None, Some(why)) => format!("its files: {}", crate::text::sanitize_line(why)),
        (None, None) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_a_path_only_in_nix_s_own_words() {
        assert_eq!(
            evaluating_path(b"evaluating file '/nix/store/h-source/a.nix'"),
            Some(&b"/nix/store/h-source/a.nix"[..])
        );
        // Quotes and spaces are part of the name: nix does not escape them.
        assert_eq!(
            evaluating_path(b"evaluating file '/r/sp ace/q'x.nix'"),
            Some(&b"/r/sp ace/q'x.nix"[..])
        );
        for other in [
            &b""[..],
            b"evaluating file '/a",
            b"evaluating file /a'",
            b"trace: evaluating file '/a'",
            b"warning: Git tree is dirty",
        ] {
            assert_eq!(evaluating_path(other), None, "{other:?}");
        }
    }

    #[test]
    fn only_paths_that_stay_below_the_root_are_the_fleet_s() {
        let root = b"/nix/store/h-source";
        let rel = |p: &'static [u8]| under_root(root, p);
        assert_eq!(rel(b"/nix/store/h-source/a.nix"), Some(&b"a.nix"[..]));
        assert_eq!(
            rel(b"/nix/store/h-source/d/a b.nix"),
            Some(&b"d/a b.nix"[..])
        );
        for other in [
            &b"/nix/store/h-source"[..],
            b"/nix/store/h-source/",
            b"/nix/store/h-source-two/a.nix",
            b"/nix/store/other-source/a.nix",
            b"/home/me/fleet/flake.nix",
            "\u{ab}nix-internal\u{bb}/derivation-internal.nix".as_bytes(),
            b"/nix/store/h-source/../x/a.nix",
            b"/nix/store/h-source/d/../../a.nix",
            b"/nix/store/h-source//etc/passwd",
            b"/nix/store/h-source/./a.nix",
        ] {
            assert_eq!(under_root(root, other), None, "{other:?}");
        }
        assert_eq!(under_root(b"", b"/a"), None);
    }

    fn files(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    fn header(c: char) -> String {
        format!("\x01{}\0", c.to_string().repeat(40))
    }

    #[test]
    fn commits_are_counted_once_each_from_z_output() {
        // Two names of mine; nothing (a merge); somebody else's; one with a newline and spaces.
        let log = format!(
            "{}\na b\0c\0{}\0{}\nother\0{}\nz\nq\0",
            header('a'),
            header('b'),
            header('c'),
            header('d')
        );
        let mine = files(&["a b", "c", "z\nq"]);
        assert_eq!(count_touching(log.as_bytes(), &mine), Ok(2));
        assert_eq!(count_touching(log.as_bytes(), &files(&["other"])), Ok(1));
        assert_eq!(count_touching(log.as_bytes(), &files(&[])), Ok(0));
        assert_eq!(count_touching(b"", &mine), Ok(0));
        // Only empty commits.
        let log = format!("{}\0{}\0", header('a'), header('b'));
        assert_eq!(count_touching(log.as_bytes(), &mine), Ok(0));
        for bad in [
            "x".to_owned(),
            "x\0".to_owned(),
            format!("{}\na", header('a')),
            format!("{}a\0", header('a')),
        ] {
            assert!(count_touching(bad.as_bytes(), &mine).is_err(), "{bad:?}");
        }
    }

    /// git 2.56's `--diff-merges=dense-combined` with `-z`: a merge with a change of its own has
    /// an empty field where an ordinary commit's newline is.
    #[test]
    fn a_combined_merge_diff_is_read() {
        let mine: BTreeSet<String> = ["b".to_owned()].into();
        let log = format!("{}\0a\0b\0{}\nb\0", header('a'), header('c'));
        assert_eq!(count_touching(log.as_bytes(), &mine), Ok(2));
    }

    #[test]
    fn every_answer_reads_differently() {
        assert_eq!(
            describe(Some(0), None).unwrap(),
            "none touch files this machine imports"
        );
        assert_eq!(
            describe(Some(1), None).unwrap(),
            "1 touches files this machine imports"
        );
        assert_eq!(
            describe(Some(4), None).unwrap(),
            "4 touch files this machine imports"
        );
        assert_eq!(
            describe(None, Some("why\u{1b}[2J")).unwrap(),
            "its files: why"
        );
        assert_eq!(describe(None, None), None);
    }
}
