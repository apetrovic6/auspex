//! Alertmanager alerts and which machine each is about.
//!
//! An alert names its subject only by its `instance` label, which is whatever the scrape config
//! made it (`luna:9100`, `[fd00::1]:9633`, a bare host). [`assign`] matches that against the
//! label each machine is known by, and would rather assign an alert to nobody than to the wrong
//! machine.
//!
//! An alert's labels and annotations are written outside auspex, so an [`Alert`] can only be
//! built through [`Alert::new`], which makes each text safe for a terminal and bounds it.
//! Deserialising goes through it too.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::text::sanitize_line;

/// The longest alert name kept, in characters.
pub const MAX_NAME: usize = 100;
/// The longest severity kept, in characters.
pub const MAX_SEVERITY: usize = 32;
/// The longest summary kept, in characters.
pub const MAX_SUMMARY: usize = 200;

/// One firing alert, as auspex shows it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "RawAlert")]
pub struct Alert {
    name: String,
    severity: Option<String>,
    summary: Option<String>,
}

#[derive(Deserialize)]
struct RawAlert {
    name: String,
    severity: Option<String>,
    summary: Option<String>,
}

impl TryFrom<RawAlert> for Alert {
    type Error = &'static str;

    fn try_from(raw: RawAlert) -> Result<Self, Self::Error> {
        Self::new(&raw.name, raw.severity.as_deref(), raw.summary.as_deref())
            .ok_or("an alert needs a name")
    }
}

/// `text` safe for one line and at most `max` characters, a cut one ending in `…`; `None` when
/// nothing is left.
fn clean(text: &str, max: usize) -> Option<String> {
    let mut s = sanitize_line(text);
    if s.chars().count() > max {
        s = s.chars().take(max.saturating_sub(1)).collect();
        s.push('…');
    }
    (!s.is_empty()).then_some(s)
}

impl Alert {
    /// An alert with its texts sanitised and capped, or `None` when nothing is left of the name.
    /// An empty severity or summary is none.
    #[must_use]
    pub fn new(name: &str, severity: Option<&str>, summary: Option<&str>) -> Option<Self> {
        Some(Self {
            name: clean(name, MAX_NAME)?,
            severity: severity.and_then(|s| clean(s, MAX_SEVERITY)),
            summary: summary.and_then(|s| clean(s, MAX_SUMMARY)),
        })
    }

    /// The `alertname` label.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The `severity` label.
    #[must_use]
    pub fn severity(&self) -> Option<&str> {
        self.severity.as_deref()
    }

    /// The `summary` annotation.
    #[must_use]
    pub fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }
}

/// A firing alert and the `instance` label it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FiredAlert {
    /// The `instance` label, as Alertmanager gave it: only compared, never shown.
    pub instance: String,
    /// The alert.
    pub alert: Alert,
}

/// The host part of an `instance` label: `host:port`, `[v6]:port`, `[v6]`, a bare IPv6 or a bare
/// host. An IP address is rewritten in its canonical form, so two spellings of one IPv6 address
/// compare equal. `None` for an empty host.
fn host(instance: &str) -> Option<String> {
    let host = instance.strip_prefix('[').map_or_else(
        || match instance.split_once(':') {
            // Exactly one colon, followed by a port. More than one is a bare IPv6.
            Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
            _ => instance,
        },
        |rest| rest.split_once(']').map_or(instance, |(h, _)| h),
    );
    if host.is_empty() {
        return None;
    }
    Some(
        host.parse::<IpAddr>()
            .map_or_else(|_| host.to_owned(), |ip| ip.to_string()),
    )
}

/// What [`assign`] made of the alerts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assigned {
    /// Every machine's alerts, empty when nothing is firing for it, sorted by name, severity and
    /// summary.
    pub machines: BTreeMap<String, Vec<Alert>>,
    /// How many alerts went to no machine: no label matched, or two machines share the host.
    /// Only counted, never named: a server also watches things outside the fleet.
    pub unmatched: usize,
}

/// Which alerts are each machine's, given each machine's `instance` label.
///
/// Every machine has an entry. An alert goes to the machines whose label is exactly its `instance`. Failing that, to
/// the one machine whose label has the same host (`luna:9633` is luna's when its label is
/// `luna:9100`); when two machines share that host it goes to neither.
#[must_use]
pub fn assign(fired: &[FiredAlert], machines: &BTreeMap<String, String>) -> Assigned {
    let mut unmatched = 0;
    let mut exact: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut hosts: HashMap<String, Vec<&str>> = HashMap::new();
    for (machine, label) in machines {
        exact.entry(label).or_default().push(machine);
        if let Some(h) = host(label) {
            hosts.entry(h).or_default().push(machine);
        }
    }
    let mut out: BTreeMap<String, Vec<Alert>> =
        machines.keys().map(|m| (m.clone(), Vec::new())).collect();
    for f in fired {
        let owners: &[&str] = match exact.get(f.instance.as_str()) {
            Some(m) => m,
            None => match host(&f.instance).and_then(|h| hosts.get(&h)) {
                Some(m) if m.len() == 1 => m,
                _ => &[],
            },
        };
        unmatched += usize::from(owners.is_empty());
        for machine in owners {
            if let Some(alerts) = out.get_mut(*machine) {
                alerts.push(f.alert.clone());
            }
        }
    }
    for alerts in out.values_mut() {
        alerts.sort();
    }
    Assigned {
        machines: out,
        unmatched,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fired(instance: &str, name: &str) -> FiredAlert {
        FiredAlert {
            instance: instance.to_owned(),
            alert: Alert::new(name, None, None).unwrap(),
        }
    }

    fn names<'a>(out: &'a BTreeMap<String, Vec<Alert>>, machine: &str) -> Vec<&'a str> {
        out[machine].iter().map(Alert::name).collect()
    }

    fn machines(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(m, l)| ((*m).to_owned(), (*l).to_owned()))
            .collect()
    }

    #[test]
    fn the_exact_label_wins_over_a_shared_host() {
        let m = machines(&[("a", "h:9100"), ("b", "h:9200")]);
        let out = assign(&[fired("h:9200", "X")], &m).machines;
        assert_eq!(names(&out, "a"), Vec::<&str>::new());
        assert_eq!(names(&out, "b"), ["X"]);
    }

    #[test]
    fn another_port_of_the_one_machine_on_a_host_is_its_alert() {
        let m = machines(&[("luna", "luna:9100"), ("sol", "sol:9100")]);
        let out = assign(&[fired("luna:9633", "Smart"), fired("sol", "Bare")], &m).machines;
        assert_eq!(names(&out, "luna"), ["Smart"]);
        assert_eq!(names(&out, "sol"), ["Bare"]);
    }

    #[test]
    fn an_ambiguous_host_is_nobodys() {
        let m = machines(&[("a", "h:9100"), ("b", "h:9200")]);
        let out = assign(&[fired("h:9633", "X"), fired("h", "Y")], &m).machines;
        assert!(out.values().all(Vec::is_empty), "{out:?}");
        assert_eq!(out.len(), 2, "every machine has an entry");
    }

    #[test]
    fn ipv6_labels_in_every_form() {
        let m = machines(&[("six", "[fd00::1]:9100"), ("bare", "fd00::2")]);
        let out = assign(
            &[
                fired("[fd00::1]:9633", "Port"),
                fired("fd00:0::1", "Spelled"),
                fired("[fd00::1]", "Bracketed"),
                fired("[fd00::2]:9100", "Other"),
            ],
            &m,
        )
        .machines;
        assert_eq!(names(&out, "six"), ["Bracketed", "Port", "Spelled"]);
        assert_eq!(names(&out, "bare"), ["Other"]);
        // The last group of a bare IPv6 is not a port.
        let out = assign(&[fired("fd00::2:9100", "No")], &m).machines;
        assert!(out.values().all(Vec::is_empty), "{out:?}");
    }

    #[test]
    fn a_label_without_a_port_matches_any_port() {
        let m = machines(&[("nas", "nas.lab")]);
        let out = assign(&[fired("nas.lab:9100", "Up")], &m).machines;
        assert_eq!(names(&out, "nas"), ["Up"]);
    }

    #[test]
    fn no_match_is_dropped() {
        let m = machines(&[("a", "a:9100")]);
        let out = assign(
            &[fired("b:9100", "X"), fired("", "Y"), fired(":9100", "Z")],
            &m,
        )
        .machines;
        assert!(out["a"].is_empty(), "{out:?}");
    }

    #[test]
    fn two_machines_configured_with_one_label_both_get_it() {
        let m = machines(&[("a", "h:9100"), ("b", "h:9100")]);
        let out = assign(&[fired("h:9100", "X")], &m).machines;
        assert_eq!(names(&out, "a"), ["X"]);
        assert_eq!(names(&out, "b"), ["X"]);
    }

    #[test]
    fn the_order_does_not_depend_on_the_answers() {
        let m = machines(&[("a", "a:9100")]);
        let one = [fired("a:9100", "B"), fired("a:9100", "A")];
        let two = [fired("a:9100", "A"), fired("a:9100", "B")];
        assert_eq!(assign(&one, &m), assign(&two, &m));
        assert_eq!(names(&assign(&one, &m).machines, "a"), ["A", "B"]);
    }

    #[test]
    fn alerts_no_machine_gets_are_counted() {
        let m = machines(&[("a", "h:9100"), ("b", "h:9200"), ("c", "c:9100")]);
        let got = assign(
            &[
                fired("h:9633", "Ambiguous"),
                fired("elsewhere:9100", "Outside"),
                fired("elsewhere:9100", "Outside"),
                fired("c:9100", "Mine"),
            ],
            &m,
        );
        assert_eq!(got.unmatched, 3);
        assert_eq!(assign(&[fired("h:9100", "X")], &m).unmatched, 0);
    }

    #[test]
    fn texts_are_sanitised_and_capped() {
        let a = Alert::new(
            "Disk\u{1b}[31m\u{202e}Full\n",
            Some("\u{7}"),
            Some(&"é".repeat(500)),
        )
        .unwrap();
        assert_eq!(a.name(), "DiskFull");
        assert_eq!(a.severity(), None);
        let summary = a.summary().unwrap();
        assert_eq!(summary.chars().count(), MAX_SUMMARY);
        assert!(summary.ends_with('…'));
        let long = Alert::new(&"n".repeat(500), Some(&"s".repeat(500)), None).unwrap();
        assert_eq!(long.name().chars().count(), MAX_NAME);
        assert_eq!(long.severity().unwrap().chars().count(), MAX_SEVERITY);
        assert_eq!(Alert::new("\u{1b}[0m", None, None), None);
    }

    #[test]
    fn deserialising_goes_through_the_constructor() {
        let a: Alert =
            serde_json::from_str(r#"{"name":"a\u001b[2Jb","severity":null,"summary":""}"#).unwrap();
        assert_eq!((a.name(), a.severity(), a.summary()), ("ab", None, None));
        assert!(serde_json::from_str::<Alert>(r#"{"name":"","severity":null}"#).is_err());
    }
}
