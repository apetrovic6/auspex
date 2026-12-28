//! The reboot against a fake `ssh`: a script that records what it was given and prints what the
//! test says. **Nothing here runs the scripts it is sent** (the fake only copies its stdin to a
//! file), and no machine is contacted.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use auspex_domain::fleet::Target;
use auspex_domain::reboot::{BOOT_ID_SCRIPT, REBOOT_SCRIPT};
use auspex_effects::CancellationToken;
use auspex_effects::reboot::{Asked, RebootEnd, RebootWait, reboot};
use auspex_effects::ssh::{ControlDir, ProbeParams, probe_argv};
use common::{PATIENT, Tools, tempdir, tools, wait_for_pids};

/// The fake. Each call is one of: `check` (the master is up unless `down` exists), `connect`,
/// `exit`, `poll` (a connection of its own) or `reboot`, and is recorded by that name.
fn fake(t: &Tools, dir: &Path, reboot: &str, poll: &str) -> PathBuf {
    t.script(
        dir,
        "ssh-fake",
        &format!(
            r#"case " $* " in
  *" -O check "*) [ -e '@dir@/down' ] && exit 255; exit 0 ;;
  *" -O exit "*) kind=exit ;;
  *ControlPath=none*) kind=poll ;;
  *" true "*) kind=connect ;;
  *) kind=reboot ;;
esac
printf '%s\n' "$@" >> "@dir@/argv.$kind"
printf x >> "@dir@/count.$kind"
case $kind in
  connect) echo 'Permission denied (publickey).' >&2; exit 255 ;;
  exit) exit 0 ;;
esac
@cat@ > "@dir@/stdin.$kind"
case $kind in
  reboot)
{reboot}
  ;;
  poll)
{poll}
  ;;
esac"#
        ),
    )
}

const OLD: &str = "printf 'auspex_boot_id=old\\n'";
const NEW: &str = "printf 'auspex_boot_id=new\\n'";

struct Run {
    dir: tempfile::TempDir,
    end: RebootEnd,
    said: Vec<String>,
}

impl Run {
    fn count(&self, kind: &str) -> usize {
        fs::read_to_string(self.dir.path().join(format!("count.{kind}"))).map_or(0, |s| s.len())
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap()
    }
}

struct Plan<'a> {
    reboot: &'a str,
    poll: &'a str,
    wait: Duration,
    deadline: Duration,
    /// Cancel when a line containing this is said.
    cancel_on: Option<&'a str>,
}

impl Default for Plan<'_> {
    fn default() -> Self {
        Self {
            reboot: "",
            poll: NEW,
            wait: PATIENT,
            deadline: PATIENT,
            cancel_on: None,
        }
    }
}

async fn run(plan: Plan<'_>) -> Option<Run> {
    let t = tools(&["cat", "sleep"])?;
    let dir = tempdir();
    let program = fake(&t, dir.path(), plan.reboot, plan.poll);
    Some(run_in(dir, &program, plan, CancellationToken::new()).await)
}

async fn run_in(
    dir: tempfile::TempDir,
    program: &Path,
    plan: Plan<'_>,
    cancel: CancellationToken,
) -> Run {
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    params.deadline = plan.deadline;
    let said = std::sync::Mutex::new(Vec::new());
    let end = reboot(
        &target(),
        &params,
        RebootWait {
            timeout: plan.wait,
            poll: Duration::from_millis(50),
        },
        &cancel,
        &|line| {
            said.lock().unwrap().push(line.to_owned());
            if plan.cancel_on.is_some_and(|on| line.contains(on)) {
                cancel.cancel();
            }
        },
    )
    .await;
    Run {
        dir,
        end,
        said: said.into_inner().unwrap(),
    }
}

fn target() -> Target {
    Target::parse("root@192.0.2.7:2222?Compression=yes").unwrap()
}

#[tokio::test]
async fn the_argv_and_stdin_are_exact_and_a_new_boot_id_is_a_reboot() {
    // The machine is down, then still on the old boot, then back.
    let poll = r"if [ ! -e '@dir@/first' ]; then : > '@dir@/first'; echo 'Connection refused' >&2; exit 255
elif [ ! -e '@dir@/second' ]; then : > '@dir@/second'; printf 'auspex_boot_id=old\n'
else printf 'auspex_boot_id=new\n'; fi";
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    // ssh dies with 255 after the marker: the expected end of a reboot.
    let program = fake(&t, dir.path(), &format!("{OLD}; exit 255"), poll);
    let plan = Plan::default();
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let run = run_in(dir, &program, plan, CancellationToken::new()).await;
    assert_eq!(run.end, RebootEnd::Rebooted);
    assert_eq!((run.count("reboot"), run.count("poll")), (1, 3));
    assert_eq!(run.count("connect"), 0, "the master was up");

    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    let argv = probe_argv(&target(), &params).unwrap();
    assert_eq!(run.read("argv.reboot"), argv.join("\n") + "\n");
    assert_eq!(run.read("stdin.reboot"), REBOOT_SCRIPT);
    let own: Vec<String> = ["-o", "ControlPath=none", "-o", "ControlMaster=no"]
        .map(str::to_owned)
        .into_iter()
        .chain(argv)
        .collect();
    assert_eq!(
        run.read("argv.poll"),
        (own.join("\n") + "\n").repeat(3),
        "a connection of its own each try"
    );
    assert_eq!(run.read("stdin.poll"), BOOT_ID_SCRIPT);
    // The master of the old boot is told to exit, once.
    let exit = run.read("argv.exit");
    assert_eq!(run.count("exit"), 1);
    assert!(exit.contains("-O\nexit\n"), "{exit}");
    assert!(
        exit.contains(&format!("ControlPath={}/%C", cd.as_str())),
        "{exit}"
    );
    assert!(
        run.said[1].contains("has been asked to reboot"),
        "{:?}",
        run.said
    );
}

#[tokio::test]
async fn every_way_ssh_ends_after_the_marker_waits_for_the_machine() {
    for ending in ["exit 0", "exit 255", "exit 143", "kill -TERM $$"] {
        let Some(run) = run(Plan {
            reboot: &format!("{OLD}; {ending}"),
            ..Plan::default()
        })
        .await
        else {
            return;
        };
        assert_eq!(run.end, RebootEnd::Rebooted, "{ending}");
        assert_eq!(run.count("reboot"), 1, "{ending}");
    }
    // ssh hanging on a machine that is going down is cut off at the deadline.
    let Some(run) = run(Plan {
        reboot: &format!("{OLD}; @sleep@ 150"),
        deadline: Duration::from_secs(5),
        ..Plan::default()
    })
    .await
    else {
        return;
    };
    assert_eq!(run.end, RebootEnd::Rebooted);
    assert_eq!(run.count("reboot"), 1);
}

#[tokio::test]
async fn a_machine_that_does_not_come_back_in_time_is_not_back() {
    for (poll, last) in [
        (OLD, "still on the old boot"),
        ("echo 'No route to host' >&2; exit 255", "No route to host"),
    ] {
        let Some(run) = run(Plan {
            reboot: &format!("{OLD}; exit 255"),
            poll,
            wait: Duration::from_secs(2),
            ..Plan::default()
        })
        .await
        else {
            return;
        };
        let RebootEnd::NotBack(why) = &run.end else {
            panic!("{:?}", run.end);
        };
        assert!(why.contains(last), "{why}");
        assert_eq!(run.count("reboot"), 1, "never asked again");
    }
}

#[tokio::test]
async fn a_machine_that_says_no_is_refused_and_not_waited_for() {
    let Some(run) = run(Plan {
        reboot: &format!("{OLD}; echo 'sudo: a password is required' >&2; exit 1"),
        ..Plan::default()
    })
    .await
    else {
        return;
    };
    assert_eq!(
        run.end,
        RebootEnd::Refused {
            code: 1,
            why: "sudo: a password is required".to_owned()
        }
    );
    assert_eq!(
        (run.count("reboot"), run.count("poll"), run.count("exit")),
        (1, 0, 0)
    );
}

#[tokio::test]
async fn without_the_marker_nothing_was_asked() {
    for reboot in [
        "echo 'Connection closed' >&2; exit 255",
        "exit 0",
        "exit 3",
        // A cut marker line is no boot id.
        "printf 'auspex_boot_id=ol'; exit 255",
    ] {
        let Some(run) = run(Plan {
            reboot,
            ..Plan::default()
        })
        .await
        else {
            return;
        };
        assert!(
            matches!(run.end, RebootEnd::NotAsked(_)),
            "{reboot}: {:?}",
            run.end
        );
        assert_eq!((run.count("reboot"), run.count("poll")), (1, 0), "{reboot}");
    }
}

#[tokio::test]
async fn a_connection_that_cannot_be_made_sends_nothing() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    fs::write(dir.path().join("down"), "").unwrap();
    let program = fake(&t, dir.path(), OLD, NEW);
    let run = run_in(dir, &program, Plan::default(), CancellationToken::new()).await;
    let RebootEnd::NotAsked(why) = &run.end else {
        panic!("{:?}", run.end);
    };
    assert!(why.contains("Permission denied"), "{why}");
    assert_eq!((run.count("connect"), run.count("reboot")), (1, 0));
}

#[tokio::test]
async fn a_cancel_before_anything_is_sent_sends_nothing() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = fake(&t, dir.path(), OLD, NEW);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let run = run_in(dir, &program, Plan::default(), cancel).await;
    assert_eq!(run.end, RebootEnd::Cancelled(Asked::No));
    assert_eq!(run.count("reboot"), 0);
}

#[tokio::test]
async fn a_cancel_before_the_marker_does_not_claim_nothing_was_asked() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = fake(
        &t,
        dir.path(),
        "echo $$ > '@dir@/pid'; exec @sleep@ 150",
        NEW,
    );
    let pid = dir.path().join("pid");
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let waiter = std::thread::spawn(move || {
        wait_for_pids(&pid, 1);
        token.cancel();
    });
    let run = run_in(dir, &program, Plan::default(), cancel).await;
    waiter.join().unwrap();
    assert_eq!(run.end, RebootEnd::Cancelled(Asked::Unknown));
    assert_eq!((run.count("reboot"), run.count("poll")), (1, 0));
}

#[tokio::test]
async fn a_cancel_after_the_marker_ends_the_waiting_only() {
    // While ssh is still up, and while the machine is being waited for.
    for (reboot, on) in [
        (format!("{OLD}; exec @sleep@ 150"), "has been asked"),
        (format!("{OLD}; exit 255"), "waiting up to"),
    ] {
        let Some(run) = run(Plan {
            reboot: &reboot,
            poll: OLD,
            cancel_on: Some(on),
            ..Plan::default()
        })
        .await
        else {
            return;
        };
        assert_eq!(run.end, RebootEnd::Cancelled(Asked::Yes), "{on}");
        assert_eq!(run.count("reboot"), 1, "{on}");
    }
}
