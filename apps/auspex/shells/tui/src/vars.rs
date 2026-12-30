//! What the vars tab (`v`) says: each generator and its status, or in words why there is no
//! answer. Names only: the report carries no value.

use auspex_core::{VarsState, VarsView};
use auspex_domain::vars::{VarRow, VarStatus, VarsReport};

/// What a line is, for styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The tab's verdict.
    Summary,
    /// A generator that is fine.
    Ok,
    /// A generator that needs something.
    Trouble,
    /// auspex's own words.
    Note,
}

fn files(label: &str, set: &std::collections::BTreeSet<String>) -> Option<(Kind, String)> {
    (!set.is_empty()).then(|| {
        let list: Vec<&str> = set.iter().map(String::as_str).collect();
        (Kind::Note, format!("  {label}: {}", list.join(", ")))
    })
}

fn row(r: &VarRow) -> Vec<(Kind, String)> {
    let kind = match r.status {
        VarStatus::Ok => Kind::Ok,
        VarStatus::Unknown => Kind::Note,
        _ => Kind::Trouble,
    };
    let mut line = format!("{}: {}", r.generator, r.status.word());
    if r.shared == Some(true) {
        line.push_str(" [shared]");
    }
    if r.only_in_check {
        line.push_str(" [only in clan's check]");
    }
    let mut out = vec![(kind, line)];
    // clan lists a shared secret this machine has no access to as missing, like one with no
    // value: which it is cannot be told from its record.
    let secret = if r.shared == Some(false) {
        "no value"
    } else {
        "missing or no access"
    };
    out.extend(files(secret, &r.wrong.missing_secret));
    out.extend(files("no value", &r.wrong.missing_public));
    out.extend(files("re-encrypt", &r.wrong.unfixed));
    if r.wrong.invalid && r.status != VarStatus::Regenerate {
        out.push((Kind::Note, "  also needs regeneration".to_owned()));
    }
    out
}

fn summary(report: &VarsReport) -> Option<(Kind, String)> {
    let complete = report.check_note.is_none() && report.list_note.is_none();
    let total = report.rows.len();
    if total == 0 {
        return complete.then(|| (Kind::Summary, "no vars".to_owned()));
    }
    let count = |s: VarStatus| report.rows.iter().filter(|r| r.status == s).count();
    if count(VarStatus::Ok) == total {
        // Without the list the rows are only what clan named, and it names what is wrong.
        let what = if report.list_cut {
            format!("the {total} shown are ok")
        } else {
            format!("all {total} ok")
        };
        return Some((Kind::Summary, what));
    }
    let parts: Vec<String> = [
        VarStatus::Missing,
        VarStatus::Regenerate,
        VarStatus::Reencrypt,
        VarStatus::Unknown,
        VarStatus::Ok,
    ]
    .into_iter()
    .filter(|s| count(*s) > 0)
    .map(|s| format!("{} {}", count(s), s.word()))
    .collect();
    let of = if report.list_cut {
        format!("of the {total} shown: ")
    } else {
        String::new()
    };
    Some((Kind::Summary, format!("{of}{}", parts.join(", "))))
}

fn report_lines(machine: &str, report: &VarsReport) -> Vec<(Kind, String)> {
    let mut out: Vec<(Kind, String)> = Vec::new();
    if let Some(why) = &report.check_note {
        out.push((Kind::Trouble, why.clone()));
    }
    let unlisted = report.list_note.is_some() && !report.list_cut;
    if let Some(why) = &report.list_note {
        out.push((Kind::Trouble, why.clone()));
    }
    if unlisted {
        out.push((
            Kind::Note,
            "without the full list, only the generators clan named are shown, and none is \
             marked shared"
                .to_owned(),
        ));
    }
    // Without the list, "no problems" is all that is known: not how many there are.
    if unlisted && report.check_note.is_none() && report.rows.is_empty() {
        out.push((Kind::Summary, "clan found nothing wrong".to_owned()));
    }
    out.extend(summary(report));
    out.extend(report.rows.iter().flat_map(row));
    let any = |s: fn(&VarRow) -> bool| report.rows.iter().any(s);
    if any(|r| r.wrong.is_missing() || r.wrong.invalid) {
        out.push((Kind::Note, format!("run: clan vars generate {machine}")));
    }
    if any(|r| !r.wrong.unfixed.is_empty()) {
        out.push((Kind::Note, format!("run: clan vars fix {machine}")));
    }
    out
}

/// The tab's text, unwrapped.
#[must_use]
pub fn lines(view: &VarsView) -> Vec<(Kind, String)> {
    match &view.state {
        VarsState::Loading => vec![(Kind::Note, "loading…".to_owned())],
        VarsState::Busy => vec![(
            Kind::Note,
            "not asked: an update is running clan. Ask again when it has ended".to_owned(),
        )],
        VarsState::Read(report) => report_lines(&view.machine, report),
        VarsState::Failed(why) => vec![
            (Kind::Trouble, "could not read the vars:".to_owned()),
            (Kind::Trouble, why.clone()),
        ],
    }
}
