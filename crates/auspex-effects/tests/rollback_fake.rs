//! The rollback's adapter against a fake `ssh` that runs what it is sent under `sh`, over a
//! fake root ([`fake_root`]): the profile is a directory, and the script's `PATH` holds only
//! fake tools. No machine is contacted.

#![cfg(unix)]

mod common;
#[path = "../../auspex-domain/tests/support/fake_root.rs"]
mod fake_root;

use std::sync::Mutex;
use std::time::Duration;

use auspex_domain::fleet::{MachineClass, Target};
use auspex_domain::observe::ProbeOutcome;
use auspex_domain::rollback::{Chosen, Refusal};
use auspex_effects::CancellationToken;
use auspex_effects::reboot::RebootWait;
use auspex_effects::rollback::{RollbackEnd, rollback};
use auspex_effects::ssh::{ControlDir, ProbeParams, probe_if_connected};
use common::{PATIENT, Tools, tempdir, tools};
use fake_root::{FakeRoot, NOW, OLD};

/// Runs what it is sent, whole.
const RUN: &str = r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
printf '%s\n' "$s" | @sh@ -s"#;

/// The connection is lost as the switch begins: the script runs, the rest of what it says does
/// not arrive.
const CUT: &str = r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
case $s in
  *auspex_state*) printf '%s\n' "$s" | @sh@ -s ;;
  *) printf 'auspex_rollback=start\nauspex_rollback=switching\n'
     printf '%s\n' "$s" | @sh@ -s >/dev/null 2>&1
     echo 'Connection to luna closed by remote host.' >&2; exit 255 ;;
esac"#;

/// Accepted, never run, never answered.
const DEAD: &str = r#"case " $* " in *" -O "*) exit 0 ;; esac
@cat@ >/dev/null
echo 'ssh: connect to host luna port 22: No route to host' >&2
exit 255"#;

struct Run {
    root: FakeRoot,
    end: RollbackEnd,
    said: Vec<String>,
}

async fn run(
    t: &Tools,
    ssh: &str,
    chosen: Chosen,
    arrange: impl FnOnce(&FakeRoot),
    cancel_on: Option<&str>,
) -> Option<Run> {
    let dir = tempdir();
    let root = FakeRoot::new(dir.path())?;
    arrange(&root);
    let program = t.script(dir.path(), "ssh-fake", ssh);
    let control = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&control);
    params.ssh_program = program.as_os_str();
    params.approval_deadline = PATIENT;
    params.deadline = PATIENT;
    let wait = RebootWait {
        timeout: Duration::from_secs(1),
        poll: Duration::from_millis(50),
    };
    let said = Mutex::new(Vec::new());
    let cancel = CancellationToken::new();
    let say = |_, text: &str| {
        if cancel_on.is_some_and(|on| text.contains(on)) {
            cancel.cancel();
        }
        said.lock().unwrap().push(text.to_owned());
    };
    let end = rollback(
        &Target::parse("root@luna").unwrap(),
        &params,
        &root.layout(),
        &chosen,
        wait,
        &cancel,
        &say,
    )
    .await;
    // The directory goes with the test binary's temp root; the root is read after.
    std::mem::forget(dir);
    Some(Run {
        root,
        end,
        said: said.into_inner().unwrap(),
    })
}

#[tokio::test]
async fn done_only_when_the_machine_runs_the_chosen_path() {
    let Some(t) = tools(&["cat"]) else { return };
    let Some(r) = run(&t, RUN, FakeRoot::chosen(), |_| {}, None).await else {
        return;
    };
    assert_eq!(r.end, RollbackEnd::Done { lost: false }, "{:?}", r.said);
    assert_eq!(r.root.current(), OLD);
    for want in [
        "switching to it",
        "activating the configuration...",
        "ended with status 0",
    ] {
        assert!(r.said.iter().any(|l| l.contains(want)), "{:?}", r.said);
    }
}

#[tokio::test]
async fn what_the_script_refuses_is_refused_and_nothing_is_changed() {
    let Some(t) = tools(&["cat"]) else { return };
    let Some(r) = run(
        &t,
        RUN,
        FakeRoot::chosen(),
        |r| r.set("uid", "1000\n"),
        None,
    )
    .await
    else {
        return;
    };
    assert_eq!(r.end, RollbackEnd::Refused(Refusal::NotRoot));
    r.root.untouched();
}

#[tokio::test]
async fn a_profile_or_a_switch_that_fails_is_said() {
    let Some(t) = tools(&["cat"]) else { return };
    let Some(r) = run(
        &t,
        RUN,
        FakeRoot::chosen(),
        |r| r.set("nixenv_fails", ""),
        None,
    )
    .await
    else {
        return;
    };
    assert!(
        matches!(&r.end, RollbackEnd::ProfileFailed(why) if why.contains("no such generation")),
        "{:?}",
        r.end
    );
    assert_eq!(r.root.current(), NOW);

    let Some(r) = run(
        &t,
        RUN,
        FakeRoot::chosen(),
        |r| r.set("status", "4\n"),
        None,
    )
    .await
    else {
        return;
    };
    let RollbackEnd::SwitchFailed { status: 4, state } = &r.end else {
        panic!("{:?}", r.end);
    };
    assert_eq!(state.as_ref().unwrap().profile, Some(57));
}

#[tokio::test]
async fn a_lost_connection_is_followed_up_on_a_new_one() {
    let Some(t) = tools(&["cat"]) else { return };
    let Some(r) = run(&t, CUT, FakeRoot::chosen(), |_| {}, None).await else {
        return;
    };
    assert_eq!(r.end, RollbackEnd::Done { lost: true }, "{:?}", r.said);
}

#[tokio::test]
async fn a_machine_that_never_answers_is_unknown_not_done() {
    let Some(t) = tools(&["cat"]) else { return };
    let Some(r) = run(&t, DEAD, FakeRoot::chosen(), |_| {}, None).await else {
        return;
    };
    assert!(
        matches!(&r.end, RollbackEnd::Unknown { state: None, .. }),
        "{:?}",
        r.end
    );
    r.root.untouched();
}

/// Lost, and a state query is answered only over a connection of its own: the old master is
/// gone with the network.
const CUT_OWN: &str = r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
case $s in
  *auspex_state*)
    case " $* " in *ControlPath=none*) printf '%s\n' "$s" | @sh@ -s ;; *) : > "${0%/*}/state/used-master"; exit 255 ;; esac ;;
  *) printf 'auspex_rollback=start\nauspex_rollback=switching\n'
     printf '%s\n' "$s" | @sh@ -s >/dev/null 2>&1
     echo 'Connection closed.' >&2; exit 255 ;;
esac"#;

/// Lost, and the machine takes three looks to come back.
const CUT_SLOW: &str = r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
case $s in
  *auspex_state*)
    n=$0.looks; printf x >> "$n"
    [ "$(@cat@ "$n")" = xxx ] || { [ "$(@cat@ "$n")" = xxxx ] || exit 255; }
    printf '%s\n' "$s" | @sh@ -s ;;
  *) printf 'auspex_rollback=start\nauspex_rollback=switching\n'
     printf '%s\n' "$s" | @sh@ -s >/dev/null 2>&1
     echo 'Connection closed.' >&2; exit 255 ;;
esac"#;

#[tokio::test]
async fn the_state_after_a_loss_is_asked_over_a_new_connection() {
    let Some(t) = tools(&["cat"]) else { return };
    let Some(r) = run(&t, CUT_OWN, FakeRoot::chosen(), |_| {}, None).await else {
        return;
    };
    assert_eq!(r.end, RollbackEnd::Done { lost: true }, "{:?}", r.said);
    assert!(
        !r.root.root.join("state/used-master").exists(),
        "the old master was asked"
    );
}

#[tokio::test]
async fn after_a_loss_the_machine_is_waited_for() {
    let Some(t) = tools(&["cat"]) else { return };
    let Some(r) = run(&t, CUT_SLOW, FakeRoot::chosen(), |_| {}, None).await else {
        return;
    };
    assert_eq!(r.end, RollbackEnd::Done { lost: true }, "{:?}", r.said);
}

#[tokio::test]
async fn a_lost_switch_that_failed_is_not_done_even_on_the_chosen_system() {
    let Some(t) = tools(&["cat"]) else { return };
    let failing = |r: &FakeRoot| r.set("status", "4\n");
    let Some(r) = run(&t, CUT, FakeRoot::chosen(), failing, None).await else {
        return;
    };
    assert_eq!(r.root.current(), OLD);
    assert!(
        matches!(&r.end, RollbackEnd::SwitchFailed { status: 4, .. }),
        "{:?}",
        r.end
    );
}

/// `current-system` is the chosen one and the unit left nothing: not known.
#[tokio::test]
async fn a_lost_switch_with_no_result_is_unknown() {
    let Some(t) = tools(&["cat", "rm"]) else {
        return;
    };
    let lost = r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
case $s in
  *auspex_state*) printf '%s\n' "$s" | @sh@ -s ;;
  *) printf 'auspex_rollback=start\nauspex_rollback=switching\n'
     printf '%s\n' "$s" | @sh@ -s >/dev/null 2>&1
     @rm@ "${0%/*}/run/auspex-rollback.result"
     echo 'Connection closed.' >&2; exit 255 ;;
esac"#;
    let Some(r) = run(&t, lost, FakeRoot::chosen(), |_| {}, None).await else {
        return;
    };
    assert_eq!(r.root.current(), OLD);
    assert!(matches!(&r.end, RollbackEnd::Unknown { .. }), "{:?}", r.end);
}

/// The switch has said how it went and another is running: not done while it does.
#[tokio::test]
async fn a_switch_still_running_is_not_done() {
    let Some(t) = tools(&["cat"]) else { return };
    let another = r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
case $s in
  *auspex_state*) printf '%s\n' "$s" | @sh@ -s ;;
  *) printf '%s\n' "$s" | @sh@ -s
     echo active > "${0%/*}/state/units/clan-switch-luna-1.service" ;;
esac"#;
    let Some(r) = run(&t, another, FakeRoot::chosen(), |_| {}, None).await else {
        return;
    };
    assert!(
        matches!(&r.end, RollbackEnd::NotRunning(Some(s)) if s.switching),
        "{:?}",
        r.end
    );
}

#[tokio::test]
async fn a_unit_that_is_refused_is_not_a_failed_switch() {
    let Some(t) = tools(&["cat"]) else { return };
    let refused = |r: &FakeRoot| r.set("run_refused", "");
    let Some(r) = run(&t, RUN, FakeRoot::chosen(), refused, None).await else {
        return;
    };
    assert!(
        matches!(&r.end, RollbackEnd::SwitchNotStarted { why, .. } if why.contains("already loaded")),
        "{:?}",
        r.end
    );
}

#[tokio::test]
async fn cancelling_says_the_switch_may_go_on() {
    let Some(t) = tools(&["cat"]) else { return };
    let Some(r) = run(
        &t,
        RUN,
        FakeRoot::chosen(),
        |r| r.set("slow", ""),
        Some("switching to it"),
    )
    .await
    else {
        return;
    };
    assert_eq!(r.end, RollbackEnd::Cancelled { sent: true });
    // The fake switch is left to end.
    r.root.set("status", "0\n");
    std::fs::remove_file(r.root.root.join("state/slow")).unwrap();
}

/// The watch and the read before `u` look over a connection that is there, and never make one.
#[tokio::test]
async fn a_probe_of_a_ready_connection_never_connects() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let control = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let asked = dir.path().join("asked");
    for (check, connected) in [("exit 1", false), ("exit 0", true)] {
        let program = t.script(
            dir.path(),
            &format!("ssh-{connected}"),
            &format!(
                r#"printf '%s\n' "$*" >> '{asked}'
case " $* " in *" -O "*) {check} ;; esac
@cat@ >/dev/null
echo 'no route' >&2
exit 255"#,
                asked = asked.display()
            ),
        );
        let _ = std::fs::remove_file(&asked);
        let mut params = ProbeParams::new(&control);
        params.ssh_program = program.as_os_str();
        params.deadline = PATIENT;
        let outcome = probe_if_connected(
            &Target::parse("root@luna").unwrap(),
            MachineClass::Nixos,
            &params,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let ran = std::fs::read_to_string(&asked).unwrap();
        let lines: Vec<&str> = ran.lines().collect();
        assert!(lines[0].contains("-O check"), "{ran}");
        if connected {
            assert!(
                matches!(outcome, Some(ProbeOutcome::Unreachable { .. })),
                "{outcome:?}"
            );
            assert_eq!(lines.len(), 2, "{ran}");
            assert!(
                lines[1].starts_with("-o ControlMaster=no -o ProxyCommand=false "),
                "{ran}"
            );
        } else {
            assert_eq!(outcome, None);
            assert_eq!(
                lines.len(),
                1,
                "nothing but the question to ssh itself: {ran}"
            );
        }
    }
}

/// A success the unit recorded counts only while the profile is where that run put it.
#[tokio::test]
async fn a_result_with_the_profile_elsewhere_is_not_this_runs_word() {
    let Some(t) = tools(&["cat", "ln"]) else {
        return;
    };
    let moved = r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
case $s in
  *auspex_state*) printf '%s\n' "$s" | @sh@ -s ;;
  *) printf 'auspex_rollback=start\nauspex_rollback=switching\n'
     printf '%s\n' "$s" | @sh@ -s >/dev/null 2>&1
     @ln@ -sfn system-58-link "${0%/*}/profiles/system"
     echo 'Connection closed.' >&2; exit 255 ;;
esac"#;
    let Some(r) = run(&t, moved, FakeRoot::chosen(), |_| {}, None).await else {
        return;
    };
    assert_eq!(r.root.current(), OLD);
    assert!(matches!(&r.end, RollbackEnd::Unknown { .. }), "{:?}", r.end);
}

/// Lost before the switch was said to begin: a failure an earlier run recorded is not this one's.
#[tokio::test]
async fn an_older_failure_is_not_this_runs() {
    let Some(t) = tools(&["cat"]) else { return };
    let early = r#"case " $* " in *" -O "*) exit 0 ;; esac
s=$(@cat@)
case $s in
  *auspex_state*) printf '%s\n' "$s" | @sh@ -s ;;
  *) printf 'auspex_rollback=start\n'; echo 'Connection closed.' >&2; exit 255 ;;
esac"#;
    let left = |r: &FakeRoot| {
        std::fs::write(
            r.root.join("run/auspex-rollback.result"),
            format!("{OLD} 4\n"),
        )
        .unwrap();
        std::fs::remove_file(r.profiles().join("system")).unwrap();
        std::os::unix::fs::symlink("system-57-link", r.profiles().join("system")).unwrap();
    };
    let Some(r) = run(&t, early, FakeRoot::chosen(), left, None).await else {
        return;
    };
    assert!(matches!(&r.end, RollbackEnd::Unknown { .. }), "{:?}", r.end);
}
