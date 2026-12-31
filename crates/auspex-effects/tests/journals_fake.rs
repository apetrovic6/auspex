//! One machine's part of `:journal` against a fake `ssh`. Nothing here contacts a machine.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use auspex_domain::fleet::Target;
use auspex_domain::journals::{Found, HOST_LINES, Since, script, unit_of_word};
use auspex_effects::journal::{STDOUT_CAP, merged_journal};
use auspex_effects::ssh::{ControlDir, ProbeParams};
use auspex_effects::{CancellationToken, Cancelled};
use common::{
    OUTLIVES_PATIENT, PATIENT, cleanup, still_alive_after_wait, tempdir, tools, wait_for_pids,
};

/// A fake ssh over an open master. Each query's stdin is kept; `window` runs for the query with
/// `--since`, `any` for the one without.
fn ssh(t: &common::Tools, dir: &Path, window: &str, any: &str) -> PathBuf {
    t.script(
        dir,
        "ssh",
        &format!(
            r#"for arg; do [ "$arg" = '-O' ] && exit 0; done
in=$(@cat@)
printf '%s\n' "$in" >> '@dir@/stdin'
case "$in" in
*--since=*) {window} ;;
*) {any} ;;
esac"#
        ),
    )
}

async fn ask(program: &Path, dir: &Path, deadline: Duration) -> Result<Found, String> {
    let cd = ControlDir::prepare(&dir.join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    params.deadline = deadline;
    merged_journal(
        &Target::parse("h").unwrap(),
        &unit_of_word("caddy").unwrap(),
        Since::DEFAULT,
        &params,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

async fn answer(window: &str, any: &str) -> Option<(Result<Found, String>, String)> {
    let t = tools(&["cat", "yes", "head"])?;
    let dir = tempdir();
    let program = ssh(&t, dir.path(), window, any);
    let got = ask(&program, dir.path(), PATIENT).await;
    let asked = fs::read_to_string(dir.path().join("stdin")).unwrap();
    Some((got, asked))
}

const ONE: &str = "printf '2026-11-02T10:00:00.000000+00:00 h caddy[1]: hi\\n'";
const NONE: &str = "printf -- '-- No entries --\\n'";

#[tokio::test]
async fn lines_are_one_query() {
    let Some((got, asked)) = answer(ONE, "exit 9").await else {
        return;
    };
    let Ok(Found::Entries { entries, .. }) = got else {
        panic!("{got:?}");
    };
    assert_eq!(entries[0].lines, ["caddy[1]: hi"]);
    let unit = unit_of_word("caddy").unwrap();
    assert_eq!(asked, script(&unit, Some(Since::DEFAULT)));
}

#[tokio::test]
async fn no_lines_no_unit_no_rights_and_no_answer_differ() {
    let Some((quiet, asked)) = answer(NONE, ONE).await else {
        return;
    };
    assert_eq!(quiet, Ok(Found::Quiet));
    let unit = unit_of_word("caddy").unwrap();
    assert_eq!(
        asked,
        script(&unit, Some(Since::DEFAULT)) + &script(&unit, None)
    );
    assert_eq!(answer(NONE, NONE).await.unwrap().0, Ok(Found::Lacks));
    let refused = "printf 'No journal files were opened due to insufficient permissions.\\n' >&2; \
                   exit 1";
    assert_eq!(answer(refused, ONE).await.unwrap().0, Ok(Found::Denied));
    let dead = "printf 'ssh: connection reset\\n' >&2; exit 255";
    assert_eq!(
        answer(dead, ONE).await.unwrap().0,
        Err("journal query exited 255: ssh: connection reset".to_owned())
    );
    let unsure = answer(NONE, dead).await.unwrap().0.unwrap_err();
    assert!(unsure.starts_with("no lines in the window"), "{unsure}");
}

#[tokio::test]
async fn a_huge_hostile_journal_is_cut_and_cleaned() {
    // Over the byte cap of old lines, then more than the line cap, then an escape.
    let window = format!(
        "@yes@ '2026-11-02T09:00:00.000000+00:00 h x: {}' | @head@ -n 1000\n\
         @yes@ '2026-11-02T10:00:00.000000+00:00 h x: new' | @head@ -n 600\n\
         printf '2026-11-02T11:00:00.000000+00:00 h x: \\033[2J\\033]0;t\\007last\\r\\n'",
        "o".repeat(STDOUT_CAP / 500)
    );
    let Some((got, _)) = answer(&window, "exit 9").await else {
        return;
    };
    let Ok(Found::Entries { entries, cut, .. }) = got else {
        panic!("{got:?}");
    };
    assert!(cut);
    assert_eq!(entries.len(), HOST_LINES);
    assert_eq!(entries.last().unwrap().lines, ["x: last"]);
}

#[tokio::test]
async fn a_slow_machine_times_out() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = ssh(
        &t,
        dir.path(),
        &format!("exec @sleep@ {OUTLIVES_PATIENT}"),
        "exit 9",
    );
    let why = ask(&program, dir.path(), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(why.starts_with("journal query timed out after 2s"), "{why}");
}

#[tokio::test]
async fn a_cancelled_query_leaves_no_child() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let program = ssh(
        &t,
        dir.path(),
        &format!("echo $$ > '@dir@/pid'; exec @sleep@ {OUTLIVES_PATIENT}"),
        "exit 9",
    );
    let cd = ControlDir::prepare(&dir.path().join("c")).unwrap();
    let mut params = ProbeParams::new(&cd);
    params.ssh_program = program.as_os_str();
    params.deadline = PATIENT;
    let token = CancellationToken::new();
    let target = Target::parse("h").unwrap();
    let unit = unit_of_word("caddy").unwrap();
    let pid_file = dir.path().join("pid");
    let (got, pids) = tokio::join!(
        merged_journal(&target, &unit, Since::DEFAULT, &params, &token),
        async {
            while !fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n')) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            token.cancel();
            wait_for_pids(&pid_file, 1)
        }
    );
    let left = still_alive_after_wait(&pids);
    cleanup(&pids);
    assert_eq!(got, Err(Cancelled));
    assert_eq!(left, Vec::<i32>::new());
}

/// Said by the second query alone, so it is not taken for "nothing lately".
#[tokio::test]
async fn a_refusal_of_the_second_query_is_a_permission() {
    let refused = "printf 'No journal files were opened due to insufficient permissions.\\n' >&2; \
                   exit 1";
    let Some((got, _)) = answer(NONE, refused).await else {
        return;
    };
    assert_eq!(got, Ok(Found::Denied));
}

/// One limit for both queries: the second has only what the first left, and the answer still
/// says what the first saw.
#[tokio::test]
async fn a_hung_second_query_says_the_window_was_empty() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let hang = format!("exec @sleep@ {OUTLIVES_PATIENT}");
    // The first query takes most of the limit: a limit of its own for the second would show.
    let slow = format!("@sleep@ 2; {NONE}");
    let program = ssh(&t, dir.path(), &slow, &hang);
    let start = std::time::Instant::now();
    let why = ask(&program, dir.path(), Duration::from_secs(3))
        .await
        .unwrap_err();
    let took = start.elapsed();
    assert!(took < Duration::from_millis(4500), "{took:?}");
    assert!(
        why.starts_with("no lines in the window") && why.ends_with("timed out after 3s"),
        "{why}"
    );
}
