//! The vars tab against fake `clan` and `nix` programs: the argv and environment they get, every
//! way they can fail, and that nothing they print beyond names is shown or kept.

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use auspex_core::{Event, VarsState, ViewModel};
use auspex_effects::vars::NAMES_APPLY;
use auspex_tui::backend::{Backend, Real};
use auspex_tui::demo::{self, Demo};
use auspex_tui::keymap::Keymap;
use auspex_tui::log::Log;
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{Tools, alive, render, tempdir, tools};

/// A value-like string the fakes print everywhere but where a name belongs.
const VALUE: &str = "hunter2-value";

struct World {
    dir: tempfile::TempDir,
    fleet: tempfile::TempDir,
    shell: Arc<Shell>,
}

fn world(t: &Tools, clan: &str, nix: &str, timeout: Duration) -> World {
    let dir = tempdir();
    let fleet = tempdir();
    let clan = t.script(dir.path(), "clan", clan);
    let nix = t.script(dir.path(), "nix", nix);
    let real = Real::for_actions(nix.into_os_string(), Some(clan)).with_vars_timeout(timeout);
    let backend = Backend::Demo(Demo {
        real_actions: Some(Box::new(real)),
        ..Demo::default()
    });
    let shell = Shell::new(backend, Log::memory(), Duration::from_secs(120));
    shell.send(Event::Start(auspex_core::Config {
        flake: fleet.path().to_str().unwrap().to_owned(),
        ..demo::config()
    }));
    World { dir, fleet, shell }
}

async fn until(shell: &Arc<Shell>, what: &str, ready: impl Fn(&ViewModel) -> bool) {
    let wait = async {
        while !ready(&shell.view()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    assert!(
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .is_ok(),
        "timed out waiting for {what}"
    );
}

async fn listed(w: &World) {
    until(&w.shell, "the machine list", |v| {
        !v.report.machines.is_empty()
    })
    .await;
}

fn state(v: &ViewModel) -> Option<&VarsState> {
    v.vars.as_ref().map(|t| &t.state)
}

/// Opens the tab on the first machine (alfrost) and waits for its answer.
async fn fetched(w: &World) {
    listed(w).await;
    w.shell.send(Event::Vars);
    until(&w.shell, "the vars", |v| {
        matches!(state(v), Some(VarsState::Read(_) | VarsState::Failed(_)))
    })
    .await;
}

/// The tab at `width`, tall enough for all of it.
fn screen(w: &World, width: u16) -> String {
    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    render(&w.shell.view(), &mut ui, &km, &[], width, 60)
}

/// The tab's own lines: the status bar behind it says `prom: ok` once that answer is in, so
/// nothing about a status is asserted on the screen.
fn tab(w: &World) -> String {
    let view = w.shell.view().vars.expect("the tab is open");
    auspex_tui::vars::lines(&view)
        .into_iter()
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Everything a value could have leaked into.
fn everywhere(w: &World) -> String {
    let view = w.shell.view();
    let log = w.shell.log.lines();
    let output = w.shell.output().window(0, 10_000);
    format!(
        "{view:?}\n{log:?}\n{output:?}\n{}\n{}",
        screen(w, 120),
        screen(w, 40)
    )
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap_or_default()
}

/// The noise a real check prints ahead of its record, a value-like string in it.
const NOISE: &str = "echo '[alfrost] Secret var needs update: hunter2-value' >&2
echo '  - age:hunter2-value (key of user hunter2-value)' >&2
echo 'warning: hunter2-value' >&2
";

fn check(body: &str, code: i32) -> String {
    format!("{NOISE}echo \"Check results for machine '$3': \" >&2\n{body}\nexit {code}")
}

const ALL_VALID: &str = "echo 'All vars are present and valid.' >&2";

const NAMES: &str = r#"echo '{"openssh":{"share":false,"files":["k"]},"root-password":{"share":true,"files":["h"]},"wg":{"share":false,"files":["k"]}}'"#;

#[tokio::test]
async fn the_argv_the_environment_and_the_answer() {
    let Some(t) = tools(&["readlink"]) else {
        return;
    };
    let body = "echo 'Missing secret vars:' >&2
echo '  - wg/k' >&2
echo 'Unfixed secret vars:' >&2
echo '  - root-password/h' >&2
echo 'Invalid generators (outdated invalidation hash):' >&2
echo '  - gone' >&2";
    let clan = format!(
        "for a in \"$@\"; do printf '%s\\n' \"$a\" >> '@dir@/argv'; done
@readlink@ /proc/self/fd/0 > '@dir@/stdin'
echo \"$SSH_ASKPASS_REQUIRE ${{SSH_ASKPASS-unset}}\" > '@dir@/askpass'
read -r pid comm st ppid pgrp rest < /proc/$$/stat
echo \"$pid $pgrp\" > '@dir@/group'
{}",
        check(body, 1)
    );
    let nix =
        format!("for a in \"$@\"; do printf '%s\\n' \"$a\" >> '@dir@/nix-argv'; done\n{NAMES}");
    let w = world(&t, &clan, &nix, Duration::from_secs(60));
    fetched(&w).await;
    let fleet = fs::canonicalize(w.fleet.path()).unwrap();
    let dir = w.dir.path();
    assert_eq!(
        read(dir, "argv").lines().collect::<Vec<_>>(),
        [
            "vars",
            "check",
            "alfrost",
            "--flake",
            fleet.to_str().unwrap()
        ]
    );
    assert_eq!(read(dir, "stdin").trim(), "/dev/null");
    assert_eq!(read(dir, "askpass").trim(), "never unset");
    let group = read(dir, "group");
    let (pid, pgrp) = group.trim().split_once(' ').expect("pid and group");
    assert_eq!(pid, pgrp, "clan leads its own process group");
    let nix_argv = read(dir, "nix-argv");
    let nix_argv: Vec<&str> = nix_argv.lines().collect();
    assert_eq!(
        nix_argv[..7],
        [
            "eval",
            "--json",
            "--impure",
            "--no-write-lock-file",
            "--apply",
            NAMES_APPLY,
            "--"
        ]
    );
    assert!(
        nix_argv[7].ends_with("#nixosConfigurations.alfrost.config.clan.core.vars.generators"),
        "{nix_argv:?}"
    );

    let got = tab(&w);
    for want in [
        "1 missing, 1 needs regeneration, 1 needs re-encryption, 1 unknown",
        "wg: missing",
        "gone: needs regeneration [only in clan's check]",
        "root-password: needs re-encryption [shared]",
        "openssh: unknown",
        "  no value: k",
        "run: clan vars generate alfrost",
        "run: clan vars fix alfrost",
    ] {
        assert!(got.contains(want), "{want}: {got}");
    }
    assert!(!everywhere(&w).contains("hunter2"), "{}", everywhere(&w));
    w.shell.shutdown().await;
}

#[tokio::test]
async fn all_ok_and_no_vars_are_said() {
    let Some(t) = tools(&[]) else { return };
    let w = world(&t, &check(ALL_VALID, 0), NAMES, Duration::from_secs(60));
    fetched(&w).await;
    assert!(tab(&w).contains("all 3 ok"), "{}", tab(&w));
    w.shell.shutdown().await;

    let w = world(
        &t,
        &check(ALL_VALID, 0),
        "echo '{}'",
        Duration::from_secs(60),
    );
    fetched(&w).await;
    assert!(tab(&w).contains("no vars"), "{}", tab(&w));
    w.shell.shutdown().await;
}

#[tokio::test]
async fn a_check_that_fails_or_prints_something_else_makes_nothing_ok() {
    let Some(t) = tools(&[]) else { return };
    let failed = format!("echo 'error: {VALUE}' >&2\necho '{VALUE}'\nexit 1");
    let unknown = check(&format!("echo '{VALUE}' >&2\n{ALL_VALID}"), 0);
    let on_stdout = check(&format!("{ALL_VALID}\necho '{VALUE}'"), 0);
    let flood = check(
        &format!("{ALL_VALID}\ni=0; while [ $i -lt 30000 ]; do echo >&2; i=$((i+1)); done"),
        0,
    );
    for (clan, want) in [
        (failed, "failed (exit 1)"),
        (unknown, "something auspex does not know"),
        (on_stdout, "something auspex does not know"),
        (flood, "does not know"),
    ] {
        let w = world(&t, &clan, NAMES, Duration::from_secs(60));
        fetched(&w).await;
        let got = tab(&w);
        assert!(got.contains(want), "{want}: {got}");
        assert!(got.contains("openssh: unknown"), "{got}");
        assert!(!got.contains(": ok"), "{got}");
        assert!(!everywhere(&w).contains("hunter2"), "{}", everywhere(&w));
        w.shell.shutdown().await;
    }
}

#[tokio::test]
async fn a_failed_listing_leaves_the_problems_and_says_so() {
    let Some(t) = tools(&[]) else { return };
    let clan = check("echo 'Missing public vars:' >&2\necho '  - wg/pub' >&2", 1);
    for (nix, want) in [
        (
            format!("echo 'error: {VALUE}' >&2\nexit 1"),
            "nix eval exited",
        ),
        (format!("echo '{VALUE}'"), "nix printed something"),
    ] {
        let w = world(&t, &clan, &nix, Duration::from_secs(60));
        fetched(&w).await;
        let got = tab(&w);
        for want in [want, "wg: missing", "without the full list"] {
            assert!(got.contains(want), "{want}: {got}");
        }
        assert!(
            !got.contains("[shared]") && !got.contains("only in clan"),
            "{got}"
        );
        assert!(!everywhere(&w).contains("hunter2"), "{}", everywhere(&w));
        w.shell.shutdown().await;
    }
}

#[tokio::test]
async fn hostile_names_reach_the_screen_harmless() {
    let Some(t) = tools(&[]) else { return };
    let nix = r#"echo '{"a\u001b[2J\u202eb":{"share":false,"files":[]},"cd":{"share":false,"files":["e"]}}'"#;
    let clan = check(
        "echo 'Missing secret vars:' >&2\nprintf '  - c\\033[31md/e\\n' >&2",
        1,
    );
    let w = world(&t, &clan, nix, Duration::from_secs(60));
    fetched(&w).await;
    let got = tab(&w);
    assert!(
        got.contains("ab: ok") && got.contains("cd: missing"),
        "{got}"
    );
    assert!(
        !got.contains('\u{1b}') && !got.contains('\u{202e}'),
        "{got:?}"
    );
    w.shell.shutdown().await;
}

/// Writes its pid, says if the one before it was still alive, and hangs with a child.
const HANG: &str = "if [ -e '@dir@/pid' ]; then
  read -r last < '@dir@/pid'
  if kill -0 \"$last\" 2>/dev/null; then echo overlap >> '@dir@/overlap'; fi
fi
@sleep@ 60 &
echo $! >> '@dir@/pids'
echo $$ >> '@dir@/pids'
echo $$ > '@dir@/pid'
wait";

fn pids(dir: &Path) -> Vec<i32> {
    read(dir, "pids")
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

async fn started(w: &World, n: usize) {
    let dir = w.dir.path().to_path_buf();
    until(&w.shell, "clan to start", |_| pids(&dir).len() >= n).await;
}

async fn all_dead(w: &World) {
    let dir = w.dir.path().to_path_buf();
    until(&w.shell, "clan and its child to die", |_| {
        pids(&dir).into_iter().all(|p| !alive(p))
    })
    .await;
}

#[tokio::test]
async fn a_hang_ends_at_the_deadline() {
    let Some(t) = tools(&["sleep"]) else { return };
    let w = world(&t, HANG, NAMES, Duration::from_secs(20));
    fetched(&w).await;
    let got = tab(&w);
    assert!(got.contains("timed out"), "{got}");
    assert!(got.contains("openssh: unknown"), "{got}");
    all_dead(&w).await;
    w.shell.shutdown().await;
}

#[tokio::test]
async fn closing_asking_again_and_moving_kill_it_and_never_two_run() {
    let Some(t) = tools(&["sleep"]) else { return };
    let w = world(&t, HANG, NAMES, Duration::from_secs(60));
    listed(&w).await;
    w.shell.send(Event::Vars);
    started(&w, 2).await;
    w.shell.send(Event::Vars);
    started(&w, 4).await;
    w.shell.send(Event::VarsClose);
    all_dead(&w).await;

    w.shell.send(Event::Vars);
    started(&w, 6).await;
    w.shell.send(Event::MoveDown(1));
    assert_eq!(w.shell.view().vars, None);
    all_dead(&w).await;
    assert_eq!(read(w.dir.path(), "overlap"), "");
    w.shell.shutdown().await;
}

#[tokio::test]
async fn names_with_slashes_and_spaces_are_told_against_nixs_list() {
    let Some(t) = tools(&[]) else { return };
    let nix = r#"echo '{"wifi.a/b":{"share":false,"files":["password"]},"wg":{"share":true,"files":["my key","k"]}}'"#;
    let clan = check(
        "echo 'Missing secret vars:' >&2
echo '  - wifi.a/b/password' >&2
echo '  - wg/my key' >&2
echo 'Invalid generators (outdated invalidation hash):' >&2
echo '  - wg' >&2",
        1,
    );
    let w = world(&t, &clan, nix, Duration::from_secs(60));
    fetched(&w).await;
    assert_eq!(
        tab(&w),
        "2 missing
wg: missing [shared]
  missing or no access: my key
  also needs regeneration
wifi.a/b: missing
  no value: password
run: clan vars generate alfrost"
    );
    // The indent that tells a file from a generator survives the wrapping.
    for width in [40, 120] {
        let got = screen(&w, width);
        assert!(got.contains("│  no value: password"), "{got}");
        assert!(got.contains("│  missing or no access:"), "{got}");
    }
    w.shell.shutdown().await;
}

#[tokio::test]
async fn a_failed_listing_never_says_no_vars() {
    let Some(t) = tools(&[]) else { return };
    let w = world(&t, &check(ALL_VALID, 0), "exit 1", Duration::from_secs(60));
    fetched(&w).await;
    let got = tab(&w);
    assert!(got.contains("clan found nothing wrong"), "{got}");
    assert!(!got.contains("no vars"), "{got}");
    w.shell.shutdown().await;
}

#[tokio::test]
async fn a_cut_list_is_not_a_full_verdict_nor_a_failed_one() {
    let Some(t) = tools(&[]) else { return };
    let many: Vec<String> = (0..=500)
        .map(|i| format!(r#""g{i}":{{"share":true,"files":[]}}"#))
        .collect();
    let nix = format!("echo '{{{}}}'", many.join(","));
    let w = world(&t, &check(ALL_VALID, 0), &nix, Duration::from_secs(60));
    fetched(&w).await;
    let got = tab(&w);
    for want in [
        "only the first 500 generators are listed",
        "the 500 shown are ok",
        "g0: ok [shared]",
    ] {
        assert!(got.contains(want), "{want}: {got}");
    }
    assert!(
        !got.contains("without the full list") && !got.contains("all 500"),
        "{got}"
    );
    w.shell.shutdown().await;
}

#[tokio::test]
async fn output_still_held_open_after_clan_exits_leaves_nothing_ok() {
    let Some(t) = tools(&["setsid", "sleep", "sh"]) else {
        return;
    };
    // A process outside clan's group keeps stderr, past the grace given to read it.
    let body = "echo 'Missing secret vars:' >&2
echo '  - wg/k' >&2
@setsid@ @sh@ -c 'echo $$ >> \"@dir@/held\"; exec @sleep@ 3' &
while [ ! -s '@dir@/held' ]; do @sleep@ 0.02; done";
    let w = world(&t, &check(body, 1), NAMES, Duration::from_secs(60));
    fetched(&w).await;
    let got = tab(&w);
    assert!(got.contains("wg: missing"), "{got}");
    assert!(got.contains("openssh: unknown"), "{got}");
    assert!(got.contains("does not know"), "{got}");
    w.shell.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_names_eval_has_the_evaluations_memory_limit() {
    let Some(t) = tools(&[]) else { return };
    let nix = format!("ulimit -v > '@dir@/limit'\n{NAMES}");
    let w = world(&t, &check(ALL_VALID, 0), &nix, Duration::from_secs(60));
    fetched(&w).await;
    // `Real::for_actions` is given 1024 MiB; `ulimit -v` counts KiB.
    assert_eq!(read(w.dir.path(), "limit").trim(), "1048576");
    w.shell.shutdown().await;
}
