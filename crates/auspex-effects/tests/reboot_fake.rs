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
/// `exit`, `poll` (a connection of its own), `read` (the boot id, before anything is asked) or
/// `reboot`, and is recorded by that name. It tells the last two apart by their stdin, which it
/// only ever copies.
fn fake(t: &Tools, dir: &Path, reboot: &str, poll: &str) -> PathBuf {
    fake_reading(t, dir, OLD, reboot, poll)
}

fn fake_reading(t: &Tools, dir: &Path, read: &str, reboot: &str, poll: &str) -> PathBuf {
    t.script(
        dir,
        "ssh-fake",
        &format!(
            r#"case " $* " in
  *" -O check "*) [ -e '@dir@/down' ] && exit 255; exit 0 ;;
  *" -O exit "*) kind=exit ;;
  *ControlPath=none*) kind=poll ;;
  *" true "*) kind=connect ;;
  *) kind=stdin ;;
esac
case $kind in
  connect) echo 'Permission denied (publickey).' >&2; printf x >> "@dir@/count.$kind"; exit 255 ;;
  exit)
    printf '%s\n' "$@" >> "@dir@/argv.$kind"; printf x >> "@dir@/count.$kind"
    printf '%s|%s\n' "${{SSH_ASKPASS_REQUIRE-unset}}" "${{SSH_ASKPASS-unset}}" >> "@dir@/env"
    [ -e '@dir@/hang' ] && exec @sleep@ 150
    exit 0 ;;
esac
@cat@ > "@dir@/in.$$"
if [ $kind = stdin ]; then
  case $(@cat@ "@dir@/in.$$") in *systemctl*) kind=reboot ;; *) kind=read ;; esac
fi
@cat@ "@dir@/in.$$" > "@dir@/stdin.$kind"
printf '%s\n' "$@" >> "@dir@/argv.$kind"
printf x >> "@dir@/count.$kind"
printf '%s|%s\n' "${{SSH_ASKPASS_REQUIRE-unset}}" "${{SSH_ASKPASS-unset}}" >> "@dir@/env"
case $kind in
  read)
{read}
  ;;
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

const OLD: &str = "printf '\\nauspex_boot_id=00000000-0000-4000-8000-000000000001\\n'";
const NEW: &str = "printf '\\nauspex_boot_id=00000000-0000-4000-8000-000000000002\\n'";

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
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    // The machine is down, then still on the old boot, then back.
    let poll = format!(
        "if [ ! -e '@dir@/first' ]; then : > '@dir@/first'; echo 'Connection refused' >&2; exit 255
elif [ ! -e '@dir@/second' ]; then : > '@dir@/second'; {OLD}
else {NEW}; fi"
    );
    // ssh dies with 255 after the marker: the expected end of a reboot.
    let program = fake(&t, dir.path(), &format!("{OLD}; exit 255"), &poll);
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let run = run_in(dir, &program, Plan::default(), CancellationToken::new()).await;
    assert_eq!(run.end, RebootEnd::Rebooted);
    assert_eq!(
        (run.count("read"), run.count("reboot"), run.count("poll")),
        (1, 1, 3)
    );
    assert_eq!(run.count("connect"), 0, "the master was up");

    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    let argv = probe_argv(&target(), &params).unwrap();
    assert_eq!(run.read("argv.read"), argv.join("\n") + "\n");
    assert_eq!(run.read("stdin.read"), BOOT_ID_SCRIPT);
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
    // The master of the old boot is told to exit, before the wait and once it is back.
    let exit = run.read("argv.exit");
    assert_eq!(run.count("exit"), 2);
    assert!(exit.contains("-O\nexit\n"), "{exit}");
    assert!(
        exit.contains(&format!("ControlPath={}/%C", cd.as_str())),
        "{exit}"
    );
    assert!(run.said[1].contains("it may go ahead"), "{:?}", run.said);
}

/// A target that is literally named `check` is still the one whose master is told to exit.
#[tokio::test]
async fn a_machine_called_check_has_its_master_closed() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = fake(&t, dir.path(), &format!("{OLD}; exit 255"), NEW);
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    params.deadline = PATIENT;
    let end = reboot(
        &Target::parse("check").unwrap(),
        &params,
        RebootWait {
            timeout: PATIENT,
            poll: Duration::from_millis(50),
        },
        &CancellationToken::new(),
        &|_| {},
    )
    .await;
    assert_eq!(end, RebootEnd::Rebooted);
    let exit = fs::read_to_string(dir.path().join("argv.exit")).unwrap();
    assert!(exit.ends_with("--\ncheck\n"), "{exit}");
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
    let down = "echo 'No route to host' >&2; exit 255";
    for (ending, poll, last) in [
        ("exit 0", OLD, "still on the old boot"),
        ("exit 0", down, "No route to host"),
    ] {
        let Some(run) = run(Plan {
            reboot: &format!("{OLD}; {ending}"),
            poll,
            // Room for at least one whole try on a loaded machine.
            wait: Duration::from_secs(6),
            ..Plan::default()
        })
        .await
        else {
            return;
        };
        let RebootEnd::NotBack(why) = &run.end else {
            panic!("{ending}: {:?}", run.end);
        };
        assert!(why.contains(last), "{why}");
        assert_eq!(run.count("reboot"), 1, "never asked again");
    }
}

/// Without the marker, or cut off by auspex or a local signal, nobody can say what was asked.
/// A new boot id is a reboot all the same; none is not "not asked".
#[tokio::test]
async fn an_unclear_end_is_waited_out_and_claims_nothing() {
    for ending in [
        "exit 0".to_owned(),
        "exit 1".to_owned(),
        "exit 3".to_owned(),
        "echo 'Connection closed' >&2; exit 255".to_owned(),
        // A cut marker line is no marker.
        "printf 'auspex_boot_id=0000'; exit 255".to_owned(),
        // sudo hanging until the deadline, and a local ssh killed, after the marker.
        format!("{OLD}; exec @sleep@ 150"),
        format!("{OLD}; kill -TERM $$"),
        // Nothing heard at all.
        "exec @sleep@ 150".to_owned(),
    ] {
        for (poll, back) in [(NEW, true), (OLD, false)] {
            let Some(run) = run(Plan {
                reboot: &ending,
                poll,
                // A machine that is back must not be missed on a loaded one.
                wait: if back {
                    PATIENT
                } else {
                    Duration::from_secs(2)
                },
                deadline: Duration::from_secs(10),
                ..Plan::default()
            })
            .await
            else {
                return;
            };
            if back {
                assert_eq!(run.end, RebootEnd::Rebooted, "{ending}");
            } else {
                assert!(
                    matches!(run.end, RebootEnd::MayHaveBeenAsked(_)),
                    "{ending}: {:?}",
                    run.end
                );
            }
            assert_eq!(run.count("reboot"), 1, "{ending}");
        }
    }
}

/// ssh ended without success: the network may have gone before `systemctl` ran, or `sudo` said
/// no and the status was lost. Whether the old boot answers or nothing does, it is not "asked for".
#[tokio::test]
async fn only_success_says_the_reboot_was_asked_for() {
    let down = "echo 'No route to host' >&2; exit 255";
    for (ending, poll) in [
        ("exit 255", OLD),
        ("exit 143", OLD),
        ("exit 255", down),
        ("exit 143", down),
    ] {
        let Some(run) = run(Plan {
            reboot: &format!("{OLD}; {ending}"),
            poll,
            wait: Duration::from_secs(3),
            ..Plan::default()
        })
        .await
        else {
            return;
        };
        assert!(
            matches!(run.end, RebootEnd::MayHaveBeenAsked(_)),
            "{ending}: {:?}",
            run.end
        );
        assert_eq!(run.count("exit"), 2, "{ending}: closed after the wait too");
    }
}

/// A wait no longer than the pause between tries still asks once.
#[tokio::test]
async fn a_short_wait_still_tries_once() {
    for (wait, poll) in [(1, 5), (1, 1)] {
        let Some(t) = tools(&["cat", "sleep"]) else {
            return;
        };
        let dir = tempdir();
        let program = fake(&t, dir.path(), &format!("{OLD}; exit 0"), NEW);
        let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
        let mut params = ProbeParams::new(&cd);
        params.ssh_program = program.as_os_str();
        params.deadline = PATIENT;
        let end = reboot(
            &target(),
            &params,
            RebootWait {
                timeout: Duration::from_secs(wait),
                poll: Duration::from_secs(poll),
            },
            &CancellationToken::new(),
            &|_| {},
        )
        .await;
        assert_eq!(end, RebootEnd::Rebooted, "{wait} {poll}");
    }
}

/// `ssh -O exit` that hangs holds up a quit only briefly.
#[tokio::test]
async fn a_master_that_will_not_close_does_not_hold_up_a_cancel() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    fs::write(dir.path().join("hang"), "").unwrap();
    let program = fake(&t, dir.path(), &format!("{OLD}; exec @sleep@ 150"), NEW);
    let start = std::time::Instant::now();
    let plan = Plan {
        cancel_on: Some("it may go ahead"),
        ..Plan::default()
    };
    let run = run_in(dir, &program, plan, CancellationToken::new()).await;
    assert_eq!(run.end, RebootEnd::Cancelled(Asked::Unknown));
    assert_eq!(run.count("exit"), 1);
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn a_marker_that_arrives_after_the_exit_still_counts() {
    // The marker has to arrive within the grace the pipes get after the exit, which a loaded
    // machine can miss: a few tries, of which one that reads it is enough.
    let mut end = None;
    for _ in 0..5 {
        let Some(run) = run(Plan {
            reboot: &format!("(@sleep@ 0.05; {OLD}) & exit 0"),
            poll: "echo 'No route to host' >&2; exit 255",
            wait: Duration::from_secs(2),
            ..Plan::default()
        })
        .await
        else {
            return;
        };
        let read = matches!(run.end, RebootEnd::NotBack(_));
        end = Some(run.end);
        if read {
            return;
        }
    }
    panic!("the marker was never read: {end:?}");
}

#[tokio::test]
async fn a_banner_without_a_newline_hides_no_marker() {
    let banner = "printf 'welcome '; ";
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = fake_reading(
        &t,
        dir.path(),
        &format!("{banner}{OLD}"),
        &format!("{banner}{OLD}; exit 255"),
        &format!("{banner}{NEW}"),
    );
    let run = run_in(dir, &program, Plan::default(), CancellationToken::new()).await;
    assert_eq!(run.end, RebootEnd::Rebooted);
}

/// The first read is all that may fail with "not asked" without the script's own word for it.
#[tokio::test]
async fn a_boot_id_that_cannot_be_read_first_sends_no_reboot() {
    for read in [
        "echo 'Connection closed' >&2; exit 255",
        "exit 0",
        "exit 90",
        "printf '\\nauspex_boot_id=junk\\n'",
        "exec @sleep@ 150",
    ] {
        let Some(t) = tools(&["cat", "sleep"]) else {
            return;
        };
        let dir = tempdir();
        let program = fake_reading(&t, dir.path(), read, OLD, NEW);
        let plan = Plan {
            deadline: Duration::from_secs(10),
            ..Plan::default()
        };
        let run = run_in(dir, &program, plan, CancellationToken::new()).await;
        assert!(
            matches!(run.end, RebootEnd::NotAsked(_)),
            "{read}: {:?}",
            run.end
        );
        assert_eq!((run.count("read"), run.count("reboot")), (1, 0), "{read}");
    }
}

#[tokio::test]
async fn the_scripts_own_codes_say_nothing_was_asked() {
    for reboot in ["exit 90".to_owned(), "exit 91".to_owned()] {
        let Some(run) = run(Plan {
            reboot: &reboot,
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

/// An error, or a program that cannot be run, ends at once: no wait.
#[tokio::test]
async fn an_error_or_no_program_is_not_waited_for() {
    for (code, says, ran) in [
        (1, "sudo: a password is required", true),
        (125, "some other error", true),
        (126, "sh: sudo: Permission denied", false),
        // No sudo on the machine.
        (127, "sh: sudo: not found", false),
    ] {
        let Some(run) = run(Plan {
            reboot: &format!("{OLD}; echo '{says}' >&2; exit {code}"),
            ..Plan::default()
        })
        .await
        else {
            return;
        };
        let why = says.to_owned();
        assert_eq!(
            run.end,
            if ran {
                RebootEnd::Errored { code, why }
            } else {
                RebootEnd::Refused { code, why }
            }
        );
        assert_eq!(
            (run.count("reboot"), run.count("poll"), run.count("exit")),
            // An error may still be a machine going down, so its master is closed.
            (1, 0, usize::from(ran))
        );
    }
}

/// A try that hangs ends with the wait, not with the time an approval may take.
#[tokio::test]
async fn a_poll_does_not_outlive_the_wait() {
    let start = std::time::Instant::now();
    let Some(run) = run(Plan {
        reboot: &format!("{OLD}; exit 0"),
        poll: "exec @sleep@ 150",
        wait: Duration::from_secs(2),
        ..Plan::default()
    })
    .await
    else {
        return;
    };
    assert!(matches!(run.end, RebootEnd::NotBack(_)), "{:?}", run.end);
    assert!(
        start.elapsed() < Duration::from_secs(25),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn a_cancel_ends_a_long_pause_between_tries() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = fake(&t, dir.path(), &format!("{OLD}; exit 255"), NEW);
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    params.deadline = PATIENT;
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let start = std::time::Instant::now();
    let end = reboot(
        &target(),
        &params,
        RebootWait {
            timeout: PATIENT,
            poll: Duration::from_secs(40),
        },
        &cancel,
        &|line| {
            if line.contains("waiting up to") {
                let token = token.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    token.cancel();
                });
            }
        },
    )
    .await;
    assert_eq!(end, RebootEnd::Cancelled(Asked::Unknown));
    assert!(
        start.elapsed() < Duration::from_secs(25),
        "{:?}",
        start.elapsed()
    );
}

/// The body of [`no_ssh_of_a_reboot_can_prompt`], in a child test process whose environment has
/// an askpass program. Does nothing unless started that way.
#[tokio::test]
async fn no_ssh_of_a_reboot_can_prompt_inner() {
    if std::env::var_os("AUSPEX_TEST_ASKPASS_INNER").is_none() {
        return;
    }
    let Some(run) = run(Plan {
        reboot: &format!("{OLD}; exit 255"),
        ..Plan::default()
    })
    .await
    else {
        return;
    };
    assert_eq!(run.end, RebootEnd::Rebooted);
    assert_eq!(
        run.read("env"),
        "never|unset\n".repeat(5),
        "read, reboot, close, poll, close"
    );
}

#[test]
fn no_ssh_of_a_reboot_can_prompt() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "no_ssh_of_a_reboot_can_prompt_inner",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("AUSPEX_TEST_ASKPASS_INNER", "1")
        .env("SSH_ASKPASS", "/nonexistent/askpass")
        .env("SSH_ASKPASS_REQUIRE", "force")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("1 passed"), "the inner test ran: {said}");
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
async fn a_cancel_after_the_marker_claims_only_what_ssh_said() {
    for (reboot, on, asked) in [
        // ssh is still up: sudo may yet refuse.
        (
            format!("{OLD}; exec @sleep@ 150"),
            "it may go ahead",
            Asked::Unknown,
        ),
        // Ended with success: it goes ahead.
        (format!("{OLD}; exit 0"), "waiting up to", Asked::Yes),
        // Ended some other way.
        (format!("{OLD}; exit 255"), "waiting up to", Asked::Unknown),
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
        assert_eq!(run.end, RebootEnd::Cancelled(asked), "{reboot}");
        assert_eq!(run.count("reboot"), 1, "{reboot}");
        // Closed once while ssh was still up, and before and after the wait otherwise.
        let closes = if on == "waiting up to" { 2 } else { 1 };
        assert_eq!(run.count("exit"), closes, "{reboot}");
    }
}
