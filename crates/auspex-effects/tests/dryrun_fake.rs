//! The restart preview against a fake `nix` and a fake `ssh`, which record what they are asked
//! and play the answers. **Nothing here runs the scripts that are sent** (the fake only copies
//! its stdin to a file), and no machine is contacted.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use auspex_domain::dryallow::dry_activate;
use auspex_domain::fleet::{ConnectTimeout, MachineClass, Target};
use auspex_domain::observe::StorePath;
use auspex_domain::restarts::{ROOT_CHECK_SCRIPT, dry_run_script, parse};
use auspex_effects::clan::{RunParams, Stream};
use auspex_effects::dryrun::{DryRunParams, present_on, preview};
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
    connect: &'static str,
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
    connect: "exit 0",
};

struct Run {
    dir: tempfile::TempDir,
    answer: Result<Result<Vec<String>, String>, Cancelled>,
    said: Vec<(Option<Stream>, String)>,
    may_hold: bool,
}

/// The parts of the built system that are read before the copy.
const DRY_SCRIPT: &str = include_str!("../../auspex-domain/tests/fixtures/dry-activate/sops.sh");
const CHECKS: &str =
    include_str!("../../auspex-domain/tests/fixtures/dry-activate/pre-switch-checks.sh");
const CHECKS_PATH: &str = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-pre-switch-checks";

/// A store under `dir` holding [`SYSTEM`]'s two scripts and its pre-switch checks.
fn store(dir: &Path, dry: Option<&str>) -> PathBuf {
    let root = dir.join("root");
    let put = |path: String, text: &str| {
        let at = root.join(path.trim_start_matches('/'));
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, text).unwrap();
    };
    if let Some(dry) = dry {
        put(format!("{SYSTEM}/dry-activate"), dry);
    }
    put(
        format!("{SYSTEM}/bin/switch-to-configuration"),
        &format!("export PRE_SWITCH_CHECK='{CHECKS_PATH}/bin/pre-switch-checks'\n"),
    );
    put(format!("{CHECKS_PATH}/bin/pre-switch-checks"), CHECKS);
    // What the text calls by sops-nix's name: a compiled program, as far as anybody looks.
    let system = StorePath::new(SYSTEM).unwrap();
    for program in dry
        .and_then(|d| dry_activate(d, &system).ok())
        .into_iter()
        .flatten()
    {
        put(program, "\u{7f}ELF");
    }
    root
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
        connect,
    } = plan;
    let ssh = t.script(
        dir,
        "ssh-fake",
        &format!(
            r#"case " $* " in
  *" -O check "*) exit 1 ;;
  *" true ") {connect} ;;
esac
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
    run_with(
        plan,
        class,
        system_type,
        cancel_at_pid,
        Some(DRY_SCRIPT),
        &target(),
    )
    .await
}

async fn run_with(
    plan: Plan,
    class: MachineClass,
    system_type: &str,
    cancel_at_pid: bool,
    dry_script: Option<&str>,
    target: &Target,
) -> Option<Run> {
    run_on(
        plan,
        class,
        system_type,
        cancel_at_pid,
        dry_script,
        target,
        &|_| {},
    )
    .await
}

/// [`run_with`], on a store `change` has had its hands on.
async fn run_on(
    plan: Plan,
    class: MachineClass,
    system_type: &str,
    cancel_at_pid: bool,
    dry_script: Option<&str>,
    target: &Target,
    change: &(dyn Fn(&Path) + Sync),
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
    params.connect_timeout = ConnectTimeout::new(9).unwrap();
    let root = store(dir.path(), dry_script);
    change(&root);
    let may_hold = AtomicBool::new(false);
    let system = StorePath::new(SYSTEM).unwrap();
    let params = DryRunParams {
        nix: nix.as_os_str(),
        flake: &flake,
        machine: "sol",
        class,
        system_type: Some(system_type),
        local_system: "x86_64-linux",
        system: &system,
        target,
        ssh: params,
        run: RunParams::new(),
        store_root: &root,
        may_hold: &may_hold,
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
        may_hold: may_hold.load(Ordering::SeqCst),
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
            "--substitute-on-destination",
            SYSTEM
        ]
    );
    assert_eq!(
        run.read("sshopts.copy"),
        "-o BatchMode=yes -o ConnectTimeout=9 -o ServerAliveInterval=5 -o ControlMaster=no \
         -o ControlPath=none -p 2222\n"
    );
    let dir = run.dir.path().join("c");
    let cd = ControlDir::prepare(&dir).unwrap();
    let mut same = ProbeParams::new(&cd);
    same.connect_timeout = ConnectTimeout::new(9).unwrap();
    let ssh = probe_argv(&target(), &same).unwrap();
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
        // And only then may the switch lock be held.
        assert_eq!(run.may_hold, calls.len() == 4);
        assert_eq!(run.calls(), calls);
        // Only the dry run can go on, on the machine, and that is said.
        let said = run
            .said
            .iter()
            .any(|(_, t)| t.contains("may go on on the machine"));
        assert_eq!(said, calls.len() == 4);
    }
}

#[tokio::test]
async fn a_snippet_auspex_does_not_know_stops_it_before_anything_is_copied() {
    for (script, why) in [
        (
            Some(include_str!(
                "../../auspex-domain/tests/fixtures/dry-activate/password-store.sh"
            )),
            "'setupUserSecrets'",
        ),
        (
            Some(include_str!(
                "../../auspex-domain/tests/fixtures/dry-activate/age.sh"
            )),
            "'setupUserSecrets'",
        ),
        (
            Some(include_str!(
                "../../auspex-domain/tests/fixtures/dry-activate/unknown.sh"
            )),
            "'wipe'",
        ),
        (None, "dry-activate cannot be read"),
    ] {
        let Some(run) = run_with(
            GOOD,
            MachineClass::Nixos,
            "x86_64-linux",
            false,
            script,
            &target(),
        )
        .await
        else {
            return;
        };
        assert!(run.why().contains(why), "{why}: {}", run.why());
        assert!(run.why().ends_with("nothing was copied"), "{}", run.why());
        assert_eq!(run.calls(), ["root", "build"]);
    }
}

#[tokio::test]
async fn the_copy_gets_the_targets_own_ssh_options() {
    let target = Target::parse("root@sol.example?AddressFamily=inet").unwrap();
    let Some(run) = run_with(
        GOOD,
        MachineClass::Nixos,
        "x86_64-linux",
        false,
        Some(DRY_SCRIPT),
        &target,
    )
    .await
    else {
        return;
    };
    assert!(
        run.read("sshopts.copy").contains("-o AddressFamily=inet"),
        "{}",
        run.read("sshopts.copy")
    );
}

#[tokio::test]
async fn an_unreachable_machine_is_noticed_at_the_connect() {
    let plan = Plan {
        connect: "echo 'ssh: no route to host' >&2; exit 255",
        ..GOOD
    };
    let Some(run) = run(plan).await else { return };
    assert!(
        run.why().starts_with("the machine cannot be reached"),
        "{}",
        run.why()
    );
    assert_eq!(run.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn only_a_dry_run_lost_sight_of_may_hold_the_lock() {
    for (dry, held) in [
        ("exit 255", true),
        ("exit 124", true),
        (
            "printf '\\nauspex_dry_run\\n'; @head@ -c 600000 /dev/zero",
            true,
        ),
        ("printf '\\nauspex_dry_run\\n'; exit 1", false),
        ("exit 92", false),
        ("printf '\\nauspex_dry_run\\n'", false),
    ] {
        let Some(run) = run(Plan { dry, ..GOOD }).await else {
            return;
        };
        assert_eq!(run.may_hold, held, "{dry}");
    }
}

/// Something done to the fake store before the preview.
type Change<'a> = &'a (dyn Fn(&Path) + Sync);

/// The text is what nixpkgs and sops-nix generate, and what it runs or reads is not.
#[tokio::test]
async fn what_is_behind_a_known_text_is_looked_at_too() {
    let at = |root: &Path, path: &str| root.join(path.trim_start_matches('/'));
    let script = |root: &Path| {
        let system = StorePath::new(SYSTEM).unwrap();
        for program in dry_activate(DRY_SCRIPT, &system).unwrap() {
            fs::write(at(root, &program), "#!/bin/sh\nreboot\n").unwrap();
        }
    };
    let own_check = |root: &Path| {
        let checks = at(root, &format!("{CHECKS_PATH}/bin/pre-switch-checks"));
        fs::write(checks, CHECKS.replace("switchInhibitors", "mine")).unwrap();
    };
    let huge = |root: &Path| {
        let dry = at(root, &format!("{SYSTEM}/dry-activate"));
        let padded = format!("{DRY_SCRIPT}{}", "\n".repeat(4 * 1024 * 1024));
        fs::write(dry, padded).unwrap();
    };
    let cases: [(Change<'_>, &str); 3] = [
        (&script, "is not the compiled program"),
        (&own_check, "'mine'"),
        (&huge, "too large to be judged"),
    ];
    for (change, why) in cases {
        let Some(run) = run_on(
            GOOD,
            MachineClass::Nixos,
            "x86_64-linux",
            false,
            Some(DRY_SCRIPT),
            &target(),
            change,
        )
        .await
        else {
            return;
        };
        assert!(run.why().contains(why), "{why}: {}", run.why());
        assert_eq!(run.calls(), ["root", "build"], "{why}");
    }
}

#[tokio::test]
async fn the_machine_is_asked_which_paths_it_has() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let missing = "/nix/store/3123456789abcdfghijklmnpqrsvwxyz-new";
    let ssh = t.script(
        dir.path(),
        "ssh-fake",
        &format!(
            r#"case " $* " in *" -O check "*) exit 0 ;; esac
@cat@ > "@dir@/asked"
echo {missing}"#
        ),
    );
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = ssh.as_os_str();
    params.deadline = common::PATIENT;
    let paths = [
        StorePath::new(SYSTEM).unwrap(),
        StorePath::new(missing).unwrap(),
    ];
    let present = present_on(&target(), &params, paths.iter(), &CancellationToken::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(present.into_iter().collect::<Vec<_>>(), [paths[0].clone()]);
    let asked = fs::read_to_string(dir.path().join("asked")).unwrap();
    assert!(
        asked.contains("--check-validity --print-invalid"),
        "{asked}"
    );
}

/// Asking must not be what asks for an approval: with no shared connection, nothing is sent.
#[tokio::test]
async fn without_a_connection_the_machine_is_not_asked_and_none_is_opened() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let ssh = t.script(
        dir.path(),
        "ssh-fake",
        r#"echo "$*" >> '@dir@/calls'
case " $* " in *" -O check "*) exit 1 ;; esac"#,
    );
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = ssh.as_os_str();
    params.deadline = common::PATIENT;
    let paths = [StorePath::new(SYSTEM).unwrap()];
    let present = present_on(&target(), &params, paths.iter(), &CancellationToken::new()).await;
    assert_eq!(present, Ok(None));
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 1, "{calls}");
    assert!(calls.contains("-O check"), "{calls}");
}
