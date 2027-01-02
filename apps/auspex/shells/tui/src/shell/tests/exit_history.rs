//! What an exit says about the action log (AUS-62): one test for each way a write can be left,
//! and each way out. The logs that block are real ones, held by another connection.

use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

use super::*;

const MISSING: &str = "may be missing from the history (the log did not answer in time)";

fn reboot_row(machine: &str) -> NewAction {
    NewAction {
        kind: LoggedKind::Reboot,
        machine: machine.to_owned(),
        fleet_commit: None,
        fleet_dirty: None,
    }
}

const fn ended(result: LoggedResult) -> Outcome {
    Outcome {
        result,
        exit_code: None,
        detail: None,
    }
}

/// A row for `machine` whose action has succeeded.
fn succeeded(shell: &Arc<Shell>, machine: &str) {
    let _ = shell
        .log_row(reboot_row(machine), None)
        .send(ended(LoggedResult::Succeeded));
}

async fn made_log(params: &OpenParams) {
    ActionLog::open(params.clone()).await.unwrap().close().await;
}

/// Another connection holds the log's write lock until the sender is used or dropped.
fn hold(params: &OpenParams) -> (Sender<()>, JoinHandle<()>) {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (held, is_held) = std::sync::mpsc::channel::<()>();
    let path = params.path.clone();
    let holder = std::thread::spawn(move || {
        let c = rusqlite::Connection::open(path).unwrap();
        c.busy_timeout(Duration::from_secs(300)).unwrap();
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        held.send(()).unwrap();
        let _ = wait.recv();
        c.execute_batch("ROLLBACK").unwrap();
    });
    is_held.recv().unwrap();
    (release, holder)
}

fn let_go((release, holder): (Sender<()>, JoinHandle<()>)) {
    let _ = release.send(());
    holder.join().unwrap();
}

/// Every `on` statement of the log fails as on a full disk.
fn fill_the_disk(params: &OpenParams, on: &str) {
    rusqlite::Connection::open(&params.path)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER disk_full BEFORE {on} ON actions \
             BEGIN SELECT RAISE(FAIL, 'database or disk is full'); END;"
        ))
        .unwrap();
}

/// A shell with the product's wait for the log, over a log that is made.
async fn product_wait(dir: &std::path::Path) -> (Arc<Shell>, OpenParams) {
    let (shell, params) = logged_shell(dir);
    shell.set_log_grace(REAP_GRACE);
    made_log(&params).await;
    (shell, params)
}

async fn until(what: &str, ready: impl Fn() -> bool) {
    let wait = async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(300), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_that_was_never_started_is_said_with_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    let held = hold(&params);

    succeeded(&shell, "lu\u{1b}[31mna");
    shell.shutdown().await;

    assert_eq!(
        shell.exit_report(),
        [format!(
            "action log: the reboot of luna (succeeded) {MISSING}"
        )]
    );
    let_go(held);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_row_whose_result_is_not_written_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    let row = shell.log_row(reboot_row("luna"), None);
    until("the row", || shell.unwritten.open_rows() == 1).await;
    let held = hold(&params);

    let _ = row.send(ended(LoggedResult::TimedOut));
    shell.shutdown().await;

    assert_eq!(
        shell.exit_report(),
        [
            "action log: the reboot of luna may show as \"interrupted\" in the history, its \
             result (timed out) was not written (the log did not answer in time)"
        ]
    );
    let_go(held);
}

/// The quit itself closes a held row, and that write fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_that_fails_to_be_written_during_the_quit_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    fill_the_disk(&params, "UPDATE");
    shell.open_row(1, "luna", None);
    until("the row", || shell.unwritten.open_rows() == 1).await;

    shell.shutdown().await;

    let report = shell.exit_report();
    assert_eq!(report.len(), 1, "{report:?}");
    assert!(
        report[0].starts_with(
            "action log: the update of luna may stay in the history as \"interrupted\" without \
             its details (the log could not be written: "
        ) && report[0].contains("disk is full"),
        "{report:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_that_fails_to_start_during_the_quit_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    fill_the_disk(&params, "INSERT");
    shell.send(Event::Terminate);

    succeeded(&shell, "luna");
    shell.shutdown().await;

    let report = shell.exit_report();
    assert_eq!(report.len(), 1, "{report:?}");
    assert!(
        report[0].starts_with(
            "action log: the reboot of luna (succeeded) may be missing from the history \
             (the log could not be written: "
        ),
        "{report:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_that_was_warned_about_while_running_is_not_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    fill_the_disk(&params, "INSERT");
    succeeded(&shell, "luna");
    until("the warning", || shell.warning().is_some()).await;

    shell.shutdown().await;

    assert_eq!(shell.exit_report(), Vec::<String>::new());
}

/// On one thread, so that no task runs between a row's spawn and the look at what is noted.
#[tokio::test]
async fn a_log_that_could_not_be_opened_and_was_warned_about_is_not_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = logged_shell(dir.path());
    made_log(&params).await;
    std::fs::write(&params.path, "not a database, at all").unwrap();
    succeeded(&shell, "luna");
    until("the warning", || shell.warning().is_some()).await;

    succeeded(&shell, "sol");
    // Before its task has run: the hook's way out reads what is noted at once.
    assert_eq!(shell.unwritten.take_lines(), Vec::<String>::new());
    shell.shutdown().await;

    assert_eq!(shell.exit_report(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_log_that_cannot_be_opened_during_the_quit_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = logged_shell(dir.path());
    made_log(&params).await;
    std::fs::write(&params.path, "not a database, at all").unwrap();
    shell.send(Event::Terminate);

    succeeded(&shell, "luna");
    shell.shutdown().await;

    let report = shell.exit_report();
    assert_eq!(report.len(), 1, "{report:?}");
    assert!(
        report[0].contains("the reboot of luna (succeeded)")
            && report[0].contains("the log could not be opened: "),
        "{report:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_that_wrote_every_row_says_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, _) = logged_shell(dir.path());
    succeeded(&shell, "luna");
    shell.open_row(1, "sol", Some("drained"));

    shell.shutdown().await;

    assert_eq!(shell.exit_report(), Vec::<String>::new());
}

#[tokio::test]
async fn with_the_log_off_nothing_is_noted() {
    let shell = bare_shell();
    succeeded(&shell, "luna");
    // Before its task has run: the hook's way out reads what is noted at once.
    assert_eq!(shell.unwritten.take_lines(), Vec::<String>::new());
    shell.shutdown().await;
    assert_eq!(shell.exit_report(), Vec::<String>::new());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_cordoned_nodes_come_first() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    let held = hold(&params);
    shell.cordons().register(
        "luna",
        "/nonexistent-auspex-test/kubectl".into(),
        "/nonexistent-auspex-test/kubeconfig".into(),
        None,
    );
    succeeded(&shell, "sol");

    shell.shutdown().await;

    let report = shell.exit_report();
    assert_eq!(report.len(), 2, "{report:?}");
    assert!(report[0].contains("uncordon"), "{report:?}");
    assert!(report[1].starts_with("action log: "), "{report:?}");
    let_go(held);
}

/// On tokio's paused clock: saying it adds no wait.
#[tokio::test(start_paused = true)]
async fn saying_it_does_not_make_the_quit_slower() {
    let shell = bare_shell();
    shell.set_action_log(OpenParams::new(
        "/nonexistent-auspex-test/log.sqlite".into(),
        Identity::current("test"),
        "/nonexistent-auspex-test-fleet".into(),
    ));
    shell.note_write(LoggedKind::Build, "luna", Stage::NoRow);
    shell.spawn_log_task(tokio::time::sleep(REAP_GRACE * 1000));

    let began = tokio::time::Instant::now();
    shell.shutdown().await;

    let took = began.elapsed();
    assert!(
        took >= REAP_GRACE && took < REAP_GRACE + Duration::from_secs(1),
        "{took:?}"
    );
    assert_eq!(
        shell.exit_report(),
        [format!("action log: the build of luna {MISSING}")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn many_machines_are_one_short_line() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    let held = hold(&params);
    for n in 0..50 {
        succeeded(&shell, &format!("m{n:02}"));
    }

    shell.shutdown().await;

    assert_eq!(
        shell.exit_report(),
        [format!(
            "action log: the reboots of m00, m01, m02, m03, m04, m05, m06, m07 and 42 more \
             (succeeded) {MISSING}"
        )]
    );
    let_go(held);
}

/// A signal ends in `terminate`, a second one cuts its first wait: both say it.
#[tokio::test(flavor = "multi_thread")]
async fn a_signal_and_a_second_signal_say_it() {
    for second in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (shell, params) = product_wait(dir.path()).await;
        let held = hold(&params);
        succeeded(&shell, "luna");

        if second {
            shell.terminate_with(std::future::ready(())).await;
        } else {
            shell.terminate().await;
        }

        assert_eq!(
            shell.exit_report(),
            [format!(
                "action log: the reboot of luna (succeeded) {MISSING}"
            )],
            "second signal: {second}"
        );
        let_go(held);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loop_panic_returns_what_may_be_missing() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    shell.set_log_grace(Duration::from_millis(200));
    let held = hold(&params);
    succeeded(&shell, "luna");

    assert_eq!(
        shell.record_left(&[]),
        [format!(
            "action log: the reboot of luna (succeeded) {MISSING}"
        )]
    );
    let_go(held);
}

/// With a row held by the shell: the hook sends to it without the record's lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_loop_panic_that_holds_the_record_does_not_hang() {
    let shell = bare_shell();
    shell.set_log_grace(Duration::from_millis(200));
    shell.open_row(1, "luna", None);
    let record = shell.unwritten.hold();

    // On a thread of its own, so that a hang fails the test instead of stopping it.
    let (said, lines) = std::sync::mpsc::channel();
    let hook = Arc::clone(&shell);
    std::thread::spawn(move || said.send(hook.record_left(&[])));
    let lines = lines.recv_timeout(Duration::from_secs(30));

    drop(record);
    let lines = lines.expect("the hook returns");
    assert_eq!(
        lines,
        ["action log: the history may miss entries (which ones could not be read)"]
    );
}

/// A deploy's row finished and `record_deployed` under way with `nix` as the fake.
#[cfg(unix)]
async fn deployed(
    dir: &std::path::Path,
    nix: &str,
    before: impl FnOnce(&std::path::Path),
) -> Arc<Shell> {
    let shell = history_over(dir, "exit 1", nix);
    finished_deploy(&shell).await;
    before(&dir.join("state/log.sqlite"));
    note_made(&shell);
    shell
}

/// Every `UPDATE` of `column` to a value fails as on a full disk.
fn fill_the_disk_for(db: &std::path::Path, column: &str) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER disk_full BEFORE UPDATE OF {column} ON actions \
             WHEN NEW.{column} IS NOT NULL \
             BEGIN SELECT RAISE(FAIL, 'database or disk is full'); END;"
        ))
        .unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn what_a_deploy_made_is_said_when_the_log_does_not_take_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut held = None;
    let shell = deployed(dir.path(), "exit 1", |db| {
        held = Some(hold(&common_params(db)));
    })
    .await;
    shell.set_log_grace(REAP_GRACE);
    shell.shutdown().await;
    assert_eq!(
        shell.exit_report(),
        [
            "action log: the history may lack what the update of luna made \
          (the log did not answer in time)"
        ]
    );
    let_go(held.unwrap());
}

/// A write that fails during the quit: of what the deploy made, then of its size.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_write_of_what_a_deploy_made_or_of_its_size_is_said() {
    let nix = format!("printf '{MADE}\\t1000\\n'");
    for (column, lacks) in [
        ("system_path", "what"),
        ("closure_bytes", "the size of what"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let shell = history_over(dir.path(), "exit 1", &nix);
        finished_deploy(&shell).await;
        fill_the_disk_for(&dir.path().join("state/log.sqlite"), column);
        shell.send(Event::Terminate);
        note_made(&shell);
        // Before the quit, which would stop the question about the size.
        until("the failure", || shell.warning().is_some()).await;
        shell.shutdown().await;

        let report = shell.exit_report();
        assert_eq!(report.len(), 1, "{report:?}");
        assert!(
            report[0].starts_with(&format!(
                "action log: the history may lack {lacks} the update of luna made \
                 (the log could not be written: "
            )) && report[0].contains("disk is full"),
            "{report:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_known_size_that_the_log_does_not_take_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let (asked, go) = (dir.path().join("asked"), dir.path().join("go"));
    let nix = format!(
        ": > '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; printf '{MADE}\\t1000\\n'",
        asked.display(),
        go.display()
    );
    let shell = deployed(dir.path(), &nix, |_| {}).await;
    until("the size to be asked for", || asked.exists()).await;
    let held = hold(&common_params(&dir.path().join("state/log.sqlite")));
    std::fs::write(&go, "").unwrap();
    until("the size to be noted", || shell.unwritten.sizes() == 1).await;
    shell.set_log_grace(REAP_GRACE);

    shell.shutdown().await;

    assert_eq!(
        shell.exit_report(),
        [
            "action log: the history may lack the size of what the update of luna made \
          (the log did not answer in time)"
        ]
    );
    let_go(held);
}

/// `nix` has not said how big it is and the log is fine: nothing to say, on a quit or a panic.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_size_not_known_yet_is_not_said() {
    for panic in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let asked = dir.path().join("asked");
        let nix = format!(": > '{}'; exec sleep 300", asked.display());
        let shell = deployed(dir.path(), &nix, |_| {}).await;
        until("the size to be asked for", || asked.exists()).await;

        if panic {
            assert_eq!(shell.record_left(&[]), Vec::<String>::new());
        }
        shell.shutdown().await;
        assert_eq!(shell.exit_report(), Vec::<String>::new(), "panic: {panic}");
    }
}

/// The action is still running when the quit gives up on it: the log is not to blame.
#[tokio::test(flavor = "multi_thread")]
async fn an_action_that_had_not_ended_is_said_as_that() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, _) = product_wait(dir.path()).await;
    let running = shell.log_row(reboot_row("luna"), None);
    until("the row", || shell.unwritten.open_rows() == 1).await;

    shell.shutdown().await;

    assert_eq!(
        shell.exit_report(),
        [
            "action log: the reboot of luna may show as \"interrupted\" in the history (the \
             action had not ended when auspex left)"
        ]
    );
    drop(running);
}

/// The hook closes the row as interrupted, and the log does not take that.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_the_hook_closes_and_cannot_write_may_lack_its_details() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    let running = shell.log_row(reboot_row("luna"), None);
    until("the row", || shell.unwritten.open_rows() == 1).await;
    let held = hold(&params);
    shell.set_log_grace(Duration::from_millis(200));

    assert_eq!(
        shell.record_left(&[]),
        [
            "action log: the reboot of luna may stay in the history as \"interrupted\" without \
             its details (the log did not answer in time)"
        ]
    );
    drop(running);
    let_go(held);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_fails_while_the_hook_waits_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    let running = shell.log_row(reboot_row("luna"), None);
    until("the row", || shell.unwritten.open_rows() == 1).await;
    fill_the_disk(&params, "UPDATE");

    let lines = shell.record_left(&[]);

    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("disk is full"), "{lines:?}");
    drop(running);
}

/// A `y` to another question is not a quit: what fails after it was warned about on screen.
#[tokio::test(flavor = "multi_thread")]
async fn a_y_that_is_not_the_quits_does_not_start_the_quit() {
    let dir = tempfile::tempdir().unwrap();
    let (shell, params) = product_wait(dir.path()).await;
    fill_the_disk(&params, "INSERT");
    // Act mode is the config's to allow.
    shell.send(Event::Start(crate::demo::config()));
    shell.send(Event::ToggleAct);
    assert_eq!(shell.view().confirm.map(|c| c.kind), Some(ConfirmKind::Act));
    shell.send(Event::ConfirmAnswer(true));

    succeeded(&shell, "luna");
    until("the warning", || shell.warning().is_some()).await;
    shell.shutdown().await;

    assert_eq!(shell.exit_report(), Vec::<String>::new());
}

/// A deploy's row, written and finished.
#[cfg(unix)]
async fn finished_deploy(shell: &Arc<Shell>) {
    let row = shell.log_row(
        NewAction {
            kind: LoggedKind::Deploy,
            machine: "luna".to_owned(),
            fleet_commit: None,
            fleet_dirty: None,
        },
        Some(RequestId(7)),
    );
    until("the row", || shell.unwritten.open_rows() == 1).await;
    let _ = row.send(ended(LoggedResult::Succeeded));
    until("the result", || {
        shell.at_the_log.load(Ordering::SeqCst) == 0
    })
    .await;
}

/// The machine says what it runs, after that deploy.
#[cfg(unix)]
fn note_made(shell: &Arc<Shell>) {
    shell.record_deployed(DeployedNote {
        action: RequestId(7),
        machine: "luna".to_owned(),
        system: auspex_domain::observe::StorePath::new(MADE).unwrap(),
        revision: None,
    });
}

fn common_params(db: &std::path::Path) -> OpenParams {
    OpenParams::new(
        db.to_path_buf(),
        Identity::current("test"),
        std::path::PathBuf::from("/nonexistent-auspex-test-fleet"),
    )
}
