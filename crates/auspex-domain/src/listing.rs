//! Which machines the list shows and in what order: `:filter tag=…` and `:group …`.
//!
//! Display only. Nothing here decides what is updated, scanned, printed or stored. Tags come
//! from the fleet, so they are cleaned for the terminal before they are compared or shown.

use std::collections::BTreeSet;

use crate::text::sanitize_line;

/// How the refusal of an unknown tag begins: a shell shows that one whole, on as many lines as
/// it takes.
pub const NO_TAG: &str = "no tag ";

/// The heading of the machines that have none of the grouping tags.
pub const OTHER: &str = "other";

/// One line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListRow {
    /// A group's title. No machine: the cursor, counts and `gg` pass over it.
    Heading(String),
    /// The machine at this index of the caller's list.
    Machine(usize),
}

/// The words of `:filter` (or of `/tag=…`) as tag names; no word clears the filter.
///
/// # Errors
///
/// A word that is not `tag=<name>`.
pub fn parse_filter(words: &[String]) -> Result<Vec<String>, String> {
    let mut tags = Vec::new();
    for word in words {
        let word = sanitize_line(word);
        match word.strip_prefix("tag=") {
            Some(tag) if !tag.is_empty() => {
                if !tags.iter().any(|t| t == tag) {
                    tags.push(tag.to_owned());
                }
            }
            _ => return Err(format!("not a filter: {word} (use tag=<name>)")),
        }
    }
    Ok(tags)
}

/// Refuses the first of `asked` that no machine has, naming the tags there are.
///
/// `all`, `nixos` and `darwin` are accepted when a machine has them, and left out of the names
/// offered, as the detail panel leaves them out.
///
/// # Errors
///
/// A tag no machine has.
pub fn check_known(asked: &[String], machines: &[&[String]]) -> Result<(), String> {
    let known: BTreeSet<String> = machines
        .iter()
        .flat_map(|tags| tags.iter())
        .map(|t| sanitize_line(t))
        .filter(|t| !t.is_empty())
        .collect();
    let Some(unknown) = asked.iter().find(|t| !known.contains(*t)) else {
        return Ok(());
    };
    let offered: Vec<&str> = known
        .iter()
        .map(String::as_str)
        .filter(|t| !matches!(*t, "all" | "nixos" | "darwin"))
        .collect();
    Err(if offered.is_empty() {
        format!("{NO_TAG}{unknown}: the fleet has no tags")
    } else {
        format!("{NO_TAG}{unknown}; tags: {}", offered.join(", "))
    })
}

fn has(tags: &[String], tag: &str) -> bool {
    tags.iter().any(|t| sanitize_line(t) == tag)
}

/// The list's lines for machines with these tags.
///
/// Those that have every tag of `filter`, under the headings of `group`, in its order. A
/// machine is listed once, under the first of `group` it has, the rest under [`OTHER`]; a
/// heading with nothing under it is left out. Within a group the caller's order is kept.
#[must_use]
pub fn arrange(machines: &[&[String]], filter: &[String], group: &[String]) -> Vec<ListRow> {
    let shown: Vec<usize> = (0..machines.len())
        .filter(|&i| filter.iter().all(|t| has(machines[i], t)))
        .collect();
    if group.is_empty() {
        return shown.into_iter().map(ListRow::Machine).collect();
    }
    // A grouping by a real tag `other` takes the rest under that heading too.
    let rest = group.iter().position(|t| t == OTHER).unwrap_or(group.len());
    let place = |i: usize| {
        group
            .iter()
            .position(|t| has(machines[i], t))
            .unwrap_or(rest)
    };
    let mut rows = Vec::new();
    for (at, title) in group.iter().map(String::as_str).chain([OTHER]).enumerate() {
        let mut members = shown.iter().filter(|&&i| place(i) == at).peekable();
        if members.peek().is_some() {
            rows.push(ListRow::Heading(title.to_owned()));
            rows.extend(members.map(|&i| ListRow::Machine(i)));
        }
    }
    rows
}

/// The machines of `rows`, in the order they are listed.
#[must_use]
pub fn machines_of(rows: &[ListRow]) -> Vec<usize> {
    rows.iter()
        .filter_map(|r| match r {
            ListRow::Machine(i) => Some(*i),
            ListRow::Heading(_) => None,
        })
        .collect()
}

/// The machine of `shown` nearest to `from` in `all` (the list with nothing hidden); of two
/// as near, the one below. `None` when nothing is shown.
#[must_use]
pub fn nearest(all: &[usize], shown: &[usize], from: usize) -> Option<usize> {
    let at = |m: usize| all.iter().position(|&x| x == m);
    let origin = at(from)?;
    shown
        .iter()
        .copied()
        .filter_map(|m| at(m).map(|p| (p.abs_diff(origin), p < origin, m)))
        .min()
        .map(|(_, _, m)| m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn fleet() -> Vec<Vec<String>> {
        vec![
            s(&["base"]),
            s(&["k8s", "k8s-server"]),
            s(&["k8s", "k8s-master", "k8s-server"]),
            s(&["base", "k8s"]),
            s(&[]),
        ]
    }

    fn arranged(filter: &[&str], group: &[&str]) -> Vec<ListRow> {
        let fleet = fleet();
        let tags: Vec<&[String]> = fleet.iter().map(Vec::as_slice).collect();
        arrange(&tags, &s(filter), &s(group))
    }

    fn h(t: &str) -> ListRow {
        ListRow::Heading(t.to_owned())
    }

    use ListRow::Machine as M;

    #[test]
    fn a_filter_wants_every_tag() {
        assert_eq!(arranged(&["k8s"], &[]), [M(1), M(2), M(3)]);
        assert_eq!(arranged(&["k8s", "base"], &[]), [M(3)]);
        assert_eq!(arranged(&[], &[]), [M(0), M(1), M(2), M(3), M(4)]);
        assert_eq!(arranged(&["base", "k8s-server"], &[]), []);
    }

    #[test]
    fn a_group_lists_each_machine_once_under_the_first_heading_it_has() {
        assert_eq!(
            arranged(&[], &["k8s-master", "k8s-server"]),
            [
                h("k8s-master"),
                M(2),
                h("k8s-server"),
                M(1),
                h(OTHER),
                M(0),
                M(3),
                M(4)
            ]
        );
    }

    #[test]
    fn filter_and_group_together_leave_out_empty_headings() {
        assert_eq!(
            arranged(&["k8s"], &["k8s-master", "k8s-server"]),
            [h("k8s-master"), M(2), h("k8s-server"), M(1), h(OTHER), M(3)]
        );
        assert_eq!(
            arranged(&["k8s-master"], &["k8s-server", "k8s-master"]),
            [h("k8s-server"), M(2)]
        );
    }

    #[test]
    fn a_tag_named_other_shares_the_heading_of_the_rest() {
        let machines = [s(&["other"]), s(&["base"]), s(&[])];
        let tags: Vec<&[String]> = machines.iter().map(Vec::as_slice).collect();
        assert_eq!(
            arrange(&tags, &[], &s(&["other", "base"])),
            [h(OTHER), M(0), M(2), h("base"), M(1)]
        );
    }

    #[test]
    fn filter_words_are_tags() {
        assert_eq!(parse_filter(&[]), Ok(vec![]));
        assert_eq!(
            parse_filter(&s(&["tag=k8s", "tag=base", "tag=k8s"])),
            Ok(s(&["k8s", "base"]))
        );
        assert!(parse_filter(&s(&["k8s"])).is_err());
        assert!(parse_filter(&s(&["tag="])).is_err());
        assert!(parse_filter(&s(&["tag=k8s", "luna"])).is_err());
    }

    #[test]
    fn an_unknown_tag_is_refused_with_the_tags_there_are() {
        let machines = [s(&["all", "nixos", "k8s"]), s(&["base\u{1b}[2J"])];
        let tags: Vec<&[String]> = machines.iter().map(Vec::as_slice).collect();
        assert_eq!(check_known(&s(&["k8s", "base", "all"]), &tags), Ok(()));
        assert_eq!(
            check_known(&s(&["k8s", "gaming"]), &tags),
            Err("no tag gaming; tags: base, k8s".to_owned())
        );
    }

    #[test]
    fn a_tag_from_the_fleet_is_cleaned_before_it_is_compared() {
        let machines = [s(&["k8s\u{202e}"])];
        let tags: Vec<&[String]> = machines.iter().map(Vec::as_slice).collect();
        assert_eq!(arrange(&tags, &s(&["k8s"]), &[]), [M(0)]);
    }

    #[test]
    fn the_nearest_shown_machine_is_the_one_below_on_a_tie() {
        let all = [0, 1, 2, 3, 4];
        assert_eq!(nearest(&all, &[0, 4], 1), Some(0));
        assert_eq!(nearest(&all, &[1, 3], 2), Some(3));
        assert_eq!(nearest(&all, &[0, 3], 2), Some(3));
        assert_eq!(nearest(&all, &[2], 2), Some(2));
        assert_eq!(nearest(&all, &[], 2), None);
        // "Near" is as listed, not by index.
        assert_eq!(nearest(&[4, 0, 1, 2, 3], &[0, 3], 4), Some(0));
    }
}
