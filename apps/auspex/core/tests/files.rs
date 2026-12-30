//! The count of commits touching a machine's files in the core: when it is asked, one at a time,
//! what cancels it, and that it never holds the fleet unsettled.

mod support;

use auspex_core::effects::{
    ActionEnd, ActionResult, EvalAnswer, FilesRequest, PreflightAnswer, ShellEnd,
};
use auspex_core::{Config, Event, FilesConfig, FreezeConfig, SavedFreezes};
use auspex_domain::behind::{BehindUnknown, CommitsBehind};
use auspex_domain::files::FilesUnknown;
use auspex_domain::report::MachineReport;
use crux_core::Request;
use support::*;

const ID: &str = "0123456789abcdef0123456789abcdef01234567";
const MACHINES: [&str; 3] = ["luna", "sol", "terra"];

fn config(evaluate: bool) -> Config {
    Config {
        files: Some(FilesConfig { evaluate }),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        ..bare_config()
    }
}

/// The `HEAD` the counts of commits behind are answered with.
const HEAD: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn counts(behind: u64) -> CommitsBehind {
    CommitsBehind {
        behind,
        not_in_head: 0,
        dirty: false,
        head: HEAD.to_owned(),
    }
}

fn said(row: &MachineReport) -> (Option<u64>, Option<&str>) {
    (
        row.commits_touching_files,
        row.commits_touching_files_unknown.as_deref(),
    )
}

fn revision() -> String {
    format!("configuration_revision={ID}\n")
}

/// Three machines probed and evaluated; the counts of commits behind are out.
fn scanned(config: Config) -> Shell {
    let mut shell = Shell::new();
    shell.start_with(config, THREE);
    let sys = path('0', "nixos-system-a");
    let mut eval = shell.take_eval();
    for m in MACHINES {
        shell.eval_item(&mut eval, m, evaluated(m, &sys));
    }
    shell.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in MACHINES {
        shell.probe(m, observed(&sys, &revision()));
    }
    shell
}

/// [`scanned`] with every machine `behind` commits behind, so settled.
fn behind(config: Config, behind: u64) -> Shell {
    let mut shell = scanned(config);
    for m in MACHINES {
        shell.resolve_behind(m, Ok(counts(behind)));
    }
    shell
}

fn take(shell: &mut Shell) -> Request<FilesRequest> {
    assert_eq!(shell.files.len(), 1, "one at a time");
    shell.files.remove(0)
}

#[test]
fn asked_one_at_a_time_after_the_scan_has_settled() {
    let mut shell = scanned(config(true));
    shell.resolve_behind("luna", Ok(counts(12)));
    shell.resolve_behind("sol", Ok(counts(2)));
    assert!(shell.files.is_empty(), "the scan is not settled");
    assert_eq!(said(&shell.row("luna")), (None, None));
    shell.resolve_behind("terra", Ok(counts(1)));

    let mut first = take(&mut shell);
    let op = first.operation.clone();
    assert_eq!(
        (op.machine.as_str(), op.flake.as_str(), op.commit.id()),
        ("luna", "/fleet", ID)
    );
    assert!(op.evaluate);
    assert_eq!(op.head, HEAD, "the one the count was taken against");
    // Whatever happens meanwhile, no second one starts beside it.
    shell.send(Event::MoveDown(1));
    assert!(shell.files.is_empty(), "one at a time");
    // It holds nothing unsettled, and says it is being counted.
    let view = shell.view();
    assert!(view.refresh.settled && view.refresh.files_pending);
    let row = shell.row("luna");
    assert!(row.settled);
    assert_eq!(said(&row), (None, Some("still being counted")));
    assert_eq!(said(&shell.row("sol")), (None, None));

    shell.resolve(&mut first, Ok(4));
    assert_eq!(said(&shell.row("luna")), (Some(4), None));
    let mut second = take(&mut shell);
    assert_eq!(second.operation.machine, "sol");
    shell.resolve(&mut second, Err(FilesUnknown::Unnamed));
    assert_eq!(
        said(&shell.row("sol")),
        (None, Some("unknown, this nix does not name its files"))
    );
    let mut third = take(&mut shell);
    shell.resolve(&mut third, Ok(0));
    assert_eq!(said(&shell.row("terra")), (Some(0), None));
    assert!(shell.files.is_empty() && !shell.view().refresh.files_pending);
}

#[test]
fn only_a_machine_that_is_behind_and_evaluated() {
    let mut shell = Shell::new();
    shell.start_with(config(true), THREE);
    let sys = path('0', "nixos-system-a");
    let mut eval = shell.take_eval();
    shell.eval_item(&mut eval, "luna", eval_failed("luna", &["error: no"]));
    shell.eval_item(&mut eval, "sol", evaluated("sol", &sys));
    shell.eval_item(&mut eval, "terra", evaluated("terra", &sys));
    shell.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in MACHINES {
        shell.probe(m, observed(&sys, &revision()));
    }
    shell.resolve_behind("luna", Ok(counts(3)));
    shell.resolve_behind("sol", Ok(counts(0)));
    shell.resolve_behind("terra", Err(BehindUnknown::Shallow));
    assert!(shell.files.is_empty());
    assert_eq!(
        said(&shell.row("luna")),
        (
            None,
            Some("not counted: the configuration did not evaluate")
        )
    );
    assert_eq!(said(&shell.row("sol")), (None, None), "not behind");
    assert_eq!(said(&shell.row("terra")), (None, None), "not known behind");
}

#[test]
fn off_unless_configured() {
    let shell = behind(
        Config {
            files: None,
            ..config(true)
        },
        3,
    );
    assert!(shell.files.is_empty());
    assert_eq!(said(&shell.row("luna")), (None, None));
}

#[test]
fn a_headless_core_never_asks_for_an_evaluation() {
    let mut shell = behind(config(false), 3);
    for _ in MACHINES {
        let mut r = take(&mut shell);
        assert!(!r.operation.evaluate);
        shell.resolve(&mut r, Err(FilesUnknown::NotComputed));
    }
    let row = shell.row("terra");
    assert!(said(&row).1.unwrap().starts_with("not computed"), "{row:?}");
}

#[test]
fn a_refresh_cancels_it_and_its_late_answer_is_ignored() {
    let mut shell = behind(config(true), 3);
    let mut old = take(&mut shell);
    let id = old.operation.id;
    shell.send(Event::Refresh);
    assert!(shell.cancels.contains(&id), "{:?}", shell.cancels);
    assert!(shell.files.is_empty(), "not while the scan runs");
    shell.resolve(&mut old, Ok(9));
    let view = shell.view();
    assert!(!view.refresh.files_pending);
    assert!(view.report.machines.is_empty(), "the list is not back yet");
}

#[test]
fn an_action_cancels_it_and_it_is_asked_again_afterwards() {
    let mut shell = behind(config(true), 3);
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    // The question about act mode cancelled the first one; this is the one asked after it.
    shell.files.remove(0);
    let mut old = take(&mut shell);
    let id = old.operation.id;
    shell.send(Event::ShellSelected);
    assert!(shell.cancels.contains(&id), "{:?}", shell.cancels);
    assert!(shell.files.is_empty(), "nothing while ssh has the terminal");
    assert_eq!(said(&shell.row("luna")), (None, None));
    shell.resolve(&mut old, Ok(9));
    assert_eq!(said(&shell.row("luna")), (None, None), "late answer");
    let mut ssh = shell.shells.remove(0);
    shell.resolve(&mut ssh, ShellEnd::Exited { code: 0 });
    assert_eq!(take(&mut shell).operation.machine, "luna");
}

#[test]
fn a_question_cancels_it() {
    let mut shell = behind(config(true), 3);
    let id = take(&mut shell).operation.id;
    shell.send(Event::ToggleAct);
    assert!(shell.cancels.contains(&id), "{:?}", shell.cancels);
    assert!(shell.files.is_empty());
    shell.send(Event::ConfirmAnswer(false));
    assert_eq!(shell.files.len(), 1);
}

#[test]
fn a_quit_cancels_it_and_asks_nothing_more() {
    let mut shell = behind(config(true), 3);
    let id = take(&mut shell).operation.id;
    shell.send(Event::Quit);
    assert!(shell.cancels.contains(&id));
    assert!(shell.files.is_empty() && shell.view().quit);
}

/// The scan's deadline is not the listing's: it neither cancels it nor counts it as a timeout.
#[test]
fn the_global_deadline_leaves_it_running() {
    let mut shell = behind(config(true), 3);
    let mut request = take(&mut shell);
    let id = request.operation.id;
    let generation = shell.view().refresh.generation;
    shell.send(Event::DeadlinePassed { generation });
    assert!(!shell.cancels.contains(&id));
    let view = shell.view();
    assert!(view.refresh.settled && !view.refresh.timed_out);
    shell.resolve(&mut request, Ok(2));
    assert_eq!(said(&shell.row("luna")), (Some(2), None));
}

/// No count of files is above the count of commits it is a part of.
#[test]
fn a_count_above_the_commits_behind_is_not_shown() {
    let mut shell = behind(config(true), 3);
    let mut first = take(&mut shell);
    shell.resolve(&mut first, Ok(9));
    assert_eq!(
        said(&shell.row("luna")),
        (None, Some("the checkout changed; refresh"))
    );
    let mut second = take(&mut shell);
    shell.resolve(&mut second, Ok(3));
    assert_eq!(said(&shell.row("sol")), (Some(3), None), "all of them");
}

#[test]
fn a_headless_wait_that_ends_leaves_the_rest_not_computed() {
    let mut shell = behind(config(false), 3);
    let mut first = take(&mut shell);
    let id = first.operation.id;
    let generation = shell.view().refresh.generation;
    shell.send(Event::FilesDeadlinePassed { generation });
    assert!(shell.cancels.contains(&id));
    assert!(shell.files.is_empty() && !shell.view().refresh.files_pending);
    shell.resolve(&mut first, Ok(1));
    for m in MACHINES {
        let row = shell.row(m);
        assert!(said(&row).1.unwrap().starts_with("not computed"), "{row:?}");
    }
}

/// Three machines that each have an update pending, 3 commits behind, luna's files counted.
fn counted_and_pending(config: Config) -> Shell {
    let mut shell = Shell::new();
    shell.start_with(config, THREE);
    let (old, new) = (path('0', "nixos-system-a"), path('1', "nixos-system-b"));
    let mut eval = shell.take_eval();
    for m in MACHINES {
        shell.eval_item(&mut eval, m, evaluated(m, &new));
    }
    shell.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in MACHINES {
        shell.probe(m, observed(&old, &revision()));
    }
    for m in MACHINES {
        shell.resolve_behind(m, Ok(counts(3)));
    }
    // Luna's files are listed; sol's and terra's are still to be.
    let mut luna = take(&mut shell);
    shell.resolve(&mut luna, Ok(2));
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    shell
}

/// `u` on luna, its checks answered, and the `y`.
fn confirm_update(shell: &mut Shell) {
    shell.send(Event::UpdateSelected);
    let mut checks = shell.take_preflight();
    let answer: PreflightAnswer = clean_preflight();
    shell.resolve(&mut checks, answer);
    shell.send(Event::ConfirmAnswer(true));
}

/// Luna's row is read again, as after an update of it.
fn scan_luna_again(shell: &mut Shell) {
    let new = path('1', "nixos-system-b");
    shell.probe("luna", observed(&new, &revision()));
    if !shell.evals.is_empty() {
        let mut eval = shell.take_eval();
        shell.eval_item(&mut eval, "luna", evaluated("luna", &new));
        shell.resolve(&mut eval, EvalAnswer::Finished { error: None });
    }
    shell.resolve_behind("luna", Ok(counts(1)));
}

#[test]
fn nothing_is_listed_beside_a_running_update_and_its_machine_is_counted_again() {
    let mut shell = counted_and_pending(config(true));
    confirm_update(&mut shell);
    let mut action = shell.take_action();
    assert_eq!(live(&shell), Vec::<&str>::new());
    shell.resolve(
        &mut action,
        ActionEnd {
            result: ActionResult::Succeeded,
            exit_code: Some(0),
            summary: Vec::new(),
            explanation: None,
            preview: None,
            switch_lock: None,
        },
    );
    assert_eq!(
        said(&shell.row("luna")),
        (None, None),
        "the old count is gone"
    );
    assert_eq!(live(&shell), Vec::<&str>::new());
    shell.files.clear();
    scan_luna_again(&mut shell);
    assert_eq!(take(&mut shell).operation.machine, "luna");
}

#[test]
fn nothing_is_listed_while_the_freeze_file_is_read_again() {
    let mut shell = counted_and_pending(Config {
        freeze: FreezeConfig {
            declared: std::collections::BTreeSet::new(),
            saved: SavedFreezes::Known(std::collections::BTreeSet::new()),
        },
        ..config(true)
    });
    shell.hold_freeze_loads = true;
    confirm_update(&mut shell);
    assert_eq!(shell.loads.len(), 1, "the file is being read");
    assert_eq!(live(&shell), Vec::<&str>::new());
}

/// The listings asked for and not cancelled.
fn live(shell: &Shell) -> Vec<&str> {
    shell
        .files
        .iter()
        .filter(|r| !shell.cancels.contains(&r.operation.id))
        .map(|r| r.operation.machine.as_str())
        .collect()
}
