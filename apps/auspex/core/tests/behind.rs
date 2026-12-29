//! The count of commits behind in the core: when it is asked, what answers without asking, what
//! its answer does to the report, and that it never changes a machine's status.

mod support;

use auspex_core::effects::EvalAnswer;
use auspex_core::{BEHIND_TIMED_OUT, Event};
use auspex_domain::behind::{BehindUnknown, CommitsBehind};
use auspex_domain::report::MachineReport;
use auspex_domain::status::Badge;
use support::*;

const ID: &str = "0123456789abcdef0123456789abcdef01234567";

fn revision(revision: &str) -> String {
    format!("configuration_revision={revision}\n")
}

const fn counts(behind: u64) -> CommitsBehind {
    CommitsBehind {
        behind,
        not_in_head: 0,
        dirty: false,
        head: String::new(),
    }
}

fn said(row: &MachineReport) -> (Option<u64>, Option<&str>) {
    (
        row.commits_behind.as_ref().map(|c| c.behind),
        row.commits_behind_unknown.as_deref(),
    )
}

/// Three machines listed and evaluated, in sync; no probe yet.
fn started() -> (Shell, String) {
    let mut shell = Shell::new();
    shell.start_with(bare_config(), THREE);
    let sys = path('0', "nixos-system-a");
    let mut eval = shell.take_eval();
    for m in ["luna", "sol", "terra"] {
        shell.eval_item(&mut eval, m, evaluated(m, &sys));
    }
    shell.resolve(&mut eval, EvalAnswer::Finished { error: None });
    (shell, sys)
}

#[test]
fn asked_once_as_each_probe_lands() {
    let (mut shell, sys) = started();
    assert!(shell.behinds.is_empty());
    shell.probe("luna", observed(&sys, &revision(&format!("{ID}-dirty"))));
    assert_eq!(shell.behinds.len(), 1);
    let op = &shell.behinds[0].operation;
    assert_eq!((op.machine.as_str(), op.flake.as_str()), ("luna", "/fleet"));
    assert_eq!((op.commit.id(), op.commit.dirty()), (ID, true));
    // While it is out the row says so and is not settled.
    let row = shell.row("luna");
    assert_eq!(said(&row), (None, Some("still being checked")));
    assert!(!row.settled);
    shell.probe("sol", observed(&sys, &revision(ID)));
    shell.probe("terra", observed(&sys, &revision(ID)));
    assert_eq!(shell.behinds.len(), 3, "once per machine");
    assert!(!shell.view().refresh.settled, "the fleet waits for them");

    for mut request in std::mem::take(&mut shell.behinds) {
        shell.resolve(&mut request, Ok(counts(4)));
    }
    let row = shell.row("luna");
    assert_eq!(said(&row), (Some(4), None));
    assert!(row.settled);
    assert!(shell.view().refresh.settled);
    assert!(shell.behinds.is_empty());
}

#[test]
fn an_evaluation_landing_after_the_probe_asks_nothing_more() {
    let mut shell = Shell::new();
    shell.start_with(bare_config(), THREE);
    let sys = path('0', "nixos-system-a");
    shell.probe("luna", observed(&sys, &revision(ID)));
    assert_eq!(shell.behinds.len(), 1);
    let mut eval = shell.take_eval();
    shell.eval_item(&mut eval, "luna", evaluated("luna", &sys));
    assert_eq!(shell.behinds.len(), 1, "once per machine");
}

#[test]
fn no_revision_and_text_that_is_not_a_commit_are_never_passed_on() {
    let (mut shell, sys) = started();
    shell.probe("luna", observed(&sys, ""));
    shell.probe("sol", observed(&sys, &revision("--upload-pack=touch")));
    shell.probe("terra", unreachable("no route"));
    assert!(shell.behinds.is_empty());
    assert_eq!(
        said(&shell.row("luna")),
        (
            None,
            Some("no revision set: import auspex's configurationRevision module")
        )
    );
    assert_eq!(
        said(&shell.row("sol")),
        (None, Some("the deployed revision is not a commit id"))
    );
    // Not observed: there is no revision to be behind, and the status says why.
    assert_eq!(said(&shell.row("terra")), (None, None));
    assert!(shell.view().refresh.settled);
}

#[test]
fn a_machine_with_no_system_installed_is_not_asked_about() {
    let (mut shell, _) = started();
    shell.probe("luna", observed("", ""));
    assert!(shell.behinds.is_empty());
    assert_eq!(said(&shell.row("luna")), (None, None));
}

#[test]
fn a_failure_changes_neither_status_nor_badges_nor_reason() {
    let (mut shell, sys) = started();
    shell.probe("luna", observed(&sys, &revision(ID)));
    let before = shell.row("luna");
    shell.resolve_behind("luna", Err(BehindUnknown::Git("git broke".to_owned())));
    let after = shell.row("luna");
    assert_eq!(said(&after), (None, Some("git broke")));
    assert_eq!(
        (after.status, &after.badges, &after.reason),
        (before.status, &before.badges, &before.reason)
    );
    assert_eq!(after.status, Badge::InSync);
}

#[test]
fn an_answer_from_before_a_refresh_is_ignored_and_the_request_cancelled() {
    let (mut shell, sys) = started();
    shell.probe("luna", observed(&sys, &revision(ID)));
    let mut old = shell.behinds.remove(0);
    let id = old.operation.id;
    shell.send(Event::Refresh);
    assert!(shell.cancels.contains(&id), "{:?}", shell.cancels);
    let mut list = shell.take_inventory();
    shell.resolve(&mut list, Ok(inventory(THREE)));
    shell.probe("luna", observed(&sys, &revision(ID)));
    shell.resolve(&mut old, Ok(counts(9)));
    assert_eq!(
        said(&shell.row("luna")),
        (None, Some("still being checked"))
    );
}

#[test]
fn the_deadline_cancels_it_and_the_fleet_settles() {
    let (mut shell, sys) = started();
    for m in ["luna", "sol", "terra"] {
        shell.probe(m, observed(&sys, &revision(ID)));
    }
    let generation = shell.view().refresh.generation;
    let ids: Vec<_> = shell.behinds.iter().map(|r| r.operation.id).collect();
    shell.send(Event::DeadlinePassed { generation });
    for id in ids {
        assert!(shell.cancels.contains(&id));
    }
    // Only counts were out: they are unknown, and the scan is not a timed-out one.
    let view = shell.view();
    assert!(view.refresh.settled && !view.refresh.timed_out);
    let row = shell.row("luna");
    assert_eq!(said(&row), (None, Some(BEHIND_TIMED_OUT)));
    assert!(row.settled);
    let mut late = shell.behinds.remove(0);
    shell.resolve(&mut late, Ok(counts(9)));
    assert_eq!(said(&shell.row("luna")), (None, Some(BEHIND_TIMED_OUT)));
}

#[test]
fn a_probe_still_out_beside_a_count_is_a_timed_out_scan() {
    let (mut shell, sys) = started();
    shell.probe("luna", observed(&sys, &revision(ID)));
    let generation = shell.view().refresh.generation;
    shell.send(Event::DeadlinePassed { generation });
    assert!(shell.view().refresh.timed_out);
}
