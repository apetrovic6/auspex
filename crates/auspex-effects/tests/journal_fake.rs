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
use common::{
    OUTLIVES_PATIENT, PATIENT, assert_within, cleanup, grown, slack, still_alive_after_wait,
    tempdir, tools, wait_for_pids,
};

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
    // The deadline must expire only after the fake wrote its pid: it grows until a run got there.
    let (dir, answer, took, deadline) = grown(Duration::from_millis(700), async |deadline| {
        let dir = tempdir();
        let program = warm_ssh(
            &t,
            dir.path(),
            &format!("echo $$ > '@dir@/pid'\nexec @sleep@ {OUTLIVES_PATIENT}"),
        );
        let started = Instant::now();
        let answer = ask(&program, dir.path(), deadline).await;
        let took = started.elapsed();
        let ready = fs::read_to_string(dir.path().join("pid")).is_ok_and(|s| s.ends_with('\n'));
        ready.then_some((dir, answer, took, deadline))
    })
    .await;
    let pids = wait_for_pids(&dir.path().join("pid"), 1);
    let left = still_alive_after_wait(&pids);
    cleanup(&pids);
    let why = answer.unwrap_err();
    assert!(
        why.starts_with(&format!("journal query timed out after {deadline:?}")),
        "{why}"
    );
    assert!(left.is_empty(), "{left:?}");
    assert_within(
        took,
        deadline + slack(),
        "a journal query ends at its own deadline",
    );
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
    params.deadline = PATIENT;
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

/// The hint comes before whatever happens next for a login outside the groups; so do the
/// warnings. A failure after either keeps its own words.
#[tokio::test]
async fn a_failure_after_a_hint_or_a_warning_is_not_a_permission() {
    for said in [
        "Hint: You are currently not seeing messages from other users and the system.",
        "Warning: some journal files were not opened due to insufficient permissions.",
    ] {
        let Some(answer) = answer_of(&format!(
            "printf 'one entry\\n'\nprintf '{said}\\nFailed to iterate through journal: Bad message\\n' >&2\nexit 1"
        ))
        .await
        else {
            return;
        };
        let why = answer.unwrap_err();
        assert!(why.starts_with("journal query exited 1: "), "{why}");
        assert!(why.ends_with("Bad message"), "{why}");
    }
}

#[tokio::test]
async fn sshs_own_255_is_a_failure_whatever_its_stderr_says() {
    let Some(answer) = answer_of(
        "printf 'No journal files were opened due to insufficient permissions.\\n' >&2\nexit 255",
    )
    .await
    else {
        return;
    };
    let why = answer.unwrap_err();
    assert!(why.starts_with("journal query exited 255"), "{why}");
}

#[tokio::test]
async fn output_held_open_past_the_exit_is_not_shown_as_the_whole_journal() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = warm_ssh(
        &t,
        dir.path(),
        "printf 'only the start\\n'\n@sleep@ 30 &\necho $! > '@dir@/pid'",
    );
    let answer = ask(&program, dir.path(), PATIENT).await;
    let pids = wait_for_pids(&dir.path().join("pid"), 1);
    cleanup(&pids);
    let why = answer.unwrap_err();
    assert!(why.contains("not read to the end"), "{why}");
}

#[tokio::test]
async fn a_connection_that_fails_is_the_answer_and_no_query_runs() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    // No master, the connection is refused; a query run anyway would succeed.
    let program = t.script(
        dir.path(),
        "ssh-refused",
        r#"for arg; do
  case "$arg" in
    -O) exit 255;;
    true) echo 'Permission denied (publickey).' >&2; exit 255;;
  esac
done
echo run > '@dir@/ran'
echo 'an entry'"#,
    );
    let why = ask(&program, dir.path(), PATIENT).await.unwrap_err();
    assert!(why.contains("Permission denied (publickey)."), "{why}");
    assert!(!dir.path().join("ran").exists());
}

/// The body of [`the_journal_query_never_prompts`], run in a child test process whose
/// environment has `SSH_ASKPASS` set, as `ssh.rs` does for the probe. Does nothing unless
/// started that way.
#[tokio::test]
async fn the_journal_query_never_prompts_inner() {
    if std::env::var_os("AUSPEX_TEST_ASKPASS_INNER").is_none() {
        return;
    }
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let program = warm_ssh(
        &t,
        dir.path(),
        "printf '%s|%s\\n' \"${SSH_ASKPASS_REQUIRE-unset}\" \"${SSH_ASKPASS-unset}\" > '@dir@/env'\n\
         if (exec 3</dev/tty) 2>/dev/null; then echo tty > '@dir@/tty'; fi\n\
         echo 'an entry'",
    );
    ask(&program, dir.path(), PATIENT).await.unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("env")).unwrap(),
        "never|unset\n",
        "SSH_ASKPASS_REQUIRE=never, SSH_ASKPASS removed"
    );
    assert!(!dir.path().join("tty").exists(), "a session of its own");
}

#[test]
fn the_journal_query_never_prompts() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_journal_query_never_prompts_inner",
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
