//! Rolling back through the whole shell, against a fake `ssh` that runs the script under `sh`
//! over a fake root, and what the offer and the dialog look like at 80x24 and 40 columns.

#![cfg(unix)]

mod common;
#[path = "../../../../../crates/auspex-domain/tests/support/fake_root.rs"]
mod fake_root;

use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{
    ActionStatus, Event, GenerationsState, OfferTrouble, OfferView, OfferedGeneration, ViewModel,
};
use auspex_effects::deploylog::{ActionLog, Identity, OpenParams};
use auspex_effects::freeze::FreezeStore;
use auspex_tui::backend::{Backend, Real};
use auspex_tui::demo::{self, Demo};
use auspex_tui::keymap::Keymap;
use auspex_tui::log::Log;
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{PATIENT, press, render, tempdir, tools, type_keys, type_keys_seen};
use fake_root::FakeRoot;

const FLEET: &str = "/fleet";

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
        tokio::time::timeout(PATIENT, wait).await.is_ok(),
        "timed out waiting for {what}: {:?} {:?}",
        shell.view().notice,
        shell.view().action
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "one walk from the key to the action log, in order"
)]
#[tokio::test]
async fn a_generation_is_chosen_typed_for_and_switched_to() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let fleet = tempdir();
    let machine_dir = tempdir();
    let Some(root) = FakeRoot::new(machine_dir.path()) else {
        return;
    };
    let program = t.script(
        dir.path(),
        "ssh",
        r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
printf '%s\n' "$s" | @sh@ -s"#,
    );
    let real = Real::for_actions("/nonexistent/nix".into(), None)
        .with_ssh(program.into_os_string(), &dir.path().join("c"))
        .with_layout(root.layout());
    let demo = Demo {
        real_actions: Some(Box::new(real)),
        ..Demo::default()
    };
    let shell = Shell::new(Backend::Demo(demo), Log::memory(), Duration::from_secs(120));
    let db = dir.path().join("state").join("log.sqlite");
    let identity = || Identity {
        who: "tester".to_owned(),
        host: "testhost".to_owned(),
        auspex_version: "0.0.0-test".to_owned(),
    };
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
    config.rolling.ready_timeout_seconds = 8;
    config.rolling.poll_interval_seconds = 1;
    shell.send(Event::Start(config));
    until(&shell, "the fleet to settle", |v| v.refresh.settled).await;

    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    type_keys(&shell, &mut ui, &km, "/cerberus\nH");
    until(&shell, "the generations", |v| {
        v.history
            .as_ref()
            .is_some_and(|h| matches!(h.generations, GenerationsState::Read(_)))
    })
    .await;
    // The fake machine holds what the demo's view lists, and runs the newest.
    let history = shell.view().history.expect("open");
    let machine = history.machine.clone();
    let GenerationsState::Read(listed) = history.generations else {
        unreachable!()
    };
    for g in &listed.list {
        root.generation(g.number, g.store.as_ref().unwrap().as_str());
    }
    let current = listed.current.clone().unwrap();
    fs::remove_file(root.profiles().join("system")).unwrap();
    symlink("system-42-link", root.profiles().join("system")).unwrap();
    fs::remove_file(root.root.join("run/current-system")).unwrap();
    symlink(current.as_str(), root.root.join("run/current-system")).unwrap();

    // The key with the timeline focused only says where to go.
    type_keys(&shell, &mut ui, &km, "B");
    assert!(shell.view().confirm.is_none());
    type_keys(&shell, &mut ui, &km, "\tj");
    let marked = render(&shell.view(), &mut ui, &km, &[], 80, 24);
    assert!(marked.contains('›'), "{marked}");
    type_keys_seen(&shell, &mut ui, &km, "B");
    for width in [80, 40] {
        let dialog = render(&shell.view(), &mut ui, &km, &[], width, 30);
        for want in [
            "confirm",
            "generation 41",
            "Enter confirms",
            "ssh access of that",
        ] {
            assert!(dialog.contains(want), "{width} {want}: {dialog}");
        }
    }
    type_keys_seen(&shell, &mut ui, &km, &format!("{machine}\n"));
    until(&shell, "the rollback to end", |v| {
        v.action
            .as_ref()
            .is_some_and(|a| matches!(a.status, ActionStatus::Ended(_)))
    })
    .await;
    let ActionStatus::Ended(end) = shell.view().action.unwrap().status else {
        unreachable!()
    };
    assert_eq!(end.result, auspex_core::effects::ActionResult::Succeeded);
    assert!(end.summary[0].contains("generation 41"), "{end:?}");
    assert_eq!(root.profile(), "system-41-link");

    let start = std::time::Instant::now();
    loop {
        let log = ActionLog::open(OpenParams::new(
            db.clone(),
            identity(),
            fleet.path().to_path_buf(),
        ))
        .await
        .expect("the log opens");
        let rows = log.recent(&machine, 10).await.expect("the log reads");
        log.close().await;
        if rows.len() == 1 && rows[0].result.is_some() {
            assert_eq!(format!("{:?}", rows[0].kind), "Rollback");
            break;
        }
        assert!(start.elapsed() < PATIENT, "no finished row: {rows:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn offering(trouble: OfferTrouble, view: &ViewModel) -> ViewModel {
    let mut view = view.clone();
    view.offers = vec![OfferView {
        machine: "luna".to_owned(),
        darwin: false,
        trouble,
        watching: true,
    }];
    view
}

/// The words of a frame, with the wrapping undone.
fn words(frame: &str) -> String {
    frame.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[tokio::test(start_paused = true)]
async fn the_offer_is_one_line_that_wraps_and_esc_takes_it_away() {
    let shell = common::settled_demo().await;
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    let view = shell.view();
    let units = |generation| OfferTrouble::Units {
        count: 2,
        baseline_known: true,
        generation,
        stale: false,
    };
    for (trouble, want) in [
        (
            units(OfferedGeneration::Number(57)),
            "luna: 2 units failed after this update. B: roll back to generation 57",
        ),
        (
            units(OfferedGeneration::Unknown),
            "luna: 2 units failed after this update. H: see its generations",
        ),
        (
            OfferTrouble::Unreachable,
            "it cannot be rolled back over ssh. Still trying. By hand: an older generation in \
             the boot menu, or at the console.",
        ),
        (
            OfferTrouble::Unconfirmed,
            "luna does not answer, and whether the failed update reached it is not known.",
        ),
        (
            OfferTrouble::NotLooked,
            "luna: not looked at since this update",
        ),
        (
            OfferTrouble::Units {
                count: 1,
                baseline_known: true,
                generation: OfferedGeneration::Number(57),
                stale: true,
            },
            "which may be old",
        ),
    ] {
        let view = offering(trouble, &view);
        for width in [80, 40] {
            let frame = render(&view, &mut ui, &km, &[], width, 24);
            assert!(words(&frame).contains(want), "{width}: {frame}");
        }
    }
    let view = offering(OfferTrouble::Unreachable, &view);
    let events = ui.key(
        auspex_tui::keymap::Key::plain(crossterm::event::KeyCode::Esc),
        &view,
        Duration::from_secs(3600),
        &km,
        common::now(),
    );
    assert!(
        matches!(events.as_slice(), [Event::OfferDismiss]),
        "{events:?}"
    );
    press(&shell, &mut ui, &km, auspex_tui::keymap::Key::char('j'));
}
