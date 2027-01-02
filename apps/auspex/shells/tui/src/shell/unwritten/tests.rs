//! The lines, over entries made by hand: no log and no waiting.

use super::*;

const OK: Option<LoggedResult> = Some(LoggedResult::Succeeded);
const LATE: &str = "(the log did not answer in time)";

fn entry(kind: LoggedKind, machine: &str, stage: Stage, result: Option<LoggedResult>) -> Entry {
    Entry {
        kind,
        machine: machine.to_owned(),
        stage,
        result,
        why: None,
    }
}

fn said_of(entries: Vec<Entry>, hooked: bool) -> Vec<String> {
    lines(&(0..).zip(entries).collect(), hooked)
}

#[test]
fn a_deploy_note_says_nothing_beside_its_own_unwritten_row() {
    let row = entry(LoggedKind::Deploy, "luna", Stage::NoRow, OK);
    let note = entry(LoggedKind::Deploy, "luna", Stage::Made { row: 0 }, None);

    assert_eq!(
        said_of(vec![row, note], false),
        [format!(
            "action log: the update of luna (succeeded) may be missing from the history {LATE}"
        )]
    );
}

#[test]
fn a_machine_is_named_once_in_a_line() {
    let row = || entry(LoggedKind::Freeze, "luna", Stage::NoRow, OK);

    assert_eq!(
        said_of(vec![row(), row()], false),
        [format!(
            "action log: the freezes of luna (succeeded) may be missing from the history {LATE}"
        )]
    );
}

#[test]
fn each_result_has_a_line_of_its_own() {
    let row = |machine, result| entry(LoggedKind::Reboot, machine, Stage::NoRow, Some(result));

    assert_eq!(
        said_of(
            vec![
                row("luna", LoggedResult::Succeeded),
                row("sol", LoggedResult::Failed),
            ],
            false
        ),
        [
            format!(
                "action log: the reboot of luna (succeeded) may be missing from the history {LATE}"
            ),
            format!(
                "action log: the reboot of sol (failed) may be missing from the history {LATE}"
            ),
        ]
    );
}

#[test]
fn each_kind_of_action_has_a_line_of_its_own() {
    let row = |kind, machine| entry(kind, machine, Stage::NoRow, OK);

    assert_eq!(
        said_of(
            vec![
                row(LoggedKind::Reboot, "luna"),
                row(LoggedKind::Build, "sol"),
            ],
            false
        ),
        [
            format!(
                "action log: the reboot of luna (succeeded) may be missing from the history {LATE}"
            ),
            format!(
                "action log: the build of sol (succeeded) may be missing from the history {LATE}"
            ),
        ]
    );
}

#[test]
fn the_reason_is_what_was_waited_for() {
    let open = |result| entry(LoggedKind::Reboot, "luna", Stage::Open, result);
    let made = entry(LoggedKind::Deploy, "sol", Stage::Made { row: 9 }, None);
    let size = entry(LoggedKind::Deploy, "sol", Stage::Size, None);
    let details = "action log: the reboot of luna may stay in the history as \"interrupted\" \
                   without its details";

    assert_eq!(
        said_of(vec![open(None)], false),
        [
            "action log: the reboot of luna may show as \"interrupted\" in the history (the \
             action had not ended when auspex left)"
        ]
    );
    assert_eq!(
        said_of(vec![open(Some(LoggedResult::Interrupted))], false),
        [format!("{details} {LATE}")]
    );
    // Closed by the hook, which notes no result.
    assert_eq!(
        said_of(vec![open(None)], true),
        [format!("{details} {LATE}")]
    );
    assert_eq!(
        said_of(vec![made, size], true),
        [
            "action log: the history may lack what the update of sol made (auspex left before it \
             was written)",
            "action log: the history may lack the size of what the update of sol made (auspex \
             left before it was written)",
        ]
    );
}

#[test]
fn what_was_said_is_forgotten() {
    let unwritten = Unwritten::default();
    unwritten.add(0, LoggedKind::Build, "luna", Stage::NoRow);

    assert_eq!(unwritten.take_lines().len(), 1);
    assert_eq!(unwritten.take_lines(), Vec::<String>::new());
}

#[test]
fn a_busy_log_is_said_shortly() {
    assert_eq!(reason("written", &Error::Timeout), "the log was busy");
}
