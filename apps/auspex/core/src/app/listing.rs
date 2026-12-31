//! `:filter` and `:group`: what the list shows. Display only.
//!
//! # The cursor
//!
//! `view.selected` is always a machine that is shown, or `None`. Everything that acts on "the
//! selected machine" reads it, so none of it can reach a hidden one. When the filter leaves
//! nothing, the name waits in `view.anchor`.

use auspex_domain::listing::{ListRow, arrange, check_known, machines_of, nearest, parse_filter};
use auspex_domain::report::MachineReport;
use auspex_domain::status::Badge;
use auspex_domain::text::sanitize_line;

use super::Model;
use crate::view::ListView;

fn tags(model: &Model) -> Vec<&[String]> {
    model
        .rows
        .iter()
        .map(|r| r.machine.tags.as_slice())
        .collect()
}

fn rows(model: &Model) -> Vec<ListRow> {
    arrange(&tags(model), &model.view.filter, &model.view.group)
}

/// The shown machines' names, as listed.
pub(super) fn shown_names(model: &Model) -> Vec<String> {
    machines_of(&rows(model))
        .into_iter()
        .map(|i| model.rows[i].machine.name.clone())
        .collect()
}

/// The filter is on and hides `name`.
pub(super) fn hides(model: &Model, name: &str) -> bool {
    let list = ListView {
        rows: rows(model),
        filter: model.view.filter.clone(),
        hidden_trouble: 0,
    };
    list.hides(&model.names(), name)
}

/// The shown machines whose names match the search, as indices into the report.
pub(super) fn matches(model: &Model, all: &[&str]) -> Vec<usize> {
    let shown = shown_names(model);
    let shown: Vec<&str> = shown.iter().map(String::as_str).collect();
    model
        .view
        .matches(&shown)
        .into_iter()
        .filter_map(|i| all.iter().position(|n| *n == shown[i]))
        .collect()
}

/// Puts the cursor on a shown machine after the list or the filter changed: the same one if it
/// is shown, else the nearest one that is. A list with no rows yet changes nothing.
pub(super) fn settle(model: &mut Model) {
    if model.rows.is_empty() {
        return;
    }
    let names: Vec<String> = model.rows.iter().map(|r| r.machine.name.clone()).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let anchor = model.view.anchor.take();
    model.view.selected = model.view.selected.take().or(anchor);
    // The row that took a removed machine's place.
    model.view.reanchor(&names);
    let Some(from) = model.view.index(&names) else {
        return;
    };
    let all = machines_of(&arrange(&tags(model), &[], &model.view.group));
    let shown = machines_of(&rows(model));
    match nearest(&all, &shown, from) {
        Some(to) => model.view.selected = Some(names[to].to_owned()),
        None => model.view.anchor = model.view.selected.take(),
    }
}

/// `:filter`, `/tag=…`.
pub(super) fn set_filter(model: &mut Model, words: &[String]) {
    let asked = parse_filter(words).and_then(|asked| known(model, asked));
    match asked {
        Ok(filter) => {
            model.view.filter = filter;
            settle(model);
        }
        Err(why) => model.view.notice = Some(why),
    }
}

/// `:group`.
pub(super) fn set_group(model: &mut Model, words: Vec<String>) {
    let mut asked: Vec<String> = Vec::new();
    for word in words {
        let word = sanitize_line(&word);
        if !asked.contains(&word) {
            asked.push(word);
        }
    }
    match known(model, asked) {
        Ok(group) => model.view.group = group,
        Err(why) => model.view.notice = Some(why),
    }
}

fn known(model: &Model, asked: Vec<String>) -> Result<Vec<String>, String> {
    if !asked.is_empty() && model.rows.is_empty() {
        return Err("no machines are listed yet, so no tags are known".to_owned());
    }
    check_known(&asked, &tags(model))?;
    Ok(asked)
}

/// The list as a shell draws it. `machines` is the report's, in the order of the rows.
pub(super) fn view(model: &Model, machines: &[MachineReport]) -> ListView {
    let rows = rows(model);
    let shown = machines_of(&rows);
    let hidden_trouble = machines
        .iter()
        .enumerate()
        .filter(|(i, m)| {
            !shown.contains(i)
                && m.badges
                    .iter()
                    .any(|b| matches!(b, Badge::FailedUnits | Badge::Unreachable))
        })
        .count();
    ListView {
        rows,
        filter: model.view.filter.clone(),
        hidden_trouble,
    }
}
