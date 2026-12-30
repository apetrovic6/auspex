//! The restart preview against a fake `nix` and a fake `ssh`, which record what they are asked
//! and play the answers. **Nothing here runs the scripts that are sent** (the fake only copies
//! its stdin to a file), and no machine is contacted.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use auspex_domain::fleet::{MachineClass, Target};
use auspex_domain::observe::StorePath;
use auspex_domain::restarts::{ROOT_CHECK_SCRIPT, dry_run_script, parse};
use auspex_effects::clan::{RunParams, Stream};
use auspex_effects::dryrun::{DryRunParams, preview};
use auspex_effects::nix::FlakeRef;
use auspex_effects::ssh::{ControlDir, ProbeParams, probe_argv};
use auspex_effects::{CancellationToken, Cancelled};
use common::{Tools, still_alive_after_wait, tempdir, tools, wait_for_pids};

const SYSTEM: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-sol-26.11";

/// Records its pid and stays.
const HANG: &str = "echo $$ >> '@dir@/pids'; exec @sleep@ 150";

/// What each step of a preview does.
#[derive(Clone, Copy)]
struct Plan {
    root: &'static str,
    build: &'static str,
    copy: &'static str,
    dry: &'static str,
}

const GOOD: Plan = Plan {
    root: "exit 0",
    build: "echo 'these 2 derivations will be built:' >&2; \
            echo /nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-sol-26.11",
    copy: "echo 'copying 3 paths...' >&2",
    dry: "printf 'banner\\n\\nauspex_dry_run\\n'
          echo 'would activate the configuration...'
          printf 'would restart the following units: a\\033[2J.service, sshd.service\\n'
          echo 'something new'",
};

struct Run {
    dir: tempfile::TempDir,
    answer: Result<Result<Vec<String>, String>, Cancelled>,
    said: Vec<(Option<Stream>, String)>,
}

impl Run {
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    fn calls(&self) -> Vec<String> {
        self.read("calls").lines().map(str::to_owned).collect()
    }

    fn why(&self) -> &str {
        self.answer.as_ref().unwrap().as_ref().unwrap_err()
    }
}

fn fakes(t: &Tools, dir: &Path, plan: Plan) -> (PathBuf, PathBuf) {
    let Plan {
        root,
        build,
        copy,
        dry,
    } = plan;
    let ssh = t.script(
        dir,
        "ssh-fake",
        &format!(
            r#"case " $* " in *" -O check "*) exit 0 ;; esac
@cat@ > "@dir@/in"
case $(@cat@ "@dir@/in") in *switch-to-configuration*) kind=dry ;; *) kind=root ;; esac
echo $kind >> '@dir@/calls'
@cat@ "@dir@/in" > "@dir@/stdin.$kind"
printf '%s\n' "$@" > "@dir@/argv.$kind"
printf '%s|%s\n' "${{SSH_ASKPASS_REQUIRE-unset}}" "${{SSH_ASKPASS-unset}}" >> "@dir@/env"
case $kind in
  root) {root} ;;
  dry) {dry} ;;
esac"#
        ),
    );
    let nix = t.script(
        dir,
        "nix-fake",
        &format!(
            r#"echo $1 >> '@dir@/calls'
printf '%s\n' "$@" > "@dir@/argv.$1"
printf '%s\n' "${{NIX_SSHOPTS-unset}}" > "@dir@/sshopts.$1"
printf '%s|%s\n' "${{SSH_ASKPASS_REQUIRE-unset}}" "${{SSH_ASKPASS-unset}}" >> "@dir@/env"
case $1 in
  build) {build} ;;
  copy) {copy} ;;
esac"#
        ),
    );
    (ssh, nix)
}

fn target() -> Target {
    Target::parse("root@sol.example:2222").unwrap()
}

async fn run_as(
    plan: Plan,
    class: MachineClass,
    system_type: &str,
    cancel_at_pid: bool,
) -> Option<Run> {
    let t = tools(&["cat", "sleep", "head"])?;
    let dir = tempdir();
    fs::create_dir(dir.path().join("fleet")).unwrap();
    let (ssh, nix) = fakes(&t, dir.path(), plan);
    let flake = FlakeRef::new(dir.path().join("fleet").to_str().unwrap()).unwrap();
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = ssh.as_os_str();
    params.deadline = common::PATIENT;
    let system = StorePath::new(SYSTEM).unwrap();
    let target = target();
    let params = DryRunParams {
        nix: nix.as_os_str(),
        flake: &flake,
        machine: "sol",
        class,
        system_type: Some(system_type),
        local_system: "x86_64-linux",
        system: &system,
        target: &target,
        ssh: params,
        run: RunParams::new(),
    };
    let said = Mutex::new(Vec::new());
    let cancel = CancellationToken::new();
    let say = |stream, text: &str| said.lock().unwrap().push((stream, text.to_owned()));
    let work = preview(&params, &cancel, &say);
    let answer = if cancel_at_pid {
        let pids = dir.path().join("pids");
        let stop = async {
            let pids = tokio::task::spawn_blocking(move || wait_for_pids(&pids, 1))
                .await
                .unwrap();
            cancel.cancel();
            pids
        };
        let (answer, pids) = tokio::join!(work, stop);
        assert_eq!(still_alive_after_wait(&pids), Vec::<i32>::new());
        answer
    } else {
        work.await
    };
    Some(Run {
        dir,
        answer,
        said: said.into_inner().unwrap(),
    })
}

async fn run(plan: Plan) -> Option<Run> {
    run_as(plan, MachineClass::Nixos, "x86_64-linux", false).await
}

#[tokio::test]
async fn the_machine_is_built_copied_and_tried_in_that_order_with_exactly_these_arguments() {
    let Some(run) = run(GOOD).await else { return };
    assert_eq!(run.calls(), ["root", "build", "copy", "dry"]);
    assert_eq!(run.read("stdin.root"), ROOT_CHECK_SCRIPT);
    let system = StorePath::new(SYSTEM).unwrap();
    assert_eq!(run.read("stdin.dry"), dry_run_script(&system));
    // The word, once, and no other action of the script.
    assert_eq!(run.read("stdin.dry").matches("\" dry-activate ").count(), 1);

    let build = run.read("argv.build");
    let build: Vec<&str> = build.lines().collect();
    assert_eq!(
        build[..4],
        [
            "build",
            "--no-link",
            "--print-out-paths",
            "--no-write-lock-file"
        ]
    );
    assert!(build[4].ends_with("#nixosConfigurations.sol.config.system.build.toplevel"));
    assert_eq!(build.len(), 5);
    assert_eq!(
        run.read("argv.copy").lines().collect::<Vec<_>>(),
        [
            "copy",
            "--to",
            "ssh-ng://root@sol.example",
            "--no-check-sigs",
            SYSTEM
        ]
    );
    assert_eq!(
        run.read("sshopts.copy"),
        "-o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ControlMaster=no \
         -o ControlPath=none -p 2222\n"
    );
    let dir = run.dir.path().join("c");
    let cd = ControlDir::prepare(&dir).unwrap();
    let ssh = probe_argv(&target(), &ProbeParams::new(&cd)).unwrap();
    for kind in ["root", "dry"] {
        assert_eq!(
            run.read(&format!("argv.{kind}"))
                .lines()
                .collect::<Vec<_>>(),
            ssh
        );
    }
    // Nothing can ask for a password.
    assert!(run.read("env").lines().all(|l| l == "never|unset"));
}

#[tokio::test]
async fn the_answer_is_what_the_dry_run_printed_after_its_marker() {
    let Some(run) = run(GOOD).await else { return };
    let lines = run.answer.as_ref().unwrap().as_ref().unwrap();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines.iter().all(|l| !l.contains('\u{1b}') && l != "banner"));
    let parsed = parse(lines).unwrap();
    assert_eq!(parsed.other, ["something new"]);
    assert_eq!(parsed.groups[0].1.len(), 2);
    // The log has what nix and the script said, too.
    for text in ["copying 3 paths...", "something new"] {
        assert!(run.said.iter().any(|(_, t)| t == text), "{text}");
    }
}

#[tokio::test]
async fn nothing_to_do_is_an_answer() {
    let dry = "printf '\\nauspex_dry_run\\nwould activate the configuration...\\n'";
    let Some(run) = run(Plan { dry, ..GOOD }).await else {
        return;
    };
    let lines = run.answer.as_ref().unwrap().as_ref().unwrap();
    assert_eq!(parse(lines).unwrap().groups, Vec::new());
}

#[tokio::test]
async fn every_failure_says_why_and_goes_no_further() {
    let cases: [(Plan, &str, &[&str]); 9] = [
        (
            Plan {
                root: "echo 'sudo: a password is required' >&2; exit 93",
                ..GOOD
            },
            "root cannot be had there without a password: sudo: a password is required",
            &["root"],
        ),
        (
            Plan {
                root: "echo 'ssh: connect to host sol.example: timed out' >&2; exit 255",
                ..GOOD
            },
            "ssh failed: ssh: connect to host sol.example: timed out",
            &["root"],
        ),
        (
            Plan {
                build: "echo 'error: builder failed' >&2; exit 1",
                ..GOOD
            },
            "the build failed: error: builder failed",
            &["root", "build"],
        ),
        (
            Plan {
                build: "echo /nix/store/0123456789abcdfghijklmnpqrsvwxyz-another",
                ..GOOD
            },
            "the build did not give the system the update dialog showed",
            &["root", "build"],
        ),
        (
            Plan {
                copy: "echo 'error: cannot add path' >&2; exit 1",
                ..GOOD
            },
            "the copy to the machine failed: error: cannot add path",
            &["root", "build", "copy"],
        ),
        (
            Plan {
                dry: "printf '\\nauspex_dry_run\\nwould activate the configuration...\\n\
                      Could not acquire lock\\n'; exit 1",
                ..GOOD
            },
            "the dry run failed (status 1): Could not acquire lock",
            &["root", "build", "copy", "dry"],
        ),
        (
            Plan {
                dry: "exit 92",
                ..GOOD
            },
            "the system is not on the machine after the copy",
            &["root", "build", "copy", "dry"],
        ),
        (
            Plan {
                dry: "exit 124",
                ..GOOD
            },
            "passed 120 s on the machine",
            &["root", "build", "copy", "dry"],
        ),
        (
            Plan {
                dry: "echo 'would activate the configuration...'",
                ..GOOD
            },
            "the machine did not run the dry run",
            &["root", "build", "copy", "dry"],
        ),
    ];
    for (plan, why, calls) in cases {
        let Some(run) = run(plan).await else { return };
        assert!(run.why().contains(why), "{why}: {}", run.why());
        assert_eq!(run.calls(), calls, "{why}");
    }
}

#[tokio::test]
async fn a_huge_answer_is_no_preview_and_not_a_cut_one() {
    let dry = "printf '\\nauspex_dry_run\\nwould activate the configuration...\\n'
               @head@ -c 600000 /dev/zero";
    let Some(run) = run(Plan { dry, ..GOOD }).await else {
        return;
    };
    assert!(
        run.why().contains("more than 262144 bytes"),
        "{}",
        run.why()
    );
}

#[tokio::test]
async fn a_mac_and_another_system_are_refused_before_anything_runs() {
    for (class, system, why) in [
        (MachineClass::Darwin, "x86_64-linux", "it is a Mac"),
        (MachineClass::Nixos, "aarch64-linux", "cannot be built here"),
    ] {
        let Some(run) = run_as(GOOD, class, system, false).await else {
            return;
        };
        assert!(run.why().contains(why), "{}", run.why());
        assert_eq!(run.calls(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn cancelling_in_each_phase_leaves_nothing_running_here() {
    for (plan, calls) in [
        (
            Plan {
                build: HANG,
                ..GOOD
            },
            &["root", "build"][..],
        ),
        (Plan { copy: HANG, ..GOOD }, &["root", "build", "copy"]),
        (
            Plan { dry: HANG, ..GOOD },
            &["root", "build", "copy", "dry"],
        ),
    ] {
        let Some(run) = run_as(plan, MachineClass::Nixos, "x86_64-linux", true).await else {
            return;
        };
        assert_eq!(run.answer, Err(Cancelled));
        assert_eq!(run.calls(), calls);
        // Only the dry run can go on, on the machine, and that is said.
        let said = run
            .said
            .iter()
            .any(|(_, t)| t.contains("may go on on the machine"));
        assert_eq!(said, calls.len() == 4);
    }
}
