//! The journal query against a fake `ssh` (a script passed as the program). Nothing here
//! contacts a machine.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use auspex_domain::fleet::Target;
use auspex_domain::journal::{Journal, UnitName, journal_script};
use auspex_effects::journal::{JournalAnswer, STDOUT_CAP, unit_journal};
use auspex_effects::ssh::{ControlDir, ProbeParams, probe_argv};
use auspex_effects::{CancellationToken, Cancelled};
use common::{cleanup, still_alive_after_wait, tempdir, tools, wait_for_pids};

/// A fake ssh over an already-authenticated master. `body` is what the query run does; it
/// first records its argv and stdin.
fn warm_ssh(t: &common::Tools, dir: &Path, body: &str) -> PathBuf {
    t.script(
        dir,
        "ssh-warm",
        &format!(
            r#"for arg; do [ "$arg" = '-O' ] && exit 0; done
printf '%s\n' "$@" > '@dir@/argv'
@cat@ > '@dir@/stdin'
{body}"#
        ),
    )
}

fn unit() -> UnitName {
    UnitName::parse(r"dev-disk-by\x2duuid.mount").unwrap()
}

async fn ask(program: &Path, dir: &Path, deadline: Duration) -> JournalAnswer {
    let cd = ControlDir::prepare(&dir.join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    params.deadline = deadline;
    unit_journal(
        &Target::parse("h").unwrap(),
        &unit(),
        &params,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

const PATIENT: Duration = Duration::from_secs(20);

async fn answer_of(body: &str) -> Option<JournalAnswer> {
    let t = tools(&["cat"])?;
    let dir = tempdir();
    let program = warm_ssh(&t, dir.path(), body);
    Some(ask(&program, dir.path(), PATIENT).await)
}

#[tokio::test]
async fn the_query_is_the_probes_argv_with_the_script_on_stdin() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let program = warm_ssh(&t, dir.path(), "printf 'one\\ntwo\\n'");
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let target = Target::parse("root@192.0.2.7:2222?Compression=yes").unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    let answer = unit_journal(&target, &unit(), &params, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        answer,
        Ok(Journal::Lines {
            lines: vec!["one".to_owned(), "two".to_owned()],
            cut: false,
            partial: false,
        })
    );
    // The unit's name is in the script only, never in argv.
    let argv = fs::read_to_string(dir.path().join("argv")).unwrap();
    assert_eq!(
        argv,
        probe_argv(&target, &params).unwrap().join("\n") + "\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("stdin")).unwrap(),
        journal_script(&unit())
    );
}

#[tokio::test]
async fn past_the_cap_the_newest_lines_are_kept_and_the_cut_is_said() {
    let Some(t) = tools(&["cat", "yes", "head"]) else {
        return;
    };
    let dir = tempdir();
    // More than the cap of old lines, then the newest.
    let program = warm_ssh(
        &t,
        dir.path(),
        &format!(
            "@yes@ {} | @head@ -n 1000\nprintf 'the newest\\n'",
            "o".repeat(STDOUT_CAP / 500)
        ),
    );
    let Ok(Journal::Lines { lines, cut, .. }) = ask(&program, dir.path(), PATIENT).await else {
        panic!("lines");
    };
    assert!(cut);
    assert_eq!(lines.last().unwrap(), "the newest");
    assert!(lines.len() <= 200);
}

#[tokio::test]
async fn one_line_longer_than_the_cap_is_cut_not_lost() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let program = warm_ssh(&t, dir.path(), "@cat@ '@dir@/long'\nprintf '\\n'");
    fs::write(dir.path().join("long"), "x".repeat(STDOUT_CAP + 10)).unwrap();
    let Ok(Journal::Lines { lines, cut, .. }) = ask(&program, dir.path(), PATIENT).await else {
        panic!("lines");
    };
    assert!(cut);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("…x"));
}

#[tokio::test]
async fn stderr_is_capped() {
    let Some(answer) = answer_of(
        "i=0; while [ $i -lt 2000 ]; do printf 'noise noise noise\\n' >&2; i=$((i+1)); done\n\
         printf 'the last word\\n' >&2; exit 1",
    )
    .await
    else {
        return;
    };
    let why = answer.unwrap_err();
    assert!(why.ends_with("the last word"), "{why}");
    assert!(why.len() < 2000, "{}", why.len());
}

#[tokio::test]
async fn a_login_that_sees_nothing_is_a_permission_not_an_empty_journal() {
    let hint = "printf 'Hint: You are currently not seeing messages from other users and the \
                system.\\n' >&2";
    let Some(answer) = answer_of(&format!("{hint}\nprintf -- '-- No entries --\\n'")).await else {
        return;
    };
    assert_eq!(answer, Ok(Journal::Denied));
    let refused = "printf 'No journal files were opened due to insufficient permissions.\\n' >&2\n\
                   exit 1";
    assert_eq!(answer_of(refused).await, Some(Ok(Journal::Denied)));
    assert_eq!(
        answer_of("printf -- '-- No entries --\\n'").await,
        Some(Ok(Journal::Empty))
    );
}

#[tokio::test]
async fn a_failing_query_names_its_exit_and_stderr() {
    let Some(answer) = answer_of("printf 'sh: journalctl: not found\\n' >&2\nexit 127").await
    else {
        return;
    };
    assert_eq!(
        answer,
        Err("journal query exited 127: sh: journalctl: not found".to_owned())
    );
}

#[tokio::test]
async fn a_query_past_its_deadline_is_killed_and_reaped() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = warm_ssh(&t, dir.path(), "echo $$ > '@dir@/pid'\nexec @sleep@ 30");
    let started = Instant::now();
    let answer = ask(&program, dir.path(), Duration::from_millis(700)).await;
    let pids = wait_for_pids(&dir.path().join("pid"), 1);
    let left = still_alive_after_wait(&pids);
    cleanup(&pids);
    assert!(
        answer
            .unwrap_err()
            .starts_with("journal query timed out after 700ms")
    );
    assert!(left.is_empty(), "{left:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn cancelling_kills_and_reaps_the_whole_group() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = warm_ssh(
        &t,
        dir.path(),
        "echo $$ > '@dir@/pid'\n@sleep@ 30 &\necho $! >> '@dir@/pid'\nwait",
    );
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    let cancel = CancellationToken::new();
    let canceller = {
        let cancel = cancel.clone();
        let path = dir.path().join("pid");
        tokio::task::spawn_blocking(move || {
            wait_for_pids(&path, 2);
            cancel.cancel();
        })
    };
    let answer = unit_journal(&Target::parse("h").unwrap(), &unit(), &params, &cancel).await;
    canceller.await.unwrap();
    let pids = wait_for_pids(&dir.path().join("pid"), 2);
    let left = still_alive_after_wait(&pids);
    cleanup(&pids);
    assert_eq!(answer, Err(Cancelled));
    assert!(left.is_empty(), "the group is killed: {left:?}");
}
