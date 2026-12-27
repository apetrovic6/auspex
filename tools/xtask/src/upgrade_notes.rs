//! Upgrade notes: what a deployment has to do when a product takes a template change ([ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)).
//!
//! `docs/upgrading.md` is carried into every product. `update` regenerates the product at the
//! pinned and the target revision and prints [`new_entries`] between the two copies of this file,
//! so "set `auth.public_url` before deploying this" reaches the person running the update rather
//! than only the commit log.
//!
//! Kept in xtask's library, next to `recipe`, because the CLI (which products strip) and the
//! product's own checks both need it.
//!
//! An entry is a `## <YYYY-MM-DD> — <title>` heading and the text under it. Entries are keyed by
//! the heading, not by a commit: the merge SHA does not exist yet when the PR is written. The file
//! is append-only. An edited entry would change what an update reports for a jump it has already
//! made, and a removed one would hide a step from a product that has not crossed it yet. Two
//! checks hold that:
//! - [`check`], in `cargo xtask check`: the file exists and parses (well-formed, unique headings).
//!   It runs in a sandboxed derivation with no `.git`, so it cannot see history.
//! - [`check_against_base`], `cargo xtask check-upgrade-notes <base>`: no entry of the base was
//!   edited or removed. A host step, beside `proto::breaking`, with the same base.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

pub const PATH: &str = "docs/upgrading.md";

/// The separator between date and title. An em dash, as written in the ADRs' prose.
const SEPARATOR: &str = " — ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The heading without the leading `## `: `2026-11-14 — Web login needs …`.
    pub heading: String,
    /// The text under the heading, without leading and trailing blank lines, so appending an
    /// entry after this one does not change it.
    pub body: String,
}

/// The entries of an upgrade-notes file, in file order.
///
/// Text before the first `## ` heading is the file's preamble and is not an entry. A `## ` line
/// inside a fenced code block belongs to the body. Refuses a heading that is not
/// `YYYY-MM-DD — <title>`, a heading used twice, and an entry with no text.
///
/// # Errors
///
/// Any of those three, naming the heading and, for a malformed one, its line.
pub fn parse(text: &str) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut current: Option<(String, Vec<&str>)> = None;
    let mut fence: Option<&str> = None;
    let finish = |entries: &mut Vec<Entry>, (heading, lines): (String, Vec<&str>)| -> Result<()> {
        let body = trim_blank_lines(&lines);
        ensure!(!body.is_empty(), "entry {heading:?} says nothing");
        ensure!(
            !entries.iter().any(|e| e.heading == heading),
            "heading {heading:?} appears twice; headings key the entries, so they must be unique"
        );
        entries.push(Entry { heading, body });
        Ok(())
    };
    for (index, line) in text.lines().enumerate() {
        let marker = fence_marker(line);
        if let Some(open) = fence {
            if marker == Some(open) {
                fence = None;
            }
        } else if marker.is_some() {
            fence = marker;
        } else if let Some(heading) = line.strip_prefix("## ") {
            let heading = heading.trim_end().to_owned();
            validate_heading(&heading).with_context(|| format!("line {}", index + 1))?;
            if let Some(done) = current.take() {
                finish(&mut entries, done)?;
            }
            current = Some((heading, Vec::new()));
            continue;
        }
        if let Some((_, lines)) = current.as_mut() {
            lines.push(line);
        }
    }
    if let Some(done) = current.take() {
        finish(&mut entries, done)?;
    }
    Ok(entries)
}

/// Entries in `target` absent from `base`, in target order.
///
/// Errs if an entry of `base` is missing from `target` or its body differs: the file is
/// append-only, and silently reporting an edited entry as old would hide the edit. Where new
/// entries sit, and whether their dates are in order, is not checked: PRs merge in a different
/// order from the one they were written in.
///
/// # Errors
///
/// Either file does not [`parse`], or an entry of `base` was edited or removed.
pub fn new_entries(base: &str, target: &str) -> Result<Vec<Entry>> {
    let base = parse(base).context("the base upgrade notes")?;
    let target = parse(target).context("the target upgrade notes")?;
    let mut violations = Vec::new();
    for old in &base {
        match target.iter().find(|e| e.heading == old.heading) {
            None => violations.push(format!("removed: {:?}", old.heading)),
            Some(new) if new.body != old.body => {
                violations.push(format!("edited: {:?}", old.heading));
            }
            Some(_) => {}
        }
    }
    if !violations.is_empty() {
        bail!(
            "{PATH} is append-only, and existing entries changed:\n  {}\n\
             add a new entry instead of changing one an update may already have reported",
            violations.join("\n  ")
        );
    }
    Ok(target
        .into_iter()
        .filter(|e| !base.iter().any(|old| old.heading == e.heading))
        .collect())
}

/// `cargo xtask check`: the file exists and parses. Template and product alike: a product that
/// deletes it turns every later update into a modify/delete conflict on it.
pub fn check(root: &Path, checked: &mut usize, problems: &mut Vec<String>) {
    *checked += 1;
    match std::fs::read_to_string(root.join(PATH)) {
        Ok(text) => {
            if let Err(error) = parse(&text) {
                problems.push(format!("{PATH}: {error:#}"));
            }
        }
        Err(error) => problems.push(format!(
            "{PATH}: {error} — the upgrade notes `update` reports from ([ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)) must exist"
        )),
    }
}

/// The append-only check against a base ref, with `proto::breaking`'s rules for the base.
///
/// - The zero SHA is a push that created the branch: nothing to compare, pass.
/// - A base that is not a commit in this clone: a warning locally; an error in CI or with
///   `require_base`, because a check that silently compares against nothing passes forever.
/// - A base without the file: the first notes, pass.
///
/// # Errors
///
/// A required base is missing, git cannot run, the file is gone from the working tree, or
/// [`new_entries`] refuses the change.
pub fn check_against_base(root: &Path, base: &str, require_base: bool) -> Result<()> {
    println!("upgrade notes (vs {base}):");
    if base == "0000000000000000000000000000000000000000" {
        println!("  first push, no previous notes");
        return Ok(());
    }
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .context("running git")
    };
    let resolved = git(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{base}^{{commit}}"),
    ])?;
    if !resolved.status.success() {
        eprintln!("  ! append-only NOT checked: no commit '{base}' in this clone");
        eprintln!("    fetch the base, or pass one: just upgrade-notes origin/master");
        let in_ci = ["CI", "GITHUB_ACTIONS", "FORGEJO_ACTIONS"]
            .iter()
            .any(|var| std::env::var_os(var).is_some());
        if in_ci || require_base {
            bail!("a base for the upgrade notes is required in CI");
        }
        return Ok(());
    }
    let baseline = String::from_utf8(resolved.stdout)
        .context("git rev-parse printed non-UTF-8")?
        .trim()
        .to_owned();
    let at_base = git(&["cat-file", "blob", &format!("{baseline}:{PATH}")])?;
    if !at_base.status.success() {
        println!("  '{base}' has no {PATH} yet; first notes");
        return Ok(());
    }
    let base_text =
        String::from_utf8(at_base.stdout).with_context(|| format!("{PATH} at {base}"))?;
    let head_text = std::fs::read_to_string(root.join(PATH))
        .with_context(|| format!("reading {PATH}; it is append-only, never deleted"))?;
    let added = new_entries(&base_text, &head_text)?;
    if added.is_empty() {
        println!("  ✓ unchanged entries");
    } else {
        println!("  ✓ append-only; new entries:");
        for entry in &added {
            println!("    {}", entry.heading);
        }
    }
    Ok(())
}

/// `YYYY-MM-DD — <title>`, with a plausible date. Not a calendar check: the date orders nothing
/// and only has to be what a person can read and search for.
fn validate_heading(heading: &str) -> Result<()> {
    let format = "an entry heading is `## YYYY-MM-DD — <title>` (em dash)";
    let Some((date, title)) = heading.split_once(SEPARATOR) else {
        bail!("{heading:?}: {format}");
    };
    let parts: Vec<&str> = date.split('-').collect();
    let valid_date = matches!(parts.as_slice(), [y, m, d]
        if y.len() == 4 && m.len() == 2 && d.len() == 2
            && [y, m, d].iter().all(|p| p.bytes().all(|b| b.is_ascii_digit()))
            && (1..=12).contains(&m.parse::<u8>().unwrap_or(0))
            && (1..=31).contains(&d.parse::<u8>().unwrap_or(0)));
    ensure!(valid_date, "{heading:?}: {date:?} is not a date; {format}");
    ensure!(!title.trim().is_empty(), "{heading:?}: no title; {format}");
    Ok(())
}

/// The fence a line opens or closes (` ``` ` or `~~~`), CommonMark's up-to-three-space indent.
fn fence_marker(line: &str) -> Option<&'static str> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let rest = &line[indent..];
    if indent > 3 {
        None
    } else if rest.starts_with("```") {
        Some("```")
    } else if rest.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

fn trim_blank_lines(lines: &[&str]) -> String {
    let blank = |l: &&str| l.trim().is_empty();
    let start = lines.iter().position(|l| !blank(l)).unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !blank(l))
        .map_or(start, |i| i + 1);
    lines[start..end].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREAMBLE: &str = "# Upgrading\n\nWhat a deployment must do.\n\n";
    const ONE: &str = "## 2026-11-14 — First\n\nSet `a`.\n";
    const TWO: &str = "## 2026-11-20 — Second\n\nSet `b`.\n\n- and `c`\n";
    const THREE: &str = "## 2026-12-01 — Third\n\nRun the migration.\n";

    fn file(entries: &[&str]) -> String {
        let mut text = PREAMBLE.to_owned();
        for entry in entries {
            text.push_str(entry);
            text.push('\n');
        }
        text
    }

    fn headings(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.heading.as_str()).collect()
    }

    #[test]
    fn parses_entries_and_skips_the_preamble() {
        let entries = parse(&file(&[ONE, TWO])).unwrap();
        assert_eq!(
            entries,
            vec![
                Entry {
                    heading: "2026-11-14 — First".into(),
                    body: "Set `a`.".into()
                },
                Entry {
                    heading: "2026-11-20 — Second".into(),
                    body: "Set `b`.\n\n- and `c`".into()
                },
            ]
        );
        assert_eq!(parse(PREAMBLE).unwrap(), []);
        assert_eq!(parse("").unwrap(), []);
    }

    #[test]
    fn a_heading_inside_a_fence_is_body() {
        let text =
            "## 2026-11-14 — First\n\n```md\n## not a heading\n```\n\n~~~\n## nor this\n~~~\n";
        let entries = parse(text).unwrap();
        assert_eq!(headings(&entries), ["2026-11-14 — First"]);
        assert!(entries[0].body.contains("## not a heading"));
        assert!(entries[0].body.contains("## nor this"));
    }

    #[test]
    fn refuses_malformed_headings() {
        for bad in [
            "## Web login",
            "## 2026-11-14 - hyphen, not em dash",
            "## 2026-13-01 — month",
            "## 2026-11-00 — day",
            "## 26-11-14 — year",
            "## 2026-11-14 — ",
        ] {
            let text = format!("{bad}\n\nbody\n");
            assert!(parse(&text).is_err(), "{bad:?} parsed");
        }
    }

    #[test]
    fn refuses_duplicate_headings_and_empty_entries() {
        let error = parse(&file(&[ONE, ONE])).unwrap_err();
        assert!(format!("{error:#}").contains("appears twice"), "{error:#}");
        let error = parse("## 2026-11-14 — First\n\n\n").unwrap_err();
        assert!(format!("{error:#}").contains("says nothing"), "{error:#}");
    }

    #[test]
    fn no_change_has_no_new_entries() {
        let text = file(&[ONE, TWO]);
        assert_eq!(new_entries(&text, &text).unwrap(), []);
    }

    #[test]
    fn one_new_entry() {
        let added = new_entries(&file(&[ONE]), &file(&[ONE, TWO])).unwrap();
        assert_eq!(headings(&added), ["2026-11-20 — Second"]);
        assert_eq!(added[0].body, "Set `b`.\n\n- and `c`");
    }

    #[test]
    fn several_new_entries_in_target_order() {
        let added = new_entries(&file(&[ONE]), &file(&[ONE, THREE, TWO])).unwrap();
        assert_eq!(
            headings(&added),
            ["2026-12-01 — Third", "2026-11-20 — Second"]
        );
        // From a base without the file's entries at all, e.g. an empty or preamble-only file.
        let added = new_entries(PREAMBLE, &file(&[ONE, TWO])).unwrap();
        assert_eq!(
            headings(&added),
            ["2026-11-14 — First", "2026-11-20 — Second"]
        );
    }

    #[test]
    fn an_edited_body_is_a_violation_not_a_new_entry() {
        let edited = ONE.replace("Set `a`.", "Set `a` and `z`.");
        let error = new_entries(&file(&[ONE, TWO]), &file(&[&edited, TWO, THREE])).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("edited: \"2026-11-14 — First\""),
            "{message}"
        );
        assert!(message.contains("append-only"), "{message}");
    }

    #[test]
    fn a_removed_or_renamed_entry_is_a_violation() {
        let error = new_entries(&file(&[ONE, TWO]), &file(&[TWO])).unwrap_err();
        assert!(format!("{error:#}").contains("removed: \"2026-11-14 — First\""));
        let renamed = ONE.replace("First", "Renamed");
        let error = new_entries(&file(&[ONE]), &file(&[&renamed])).unwrap_err();
        assert!(format!("{error:#}").contains("removed: \"2026-11-14 — First\""));
    }

    #[test]
    fn preamble_and_blank_line_changes_are_not_edits() {
        let target = format!("# Upgrading\n\nReworded preamble.\n\n{ONE}\n\n\n{TWO}");
        let added = new_entries(&file(&[ONE]), &target).unwrap();
        assert_eq!(headings(&added), ["2026-11-20 — Second"]);
    }

    #[test]
    fn check_requires_the_file_and_a_valid_one() {
        let dir = tempfile::tempdir().unwrap();
        let (mut checked, mut problems) = (0, Vec::new());
        check(dir.path(), &mut checked, &mut problems);
        assert_eq!((checked, problems.len()), (1, 1), "{problems:?}");

        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join(PATH), file(&[ONE, ONE])).unwrap();
        problems.clear();
        check(dir.path(), &mut checked, &mut problems);
        assert_eq!(problems.len(), 1, "{problems:?}");

        std::fs::write(dir.path().join(PATH), file(&[ONE, TWO])).unwrap();
        problems.clear();
        check(dir.path(), &mut checked, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
    }

    /// The template's own file parses: the invariant would say so too, but this names the cause
    /// in a unit test run rather than in `cargo xtask check`'s summary.
    #[test]
    fn the_repository_file_parses() {
        let text = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(PATH),
        )
        .unwrap();
        assert_ne!(parse(&text).unwrap(), []);
    }
}
