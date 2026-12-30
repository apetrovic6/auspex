//! Clan vars (AUS-20): what `clan vars check <machine>` prints, the generator names nix lists,
//! and the two joined into one status per generator. **No value ever**, public or secret.
//!
//! `clan vars check` logs, after free text that names files and quotes health messages
//! (recipient keys among them), one record (`clan_lib/vars/check.py`):
//!
//! ```text
//! Check results for machine 'luna':
//! Missing secret vars:
//!   - <generator>/<file>
//! Missing public vars:
//!   - <generator>/<file>
//! Unfixed secret vars:
//!   - <generator>/<file>
//! Invalid generators (outdated invalidation hash):
//!   - <generator>
//! ```
//!
//! or `All vars are present and valid.`, each section only when not empty. A var's id is
//! `<generator>/<file>` for a shared generator too (`vars/generator.py`, `id=`): nothing in it
//! says "shared", and only what is wrong is listed. So the full list and the share mark come
//! from nix.
//!
//! [`CheckParser`] keeps names out of that record and nothing else: a line before the header is
//! dropped unread, and a line after it that is not one of the above sets a flag, its text gone.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::text::sanitize_line;

/// The longest generator or file name shown, in characters.
pub const MAX_NAME_CHARS: usize = 128;
/// The most generators kept of either source.
pub const MAX_GENERATORS: usize = 500;
/// The most files kept of one generator, per list.
pub const MAX_FILES: usize = 64;

/// What is said when clan printed something that is not the record above.
pub const UNKNOWN_OUTPUT: &str = "clan printed something auspex does not know";
/// What is said when nix's answer is not the list asked for.
pub const UNKNOWN_LIST: &str = "nix printed something auspex does not know";

const HEADER_ALL_VALID: &str = "All vars are present and valid.";

/// Stands for a file clan named and auspex will not repeat: nix does not list it, so the text
/// after the generator's name could be anything.
pub const UNNAMED_FILE: &str = "(a name auspex does not show)";

/// A name as it may be shown: bounded, and marked when cut. Names are cleaned of control and
/// format characters where they are read, and compared whole: two that differ only past the
/// cut stay two.
#[must_use]
pub fn clean_name(name: &str) -> String {
    let name = sanitize_line(name);
    if name.chars().count() <= MAX_NAME_CHARS {
        return name;
    }
    let mut cut: String = name.chars().take(MAX_NAME_CHARS - 1).collect();
    cut.push('…');
    cut
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    MissingSecret,
    MissingPublic,
    Unfixed,
    Invalid,
}

fn section(line: &str) -> Option<Section> {
    match line {
        "Missing secret vars:" => Some(Section::MissingSecret),
        "Missing public vars:" => Some(Section::MissingPublic),
        "Unfixed secret vars:" => Some(Section::Unfixed),
        "Invalid generators (outdated invalidation hash):" => Some(Section::Invalid),
        _ => None,
    }
}

/// What is wrong with one generator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wrong {
    /// Secret files clan lists as missing: no value yet, or (for a shared one) a value this
    /// machine has no access to. clan's record does not say which.
    pub missing_secret: BTreeSet<String>,
    /// Public files with no value yet.
    pub missing_public: BTreeSet<String>,
    /// Secret files that need re-encryption (`clan vars fix`).
    pub unfixed: BTreeSet<String>,
    /// Its definition changed since it ran (invalidation hash).
    pub invalid: bool,
}

impl Wrong {
    /// Whether clan lists any file as missing.
    #[must_use]
    pub fn is_missing(&self) -> bool {
        !self.missing_secret.is_empty() || !self.missing_public.is_empty()
    }
}

/// What `clan vars check` said, ids as clan printed them. An id is `<generator>/<file>` and
/// either may hold a `/`, so [`join`] splits them against nix's names.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Findings {
    /// `<generator>/<file>`, under "Missing secret vars".
    pub missing_secret: BTreeSet<String>,
    /// Under "Missing public vars".
    pub missing_public: BTreeSet<String>,
    /// Under "Unfixed secret vars".
    pub unfixed: BTreeSet<String>,
    /// Generator names, under "Invalid generators".
    pub invalid: BTreeSet<String>,
    /// Something in the record was not understood (or did not fit), so a generator that is
    /// not listed may not be fine.
    pub unknown: bool,
}

/// Counts only: the ids are clan's text until [`join`] has matched them.
impl std::fmt::Debug for Findings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Findings")
            .field("missing_secret", &self.missing_secret.len())
            .field("missing_public", &self.missing_public.len())
            .field("unfixed", &self.unfixed.len())
            .field("invalid", &self.invalid.len())
            .field("unknown", &self.unknown)
            .finish()
    }
}

impl Findings {
    fn any(&self) -> bool {
        !(self.missing_secret.is_empty()
            && self.missing_public.is_empty()
            && self.unfixed.is_empty()
            && self.invalid.is_empty())
    }
}

/// Reads `clan vars check`'s output, one sanitised line at a time.
#[derive(Debug)]
pub struct CheckParser {
    header: String,
    seen: bool,
    /// The section being read, and whether it has had an id.
    section: Option<(Section, bool)>,
    all_valid: bool,
    /// Output outside stderr's record: the header does not clear it, as the two streams are
    /// not read in the order they were written.
    stray: bool,
    findings: Findings,
}

impl CheckParser {
    /// For the check of `machine`.
    #[must_use]
    pub fn new(machine: &str) -> Self {
        Self {
            header: format!("Check results for machine '{machine}':"),
            seen: false,
            section: None,
            all_valid: false,
            stray: false,
            findings: Findings::default(),
        }
    }

    /// A line of stderr, where clan logs.
    pub fn line(&mut self, line: &str) {
        let line = line.trim_end();
        if line == self.header {
            // The last one counts: whatever came before it was not the record.
            self.seen = true;
            self.section = None;
            self.all_valid = false;
            self.findings = Findings::default();
            return;
        }
        if line.is_empty() {
            return;
        }
        if let Some(next) = section(line) {
            self.close_section();
            self.section = Some((next, false));
        // Inside a section it cannot agree with the exit code: see `finish`.
        } else if line == HEADER_ALL_VALID {
            self.all_valid = true;
        // The indent is gone by here: the adapter's sanitiser trims every line.
        } else if !line
            .trim_start()
            .strip_prefix("- ")
            .is_some_and(|id| self.id(id))
        {
            self.findings.unknown = true;
        }
    }

    /// A line of stdout, where the check prints nothing.
    pub fn stdout(&mut self, line: &str) {
        if !line.trim().is_empty() {
            self.stray = true;
        }
    }

    /// Lines were lost before they got here.
    pub const fn lost(&mut self) {
        self.stray = true;
    }

    const fn close_section(&mut self) {
        if matches!(self.section, Some((_, false))) {
            self.findings.unknown = true;
        }
    }

    fn id(&mut self, id: &str) -> bool {
        let Some((section, _)) = self.section else {
            return false;
        };
        let ids = match section {
            Section::MissingSecret => &mut self.findings.missing_secret,
            Section::MissingPublic => &mut self.findings.missing_public,
            Section::Unfixed => &mut self.findings.unfixed,
            Section::Invalid => &mut self.findings.invalid,
        };
        // A file's id has a `/` with something on both sides of it.
        let shaped = match section {
            Section::Invalid => !id.is_empty(),
            _ => splits(id).next().is_some(),
        };
        if !shaped {
            return false;
        }
        ids.insert(id.to_owned());
        self.section = Some((section, true));
        true
    }

    /// The verdict, with clan's exit code (`None` when a signal ended it).
    ///
    /// # Errors
    ///
    /// Why nothing can be said: clan failed before it printed a result (an evaluation error
    /// exits 1 too), or printed no record at all. The text is auspex's own: never clan's.
    pub fn finish(mut self, code: Option<i32>) -> Result<Findings, String> {
        self.close_section();
        if !self.seen {
            return Err(match code {
                Some(0) => UNKNOWN_OUTPUT.to_owned(),
                Some(c) => format!(
                    "clan vars check failed (exit {c}) before printing a result, as for an \
                     evaluation error; run it by hand to see why"
                ),
                None => "clan vars check was killed by a signal".to_owned(),
            });
        }
        let found = self.findings.any();
        // The record and the exit code must agree: 0 is all valid, 1 is a list.
        let agree = match code {
            Some(0) => self.all_valid && !found,
            Some(1) => !self.all_valid && found,
            _ => false,
        };
        if !agree || self.stray {
            self.findings.unknown = true;
        }
        Ok(self.findings)
    }
}

/// One generator as nix lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Shared between machines.
    pub share: bool,
    /// The files it declares.
    pub files: BTreeSet<String>,
}

/// The generators of a machine, from nix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// By name, whole.
    pub generators: BTreeMap<String, Listed>,
    /// There were more than [`MAX_GENERATORS`].
    pub cut: bool,
}

#[derive(Deserialize)]
struct RawGenerator {
    share: bool,
    files: Vec<String>,
}

/// Reads `{ <generator>: { share, files: [..] } }`.
///
/// # Errors
///
/// [`UNKNOWN_LIST`]: never the parser's own message, which can quote what it read.
pub fn parse_listing(json: &str) -> Result<Listing, String> {
    let raw: BTreeMap<String, RawGenerator> =
        serde_json::from_str(json).map_err(|_| UNKNOWN_LIST.to_owned())?;
    let cut = raw.len() > MAX_GENERATORS;
    let generators = raw
        .into_iter()
        .take(MAX_GENERATORS)
        .map(|(name, g)| {
            let files = g.files.iter().map(|f| sanitize_line(f)).collect();
            (
                sanitize_line(&name),
                Listed {
                    share: g.share,
                    files,
                },
            )
        })
        .collect();
    Ok(Listing { generators, cut })
}

/// Every way to read `id` as `<generator>/<file>`, both non-empty.
fn splits(id: &str) -> impl Iterator<Item = (&str, &str)> {
    id.match_indices('/')
        .map(|(i, _)| (&id[..i], &id[i + 1..]))
        .filter(|(g, f)| !g.is_empty() && !f.is_empty())
}

fn spaced(s: &str) -> bool {
    s.chars().any(char::is_whitespace)
}

/// Which generator an id is about.
struct Split<'a> {
    generator: &'a str,
    /// The file as it may be shown.
    file: &'a str,
    /// Whether this id leaves the rest of the record unsure.
    unsure: bool,
}

/// Splits a file's id against nix's names; `None` when its generator cannot be told.
///
/// A complete list settles it: exactly one listed generator may fit. One that fits none is
/// shown under the name clan gave when there is only one way to read it. Without a complete list
/// another generator could fit, so only an id with one way to read it is used.
fn split<'a>(id: &'a str, listing: Option<&Listing>) -> Option<Split<'a>> {
    let complete = listing.filter(|l| !l.cut);
    let mut fits =
        splits(id).filter(|(g, _)| complete.is_some_and(|l| l.generators.contains_key(*g)));
    let (first, second) = (fits.next(), fits.next());
    if second.is_some() {
        return None;
    }
    if let Some((generator, file)) = first {
        let listed = complete
            .and_then(|l| l.generators.get(generator))
            .is_some_and(|g| g.files.contains(file));
        // With a space in it, only a file nix lists is known to be a name and not a sentence.
        let named = listed || !spaced(file);
        return Some(Split {
            generator,
            file: if named { file } else { UNNAMED_FILE },
            unsure: !named,
        });
    }
    let mut all = splits(id);
    let (Some((generator, file)), None) = (all.next(), all.next()) else {
        return None;
    };
    if spaced(generator) {
        return None;
    }
    Some(Split {
        generator,
        file: if spaced(file) { UNNAMED_FILE } else { file },
        unsure: complete.is_some() || spaced(file),
    })
}

/// Where in [`Wrong`] a section's files go.
type Files = fn(&mut Wrong) -> &mut BTreeSet<String>;

/// The findings by generator, and whether they are all there is.
fn attribute(findings: &Findings, listing: Option<&Listing>) -> (BTreeMap<String, Wrong>, bool) {
    let complete = listing.filter(|l| !l.cut);
    let mut unknown = findings.unknown;
    let mut wrong: BTreeMap<String, Wrong> = BTreeMap::new();
    // Bounded like the list: what does not fit leaves the rest unsure.
    let mut unlisted = 0;
    let mut entry = |wrong: &mut BTreeMap<String, Wrong>, name: &str| {
        let listed = listing.is_some_and(|l| l.generators.contains_key(name));
        if !listed && !wrong.contains_key(name) {
            if unlisted >= MAX_GENERATORS {
                return false;
            }
            unlisted += 1;
        }
        wrong.entry(name.to_owned()).or_default();
        true
    };
    let sections: [(&BTreeSet<String>, Files); 3] = [
        (&findings.missing_secret, |w| &mut w.missing_secret),
        (&findings.missing_public, |w| &mut w.missing_public),
        (&findings.unfixed, |w| &mut w.unfixed),
    ];
    for (ids, files) in sections {
        for id in ids {
            let Some(at) = split(id, listing) else {
                unknown = true;
                continue;
            };
            unknown |= at.unsure;
            if !entry(&mut wrong, at.generator) {
                unknown = true;
            } else if let Some(w) = wrong.get_mut(at.generator) {
                let files = files(w);
                let file = clean_name(at.file);
                if files.len() < MAX_FILES || files.contains(&file) {
                    files.insert(file);
                } else {
                    unknown = true;
                }
            }
        }
    }
    for name in &findings.invalid {
        let listed = listing.is_some_and(|l| l.generators.contains_key(name));
        if !listed && spaced(name) {
            unknown = true;
            continue;
        }
        unknown |= !listed && complete.is_some();
        if !entry(&mut wrong, name) {
            unknown = true;
        } else if let Some(w) = wrong.get_mut(name) {
            w.invalid = true;
        }
    }
    (wrong, unknown)
}

/// A generator's status, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VarStatus {
    /// A file has no value.
    Missing,
    /// The invalidation hash is outdated.
    Regenerate,
    /// A secret needs re-encryption.
    Reencrypt,
    /// clan gave no verdict.
    Unknown,
    /// Nothing wrong.
    Ok,
}

impl VarStatus {
    /// In words.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Regenerate => "needs regeneration",
            Self::Reencrypt => "needs re-encryption",
            Self::Unknown => "unknown",
            Self::Ok => "ok",
        }
    }
}

/// One generator, both sources joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarRow {
    /// Its name.
    pub generator: String,
    /// The worst thing about it.
    pub status: VarStatus,
    /// Shared between machines; `None` when nix did not list it.
    pub shared: Option<bool>,
    /// What clan named.
    pub wrong: Wrong,
    /// clan named it and nix's list, which was read, does not have it.
    pub only_in_check: bool,
}

/// The tab's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarsReport {
    /// Worst first, then by name.
    pub rows: Vec<VarRow>,
    /// Why clan's verdict is missing or incomplete.
    pub check_note: Option<String>,
    /// Why nix's list is missing or incomplete.
    pub list_note: Option<String>,
    /// The list was read and is only the first part of it.
    pub list_cut: bool,
}

/// Joins what clan said with what nix listed.
#[must_use]
pub fn join(check: Result<Findings, String>, list: Result<Listing, String>) -> VarsReport {
    let (findings, why) = match check {
        Ok(f) => (f, None),
        Err(why) => (
            Findings {
                unknown: true,
                ..Findings::default()
            },
            Some(why),
        ),
    };
    let (listing, list_note) = match list {
        Ok(l) => {
            let note = l
                .cut
                .then(|| format!("only the first {MAX_GENERATORS} generators are listed"));
            (Some(l), note)
        }
        Err(why) => (None, Some(why)),
    };
    let list_cut = listing.as_ref().is_some_and(|l| l.cut);
    let (wrong, unknown) = attribute(&findings, listing.as_ref());
    let check_note = why.or_else(|| unknown.then(|| UNKNOWN_OUTPUT.to_owned()));
    let names: BTreeSet<&String> = wrong
        .keys()
        .chain(listing.iter().flat_map(|l| l.generators.keys()))
        .collect();
    let mut rows: Vec<VarRow> = names
        .into_iter()
        .map(|name| {
            let wrong = wrong.get(name).cloned().unwrap_or_default();
            let listed = listing.as_ref().and_then(|l| l.generators.get(name));
            let status = if wrong.is_missing() {
                VarStatus::Missing
            } else if wrong.invalid {
                VarStatus::Regenerate
            } else if !wrong.unfixed.is_empty() {
                VarStatus::Reencrypt
            } else if unknown {
                VarStatus::Unknown
            } else {
                VarStatus::Ok
            };
            VarRow {
                generator: clean_name(name),
                status,
                shared: listed.map(|l| l.share),
                only_in_check: listed.is_none() && listing.is_some() && !list_cut,
                wrong,
            }
        })
        .collect();
    rows.sort_by(|a, b| (a.status, &a.generator).cmp(&(b.status, &b.generator)));
    VarsReport {
        rows,
        check_note,
        list_note,
        list_cut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(lines: &[&str], code: i32) -> Result<Findings, String> {
        let mut p = CheckParser::new("luna");
        for l in lines {
            p.line(l);
        }
        p.finish(Some(code))
    }

    const HEAD: &str = "Check results for machine 'luna': ";
    const SECTIONS: [(&str, &str); 4] = [
        ("Missing secret vars:", "a/secret"),
        ("Missing public vars:", "b/public"),
        ("Unfixed secret vars:", "c/unfixed"),
        ("Invalid generators (outdated invalidation hash):", "d"),
    ];

    /// The report over a list that could not be read: what clan alone named.
    fn alone(f: &Findings) -> VarsReport {
        join(Ok(f.clone()), Err("no list".to_owned()))
    }

    fn status_of(f: &Findings, name: &str) -> VarStatus {
        alone(f)
            .rows
            .iter()
            .find(|r| r.generator == name)
            .expect("listed")
            .status
    }

    #[test]
    fn every_section_alone_and_together() {
        let want = [
            ("a", VarStatus::Missing),
            ("b", VarStatus::Missing),
            ("c", VarStatus::Reencrypt),
            ("d", VarStatus::Regenerate),
        ];
        for ((head, id), (name, status)) in SECTIONS.iter().zip(want) {
            let item = format!("  - {id}");
            let f = read(&[HEAD, head, &item, ""], 1).unwrap();
            assert!(!f.unknown, "{head}");
            assert_eq!(alone(&f).rows.len(), 1);
            assert_eq!(status_of(&f, name), status);
        }
        let items: Vec<String> = SECTIONS.iter().map(|(_, id)| format!("  - {id}")).collect();
        let mut all = vec![HEAD];
        for ((head, _), item) in SECTIONS.iter().zip(&items) {
            all.push(head);
            all.push(item);
        }
        let f = read(&all, 1).unwrap();
        assert!(!f.unknown);
        assert_eq!(alone(&f).rows.len(), 4);
    }

    #[test]
    fn all_valid_is_ok_only_with_exit_0() {
        let listing = || parse_listing(r#"{"g":{"share":true,"files":["x"]}}"#);
        let ok = join(read(&[HEAD, HEADER_ALL_VALID], 0), listing());
        assert_eq!(ok.rows[0].status, VarStatus::Ok);
        assert_eq!(ok.rows[0].shared, Some(true));
        assert_eq!(ok.check_note, None);
        for (lines, code) in [
            (vec![HEAD, HEADER_ALL_VALID], 1),
            (vec![HEAD], 0),
            (vec![HEAD], 1),
            (vec![HEAD, "Missing secret vars:", "  - a/b"], 0),
            (vec![HEAD, "Missing secret vars:", "  - a/b"], 2),
            (
                vec![
                    HEAD,
                    "Missing secret vars:",
                    "Unfixed secret vars:",
                    "  - a/b",
                ],
                1,
            ),
        ] {
            assert!(read(&lines, code).unwrap().unknown, "{lines:?} {code}");
        }
    }

    #[test]
    fn a_failure_without_a_record_is_not_a_finding() {
        let noise = [
            "error: attribute 'x' missing",
            "Missing secret vars:",
            "  - a/b",
        ];
        assert!(read(&noise, 1).unwrap_err().contains("failed (exit 1)"));
        assert_eq!(read(&noise, 0).unwrap_err(), UNKNOWN_OUTPUT);
        // Another machine's header is not this one's.
        let other = ["Check results for machine 'sol':", HEADER_ALL_VALID];
        assert!(read(&other, 0).is_err());
        assert!(CheckParser::new("luna").finish(None).is_err());
    }

    #[test]
    fn what_is_not_understood_leaves_no_text_behind() {
        const VALUE: &str = "hunter2-value";
        let lines = [
            "[luna] Secret var needs update: hunter2-value",
            "  - hunter2-value/before-the-header",
            HEAD,
            "Missing secret vars:",
            "  - a/b",
            "hunter2-value",
            "  - hunter2-value",
            "  - hunter2 value/with-spaces",
            "  - hunter2-value/",
            "Invalid generators (outdated invalidation hash):",
            "  - hunter2-value said/slash",
            "  - g",
        ];
        let f = read(&lines, 1).unwrap();
        assert!(f.unknown);
        let report = join(Ok(f.clone()), Err(UNKNOWN_LIST.to_owned()));
        assert!(
            !format!("{f:?}{report:?}").contains("hunter2"),
            "{report:?}"
        );
        assert_eq!(report.check_note.as_deref(), Some(UNKNOWN_OUTPUT));
        assert!(!report.rows.iter().any(|r| r.only_in_check));
        assert!(!parse_listing(VALUE).unwrap_err().contains(VALUE));
        let wrong = parse_listing(r#"{"g":{"share":"hunter2-value","files":[]}}"#).unwrap_err();
        assert_eq!(wrong, UNKNOWN_LIST);
    }

    #[test]
    fn unknown_output_never_makes_a_generator_ok() {
        let listing = || parse_listing(r#"{"g":{"share":false,"files":[]}}"#);
        let odd = join(read(&[HEAD, HEADER_ALL_VALID, "surprise"], 0), listing());
        assert_eq!(odd.rows[0].status, VarStatus::Unknown);
        let failed = join(Err("boom".to_owned()), listing());
        assert_eq!(failed.rows[0].status, VarStatus::Unknown);
        assert_eq!(failed.check_note.as_deref(), Some("boom"));
        let mut p = CheckParser::new("luna");
        p.line(HEAD);
        p.line(HEADER_ALL_VALID);
        p.stdout("something");
        assert!(p.finish(Some(0)).unwrap().unknown);
        // Read before the header, as the other pipe may be.
        let mut p = CheckParser::new("luna");
        p.stdout("something");
        p.line(HEAD);
        p.line(HEADER_ALL_VALID);
        assert!(p.finish(Some(0)).unwrap().unknown);
    }

    #[test]
    fn only_what_follows_the_last_header_counts() {
        let faked = [
            HEAD,
            "Missing secret vars:",
            "- fake/x",
            HEAD,
            HEADER_ALL_VALID,
        ];
        let f = read(&faked, 0).unwrap();
        assert!(!f.any() && !f.unknown);
    }

    #[test]
    fn lost_lines_leave_the_record_unsure() {
        let mut p = CheckParser::new("luna");
        p.line(HEAD);
        p.line(HEADER_ALL_VALID);
        p.lost();
        assert!(p.finish(Some(0)).unwrap().unknown);
    }

    #[test]
    fn lines_as_the_adapter_hands_them_over() {
        let lines = [HEAD.trim_end(), "Missing secret vars:", "- a/b"];
        let f = read(&lines, 1).unwrap();
        assert!(!f.unknown);
        assert!(f.missing_secret.contains("a/b"));
    }

    #[test]
    fn worst_first_and_marked_when_only_clan_names_it() {
        let lines = [
            HEAD,
            "Missing public vars:",
            "  - z/pub",
            "Unfixed secret vars:",
            "  - z/sec",
            "  - m/sec",
            "Invalid generators (outdated invalidation hash):",
            "  - m",
            "  - z",
        ];
        let listing = parse_listing(
            r#"{"a":{"share":false,"files":["f"]},"z":{"share":true,"files":["pub","sec"]}}"#,
        );
        let report = join(read(&lines, 1), listing);
        let got: Vec<_> = report
            .rows
            .iter()
            .map(|r| (r.generator.as_str(), r.status, r.only_in_check))
            .collect();
        assert_eq!(
            got,
            [
                ("z", VarStatus::Missing, false),
                ("m", VarStatus::Regenerate, true),
                // `m` fits nothing nix lists, so nothing else is vouched for.
                ("a", VarStatus::Unknown, false),
            ]
        );
    }

    /// `{ name: { share: false, files } }`.
    fn listed(generators: &[(&str, &[&str])]) -> Listing {
        let entries: serde_json::Map<String, serde_json::Value> = generators
            .iter()
            .map(|(name, files)| {
                let entry = serde_json::json!({ "share": false, "files": files });
                ((*name).to_owned(), entry)
            })
            .collect();
        parse_listing(&serde_json::Value::Object(entries).to_string()).unwrap()
    }

    fn missing(ids: &[&str], listing: Result<Listing, String>) -> VarsReport {
        let items: Vec<String> = ids.iter().map(|id| format!("- {id}")).collect();
        let mut lines = vec![HEAD, "Missing secret vars:"];
        lines.extend(items.iter().map(String::as_str));
        join(read(&lines, 1), listing)
    }

    fn statuses(r: &VarsReport) -> Vec<(&str, VarStatus)> {
        r.rows
            .iter()
            .map(|r| (r.generator.as_str(), r.status))
            .collect()
    }

    #[test]
    fn a_slash_in_a_generators_name_is_split_against_nix() {
        let list = listed(&[("wifi.a/b", &["password"]), ("other", &["f"])]);
        let report = missing(&["wifi.a/b/password"], Ok(list));
        assert_eq!(
            statuses(&report),
            [("wifi.a/b", VarStatus::Missing), ("other", VarStatus::Ok)]
        );
        assert!(report.rows[0].wrong.missing_secret.contains("password"));
        assert_eq!(report.check_note, None);
    }

    #[test]
    fn an_id_that_reads_two_ways_is_neither_and_nothing_is_ok() {
        let list = listed(&[("a", &["b/f"]), ("a/b", &["f"]), ("c", &["f"])]);
        let report = missing(&["a/b/f"], Ok(list));
        assert_eq!(
            statuses(&report),
            [
                ("a", VarStatus::Unknown),
                ("a/b", VarStatus::Unknown),
                ("c", VarStatus::Unknown)
            ]
        );
        assert_eq!(report.check_note.as_deref(), Some(UNKNOWN_OUTPUT));
    }

    #[test]
    fn an_id_that_fits_nothing_in_a_complete_list_leaves_nothing_ok() {
        let list = || listed(&[("g", &["f"])]);
        // One way to read it: shown as clan names it, and marked.
        let one = missing(&["gone/f"], Ok(list()));
        assert_eq!(
            statuses(&one),
            [("gone", VarStatus::Missing), ("g", VarStatus::Unknown)]
        );
        assert!(one.rows[0].only_in_check);
        // Two ways: no name is made up.
        let two = missing(&["x/y/f"], Ok(list()));
        assert_eq!(statuses(&two), [("g", VarStatus::Unknown)]);
        let invalid = [
            HEAD,
            "Invalid generators (outdated invalidation hash):",
            "- x",
        ];
        let report = join(read(&invalid, 1), Ok(list()));
        assert_eq!(
            statuses(&report),
            [("x", VarStatus::Regenerate), ("g", VarStatus::Unknown)]
        );
    }

    #[test]
    fn a_file_name_with_a_space_marks_its_generator() {
        let report = missing(
            &["g/my file"],
            Ok(listed(&[("g", &["my file"]), ("h", &["f"])])),
        );
        assert_eq!(
            statuses(&report),
            [("g", VarStatus::Missing), ("h", VarStatus::Ok)]
        );
        assert!(report.rows[0].wrong.missing_secret.contains("my file"));
        // Text nix does not list is not repeated, and nothing else is taken as fine.
        for list in [
            Ok(listed(&[("g", &["f"]), ("h", &["f"])])),
            Err("no list".to_owned()),
        ] {
            let report = missing(&["g/hunter2 value"], list);
            assert_eq!(statuses(&report)[0], ("g", VarStatus::Missing));
            assert!(report.rows[0].wrong.missing_secret.contains(UNNAMED_FILE));
            assert!(!format!("{report:?}").contains("hunter2"), "{report:?}");
            assert_eq!(report.check_note.as_deref(), Some(UNKNOWN_OUTPUT));
        }
        // A sentence before the slash is no generator.
        let report = missing(&["see hunter2/f"], Ok(listed(&[("g", &["f"])])));
        assert_eq!(statuses(&report), [("g", VarStatus::Unknown)]);
    }

    #[test]
    fn without_a_complete_list_only_an_id_that_reads_one_way_is_used() {
        let cut = || {
            let mut l = listed(&[("a/b", &["f"])]);
            l.cut = true;
            l
        };
        for list in [Ok(cut()), Err("no list".to_owned())] {
            let report = missing(&["a/b/f"], list);
            assert!(!report.rows.iter().any(|r| r.status != VarStatus::Unknown));
            assert_eq!(report.check_note.as_deref(), Some(UNKNOWN_OUTPUT));
        }
        // Past the cut a generator is not "only in clan's check".
        let report = missing(&["z/f"], Ok(cut()));
        assert_eq!(statuses(&report)[0], ("z", VarStatus::Missing));
        assert!(!report.rows[0].only_in_check);
        assert!(report.list_cut);
        assert_eq!(report.check_note, None);
    }

    #[test]
    fn a_list_and_all_valid_with_exit_1_do_not_agree() {
        let lines = [HEAD, HEADER_ALL_VALID, "Missing secret vars:", "- a/b"];
        assert!(read(&lines, 1).unwrap().unknown);
    }

    #[test]
    fn an_empty_last_section_leaves_the_record_unsure() {
        let lines = [
            HEAD,
            "Missing secret vars:",
            "- a/b",
            "Unfixed secret vars:",
        ];
        assert!(read(&lines, 1).unwrap().unknown);
    }

    #[test]
    fn the_list_is_cut_past_the_cap_and_not_at_it() {
        let of = |n: usize| {
            let many: Vec<String> = (0..n)
                .map(|i| format!(r#""g{i}":{{"share":false,"files":[]}}"#))
                .collect();
            parse_listing(&format!("{{{}}}", many.join(","))).unwrap()
        };
        assert!(!of(MAX_GENERATORS).cut);
        let over = of(MAX_GENERATORS + 1);
        assert!(over.cut);
        assert_eq!(over.generators.len(), MAX_GENERATORS);
    }

    #[test]
    fn names_are_cleaned_and_bounded() {
        let long = "n".repeat(1000);
        let other = format!("{long}x");
        let list = listed(&[
            ("evil\u{1b}[31m\u{202e}", &[]),
            (&long, &["f"]),
            (&other, &["f"]),
        ]);
        let report = missing(&[&format!("{long}/f")], Ok(list));
        for r in &report.rows {
            let name = &r.generator;
            assert!(
                !name.chars().any(|c| c.is_control() || c == '\u{202e}'),
                "{name:?}"
            );
            assert!(name.chars().count() <= MAX_NAME_CHARS);
        }
        // A cut name says it was cut.
        assert_eq!(
            report
                .rows
                .iter()
                .filter(|r| r.generator.ends_with('…'))
                .count(),
            2
        );
        // Two that differ only past the cut are two rows.
        assert_eq!(report.rows.len(), 3);
        assert_eq!(report.rows[0].status, VarStatus::Missing);
        assert_eq!(report.check_note, None);

        let mut ids: Vec<String> = (0..=MAX_FILES).map(|i| format!("g/f{i}")).collect();
        ids.extend((0..MAX_GENERATORS).map(|i| format!("h{i}/f")));
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let report = missing(&ids, Err("no list".to_owned()));
        assert_eq!(report.check_note.as_deref(), Some(UNKNOWN_OUTPUT));
        assert_eq!(report.rows.len(), MAX_GENERATORS);
        let g = report.rows.iter().find(|r| r.generator == "g").unwrap();
        assert_eq!(g.wrong.missing_secret.len(), MAX_FILES);
    }
}
