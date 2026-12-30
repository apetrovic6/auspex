//! `X` through the shell: the log row, the fleet lock, the scripted demo and the dialog.
//!
//! **Nothing here reaches a machine.** The demo runs nothing, and the tests of the real adapter
//! give it a fake `ssh` (a script that only prints) and a control directory of its own.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{ActionEnd, ActionResult, ActionStatus, ConfirmKind, Event, ViewModel};
use auspex_effects::deploylog::{
    Action, ActionKind as LoggedKind, ActionLog, ActionResult as LoggedResult, Identity, OpenParams,
};
use auspex_effects::freeze::FreezeStore;
use auspex_effects::reboot::RebootEnd;
use auspex_effects::{CancellationToken, fleetlock};
use auspex_tui::backend::{Backend, Real};
use auspex_tui::demo::{self, Demo, Fault};
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::log::Log;
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{
    Tools, elapse, expect_file, frame, press, render, settled_demo, tempdir, tools, type_keys_seen,
};

const FLEET: &str = "/fleet";

fn identity() -> Identity {
    Identity {
        who: "tester".to_owned(),
        host: "testhost".to_owned(),
        auspex_version: "0.0.0-test".to_owned(),
    }
}

struct World {
    dir: tempfile::TempDir,
    fleet: tempfile::TempDir,
    shell: Arc<Shell>,
    db: PathBuf,
}

/// The demo's fleet with a freeze file and an action log of its own. With `ssh`, the reboot is
/// run for real against that fake program.
async fn world(ssh: Option<(&Tools, &str)>) -> World {
    build(ssh, Demo::default()).await
}

async fn world_with(demo: Demo) -> World {
    build(None, demo).await
}

async fn build(ssh: Option<(&Tools, &str)>, mut demo: Demo) -> World {
    let dir = tempdir();
    let fleet = tempdir();
    if let Some((t, body)) = ssh {
        let program = t.script(dir.path(), "ssh", body);
        let real = Real::for_actions("/nonexistent/nix".into(), None)
            .with_ssh(program.into_os_string(), &dir.path().join("c"));
        demo.real_actions = Some(Box::new(real));
    }
    let shell = Shell::new(Backend::Demo(demo), Log::memory(), Duration::from_secs(120));
    let db = dir.path().join("state").join("log.sqlite");
    shell.set_action_log(OpenParams::new(
        db.clone(),
        identity(),
        fleet.path().to_path_buf(),
    ));
    shell.set_freeze_store(FreezeStore::new(
        dir.path().join("freeze").join("state.toml"),
        FLEET.to_owned(),
    ));
    let mut config = demo::config();
    // Room for the one-second pause and a whole try on a loaded machine.
    config.rolling.ready_timeout_seconds = 8;
    config.rolling.poll_interval_seconds = 1;
    shell.send(Event::Start(config));
    let w = World {
        dir,
        fleet,
        shell,
        db,
    };
    until(&w.shell, "the fleet to settle", |v| v.refresh.settled).await;
    w
}

async fn until(shell: &Arc<Shell>, what: &str, ready: impl Fn(&ViewModel) -> bool) {
    let wait = async {
        while !ready(&shell.view()) {
            tokio::select! {
                () = shell.changed() => {}
                () = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    };
    assert!(
        tokio::time::timeout(common::PATIENT, wait).await.is_ok(),
        "timed out waiting for {what}: {:?}",
        shell.view().notice
    );
}

/// Act mode on, `X`, the selected machine's name, Enter.
fn ask(shell: &Arc<Shell>) -> String {
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    shell.send(Event::RebootSelected);
    let c = shell.view().confirm.expect("a dialog");
    assert_eq!(c.kind, ConfirmKind::RebootTyped, "{c:?}");
    let name = c.typed.unwrap().expected;
    for ch in name.chars() {
        shell.send(Event::ConfirmChar(ch));
    }
    shell.send(Event::ConfirmSubmit);
    name
}

async fn ended(shell: &Arc<Shell>) -> ActionEnd {
    until(shell, "the reboot to end", |v| {
        v.action
            .as_ref()
            .is_some_and(|a| matches!(a.status, ActionStatus::Ended(_)))
    })
    .await;
    match shell.view().action.unwrap().status {
        ActionStatus::Ended(end) => end,
        _ => unreachable!(),
    }
}

/// The machine's one row, once it is finished.
async fn row(db: &Path, fleet: &Path, machine: &str) -> Action {
    let open = || OpenParams::new(db.to_path_buf(), identity(), fleet.to_path_buf());
    let start = std::time::Instant::now();
    loop {
        let log = ActionLog::open(open()).await.expect("the log opens");
        let mut rows = log.recent(machine, 10).await.expect("the log reads");
        log.close().await;
        if rows.len() == 1 && rows[0].result.is_some() {
            return rows.remove(0);
        }
        assert!(
            start.elapsed() < common::PATIENT,
            "no finished row: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The fleet lock can be taken again.
async fn lock_is_free(dir: &Path) {
    let start = std::time::Instant::now();
    while fleetlock::acquire(&dir.join("freeze"), FLEET, "test").is_err() {
        assert!(start.elapsed() < common::PATIENT, "the lock is still held");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn output(shell: &Shell) -> String {
    shell
        .output()
        .window(0, 100_000)
        .into_iter()
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The fake's body: `-O` calls succeed, the reboot call runs `reboot`, each poll `poll`. It
/// only reads the script it is sent.
fn fake(reboot: &str, poll: &str) -> String {
    format!(
        r#"case " $* " in
  *" -O "*) exit 0 ;;
  *ControlPath=none*) @cat@ >/dev/null; {poll} ;;
  *)
    case $(@cat@) in
      *systemctl*) printf x >> '@dir@/asked'; {reboot} ;;
      *) {OLD} ;;
    esac ;;
esac"#
    )
}

const OLD: &str = "printf '\\nauspex_boot_id=00000000-0000-4000-8000-000000000001\\n'";
const NEW: &str = "printf '\\nauspex_boot_id=00000000-0000-4000-8000-000000000002\\n'";

#[tokio::test]
async fn every_end_writes_its_row_and_lets_the_lock_go() {
    let Some(t) = tools(&["cat"]) else { return };
    for (reboot, poll, result, logged, says, code) in [
        (
            format!("{OLD}; exit 255"),
            NEW,
            ActionResult::Succeeded,
            LoggedResult::Succeeded,
            "rebooted",
            None,
        ),
        (
            format!("{OLD}; exit 0"),
            OLD,
            ActionResult::TimedOut,
            LoggedResult::TimedOut,
            "asked for, and it is not back",
            None,
        ),
        (
            format!("{OLD}; echo 'sudo: a password is required' >&2; exit 1"),
            NEW,
            ActionResult::Failed,
            LoggedResult::Failed,
            "reported an error (exit 1): sudo: a password is required; if a shutdown was already \
             under way the machine may still reboot, so check it",
            Some(1),
        ),
        (
            format!("{OLD}; echo 'sh: sudo: not found' >&2; exit 127"),
            NEW,
            ActionResult::Failed,
            LoggedResult::Failed,
            "could not be run (exit 127), so nothing was asked",
            Some(127),
        ),
        (
            "echo 'Connection closed' >&2; exit 255".to_owned(),
            OLD,
            ActionResult::TimedOut,
            LoggedResult::TimedOut,
            "may or may not have been asked for",
            None,
        ),
        (
            "exit 91".to_owned(),
            NEW,
            ActionResult::Failed,
            LoggedResult::Failed,
            "not asked for",
            None,
        ),
    ] {
        let w = world(Some((&t, &fake(&reboot, poll)))).await;
        let machine = ask(&w.shell);
        let end = ended(&w.shell).await;
        assert_eq!(end.result, result, "{says}: {end:?}");
        assert!(end.summary[0].contains(says), "{says}: {end:?}");
        assert!(output(&w.shell).contains(says), "{}", output(&w.shell));
        let row = row(&w.db, w.fleet.path(), &machine).await;
        assert_eq!(row.kind, LoggedKind::Reboot, "{says}");
        assert_eq!(row.result, Some(logged), "{says}");
        assert_eq!(row.exit_code, code, "{says}");
        assert!(row.detail.unwrap().contains(says), "{says}");
        lock_is_free(w.dir.path()).await;
        let asked = fs::read_to_string(w.dir.path().join("asked")).unwrap();
        assert_eq!(asked, "x", "{says}: asked exactly once");
    }
}

#[tokio::test]
async fn quitting_says_no_more_than_ssh_did() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    for (reboot, on, says) in [
        (
            format!("{OLD}; exec @sleep@ 150"),
            "it may go ahead",
            "may or may not reboot",
        ),
        (format!("{OLD}; exit 0"), "waiting up to", "goes ahead"),
    ] {
        let w = world(Some((&t, &fake(&reboot, OLD)))).await;
        let machine = ask(&w.shell);
        until(&w.shell, on, |_| output(&w.shell).contains(on)).await;
        w.shell.send(Event::Quit);
        w.shell.send(Event::ConfirmAnswer(true));
        let end = ended(&w.shell).await;
        assert_eq!(end.result, ActionResult::Cancelled);
        assert!(end.summary[0].contains(says), "{end:?}");
        let row = row(&w.db, w.fleet.path(), &machine).await;
        assert_eq!(row.result, Some(LoggedResult::Cancelled));
        assert!(row.detail.unwrap().contains(says));
        lock_is_free(w.dir.path()).await;
    }
}

/// The last look before ssh: a freeze written after the core's read is honoured.
#[tokio::test]
async fn the_gate_before_ssh_refuses_a_frozen_machine() {
    let Some(t) = tools(&["cat"]) else { return };
    let w = world(Some((&t, &fake(OLD, NEW)))).await;
    let store = FreezeStore::new(
        w.dir.path().join("freeze").join("state.toml"),
        FLEET.to_owned(),
    );
    store.set("luna", true).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    w.shell.start_action(
        auspex_core::ActionRequest {
            rollback: None,
            id: auspex_core::RequestId(900),
            kind: auspex_core::ActionKind::Reboot,
            machine: "luna".to_owned(),
            class: auspex_domain::fleet::MachineClass::Nixos,
            system: None,
            flake: FLEET.to_owned(),
            build_host: None,
            target: Some("root@192.0.2.7".to_owned()),
            log: None,
            wait_seconds: 1,
            poll_seconds: 1,
            preview: None,
        },
        move |_, end| {
            let _ = tx.send(end);
        },
    );
    let end = tokio::time::timeout(common::PATIENT, rx)
        .await
        .expect("the gate to answer")
        .unwrap();
    assert_eq!(end.result, ActionResult::Refused, "{end:?}");
    assert!(end.summary[0].contains("not rebooting it"), "{end:?}");
    assert!(!w.dir.path().join("asked").exists(), "ssh was not run");
}

#[tokio::test]
async fn the_demos_reboot_is_scripted_and_runs_nothing() {
    let w = world(None).await;
    let machine = ask(&w.shell);
    let end = ended(&w.shell).await;
    assert_eq!(end.result, ActionResult::Succeeded, "{end:?}");
    let said = output(&w.shell);
    assert!(said.contains("demo: nothing is run"), "{said}");
    assert!(said.contains("nothing is drained or cordoned"), "{said}");
    assert_eq!(
        row(&w.db, w.fleet.path(), &machine).await.kind,
        LoggedKind::Reboot
    );
    lock_is_free(w.dir.path()).await;
}

#[tokio::test(start_paused = true)]
async fn the_key_in_observe_mode_says_act_mode_is_off() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    type_keys_seen(&shell, &mut ui, &km, "X");
    assert_eq!(ui.input.message.as_deref(), Some("act mode is off (A)"));
    assert!(shell.view().confirm.is_none());
}

#[tokio::test(start_paused = true)]
async fn the_dialog_at_120_and_40_columns() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    type_keys_seen(&shell, &mut ui, &km, "Ay/luna\nX");
    frame(&shell, &mut ui, &km);
    elapse(auspex_tui::ui::QUESTION_DWELL);
    // `y` is a character of the name, not a yes.
    type_keys_seen(&shell, &mut ui, &km, "y");
    let typed = shell.view().confirm.expect("still asking").typed.unwrap();
    assert_eq!(typed.text, "y");
    assert!(shell.view().action.is_none());
    let backspace = Key::plain(crossterm::event::KeyCode::Backspace);
    press(&shell, &mut ui, &km, backspace);
    type_keys_seen(&shell, &mut ui, &km, "lu");
    let wide = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 120, 30);
    expect_file("snapshots", "confirm_reboot_120.txt", &wide);
    let narrow = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 40, 24);
    assert!(narrow.contains("luna, then Enter"), "{narrow}");
    expect_file("snapshots", "confirm_reboot_40.txt", &narrow);
}

fn request(machine: &str) -> auspex_core::ActionRequest {
    auspex_core::ActionRequest {
        rollback: None,
        id: auspex_core::RequestId(901),
        kind: auspex_core::ActionKind::Reboot,
        machine: machine.to_owned(),
        class: auspex_domain::fleet::MachineClass::Nixos,
        system: None,
        flake: FLEET.to_owned(),
        build_host: None,
        target: Some("root@192.0.2.7".to_owned()),
        log: None,
        wait_seconds: 1,
        poll_seconds: 1,
        preview: None,
    }
}

/// The adapter checks the name itself, whatever the core let through.
#[tokio::test]
async fn the_adapter_refuses_a_name_that_is_not_plain() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let program = t.script(dir.path(), "ssh", &fake(OLD, NEW));
    let real = Real::for_actions("/nonexistent/nix".into(), None)
        .with_ssh(program.into_os_string(), &dir.path().join("c"));
    let end = Backend::Real(Box::new(real))
        .reboot(&request("-h"), &CancellationToken::new(), &|_| {})
        .await;
    assert!(
        matches!(&end, RebootEnd::NotAsked(why) if why.contains("plain machine name")),
        "{end:?}"
    );
    assert!(!dir.path().join("asked").exists());
}

#[tokio::test(start_paused = true)]
async fn the_demo_reboots_no_unreachable_host() {
    let end = Backend::Demo(Demo::default())
        .reboot(&request("triton"), &CancellationToken::new(), &|_| {})
        .await;
    assert!(matches!(end, RebootEnd::NotAsked(_)), "{end:?}");
}

/// A panic once the reboot is under way: the row must not read as if nothing had happened.
#[tokio::test]
async fn a_panic_during_a_reboot_says_it_may_be_rebooting() {
    let w = world_with(Demo {
        fault: Some(Fault::Reboot),
        ..Demo::default()
    })
    .await;
    let machine = ask(&w.shell);
    let end = ended(&w.shell).await;
    assert_eq!(end.result, ActionResult::Failed, "{end:?}");
    let row = row(&w.db, w.fleet.path(), &machine).await;
    assert!(row.detail.unwrap().contains("may be rebooting"), "{end:?}");
    lock_is_free(w.dir.path()).await;
}
