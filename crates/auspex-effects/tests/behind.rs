//! The count of commits behind, against real `git` in temporary repositories, and a fake one for
//! what needs a `git` that hangs. No network and no real fleet.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use auspex_domain::behind::{BehindAnswer, BehindUnknown, CommitsBehind, DeployedCommit};
use auspex_effects::behind::commits_behind;
use auspex_effects::cache::GitParams;
use auspex_effects::nix::FlakeRef;
use auspex_effects::{CancellationToken, Cancelled};
use common::{Tools, still_alive_after_wait, tempdir, tools, wait_for_pids};

const SOME_ID: &str = "0123456789abcdef0123456789abcdef01234567";

/// A real `git` that cannot see this user's configuration. The product drops the
/// `GIT_CONFIG_*` variables of its own environment, so they are set in a wrapper.
struct Git {
    tools: Tools,
    dir: tempfile::TempDir,
    program: PathBuf,
}

fn git() -> Option<Git> {
    let tools = tools(&["git", "touch"])?;
    let dir = tempdir();
    let program = tools.script(
        dir.path(),
        "git-isolated",
        "HOME='@dir@' XDG_CONFIG_HOME='@dir@' GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
         exec @git@ \"$@\"",
    );
    Some(Git {
        tools,
        dir,
        program,
    })
}

impl Git {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Runs git to set a test up; returns its output without the newline.
    fn run(&self, dir: &Path, args: &[&str]) -> String {
        let out = Command::new(&self.program)
            .current_dir(dir)
            .args(["-c", "user.name=auspex", "-c", "user.email=auspex@invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// An empty repository `name` on branch `main`.
    fn init(&self, name: &str) -> PathBuf {
        let repo = self.path(name);
        self.run(self.dir.path(), &["init", "-q", "-b", "main", name]);
        repo
    }

    /// An empty commit; returns its id.
    fn commit(&self, repo: &Path, message: &str) -> String {
        self.run(repo, &["commit", "-q", "--allow-empty", "-m", message]);
        self.run(repo, &["rev-parse", "HEAD"])
    }

    async fn ask(&self, repo: &Path, revision: &str) -> BehindAnswer {
        let mut params = common::patient_git();
        params.program = self.program.as_os_str();
        ask(&params, repo, revision).await
    }
}

async fn ask(params: &GitParams<'_>, repo: &Path, revision: &str) -> BehindAnswer {
    ask_whole(params, repo, revision).await.map(|mut c| {
        c.head.clear();
        c
    })
}

async fn ask_whole(params: &GitParams<'_>, repo: &Path, revision: &str) -> BehindAnswer {
    commits_behind(
        params,
        &FlakeRef::new(repo.to_str().unwrap()).unwrap(),
        &DeployedCommit::parse(revision).unwrap(),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

/// An answer as [`ask`] gives it: the `HEAD` it was counted against is checked in one test.
const fn counts(behind: u64, not_in_head: u64) -> CommitsBehind {
    CommitsBehind {
        behind,
        not_in_head,
        dirty: false,
        head: String::new(),
    }
}

#[tokio::test]
async fn up_to_date_behind_diverged_and_dirty() {
    let Some(g) = git() else { return };
    let repo = g.init("fleet");
    let first = g.commit(&repo, "one");
    let second = g.commit(&repo, "two");
    let third = g.commit(&repo, "three");
    assert_eq!(g.ask(&repo, &third).await, Ok(counts(0, 0)));
    assert_eq!(g.ask(&repo, &first).await, Ok(counts(2, 0)));
    let mut params = common::patient_git();
    params.program = g.program.as_os_str();
    let whole = ask_whole(&params, &repo, &first).await.unwrap();
    assert_eq!(whole.head, third, "what the counts were taken against");
    assert_eq!(g.ask(&repo, &second).await, Ok(counts(1, 0)));
    assert_eq!(
        g.ask(&repo, &format!("{first}-dirty")).await,
        Ok(CommitsBehind {
            behind: 2,
            not_in_head: 0,
            dirty: true,
            head: String::new()
        })
    );
    // Uncommitted changes in the checkout are not commits.
    fs::write(repo.join("untracked"), "x").unwrap();
    assert_eq!(g.ask(&repo, &third).await, Ok(counts(0, 0)));

    // A side branch HEAD does not have.
    g.run(&repo, &["checkout", "-q", "-b", "side", &first]);
    g.commit(&repo, "side one");
    let side = g.commit(&repo, "side two");
    g.run(&repo, &["checkout", "-q", "main"]);
    assert_eq!(g.ask(&repo, &side).await, Ok(counts(2, 2)));
    // HEAD older than what is deployed.
    g.run(&repo, &["checkout", "-q", "--detach", &first]);
    assert_eq!(g.ask(&repo, &third).await, Ok(counts(0, 2)));
    // Merged: the merge and both of the side's commits are new to the old main.
    g.run(&repo, &["checkout", "-q", "main"]);
    g.run(&repo, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
    assert_eq!(g.ask(&repo, &third).await, Ok(counts(3, 0)));
    assert_eq!(g.ask(&repo, &side).await, Ok(counts(3, 0)));
}

#[tokio::test]
async fn a_nested_flake_counts_every_commit() {
    let Some(g) = git() else { return };
    let repo = g.init("fleet");
    fs::create_dir(repo.join("nested")).unwrap();
    fs::write(repo.join("nested/flake.nix"), "{ outputs = _: {}; }\n").unwrap();
    g.run(&repo, &["add", "nested/flake.nix"]);
    let first = g.commit(&repo, "one");
    g.commit(&repo, "outside the flake");
    assert_eq!(g.ask(&repo.join("nested"), &first).await, Ok(counts(1, 0)));
}

#[tokio::test]
async fn what_cannot_be_counted_says_why() {
    let Some(g) = git() else { return };
    let repo = g.init("fleet");
    let first = g.commit(&repo, "one");
    let second = g.commit(&repo, "two");

    assert_eq!(
        g.ask(&repo, SOME_ID).await,
        Err(BehindUnknown::NotInCheckout)
    );
    // A tree is an object, but not a commit.
    let tree = g.run(&repo, &["rev-parse", concat!("HEAD^{", "tree}")]);
    assert_eq!(g.ask(&repo, &tree).await, Err(BehindUnknown::NotInCheckout));
    // A branch whose name looks like an id is not the commit asked for.
    let name = "b".repeat(64);
    g.run(&repo, &["branch", &name, &first]);
    assert_eq!(g.ask(&repo, &name).await, Err(BehindUnknown::NotInCheckout));

    // Shallow: the commit is there, and the count would be too small.
    let url = format!("file://{}", repo.display());
    g.run(
        g.dir.path(),
        &["clone", "-q", "--depth", "1", &url, "shallow"],
    );
    let shallow = g.path("shallow");
    assert_eq!(g.ask(&shallow, &second).await, Err(BehindUnknown::Shallow));
    assert_eq!(g.ask(&shallow, &first).await, Err(BehindUnknown::Shallow));

    let plain = g.path("plain");
    fs::create_dir(&plain).unwrap();
    let answer = g.ask(&plain, &first).await;
    assert!(
        matches!(&answer, Err(BehindUnknown::NotARepository(why)) if why.contains("git rev-parse")),
        "{answer:?}"
    );
    let answer = commits_behind(
        &GitParams::new(),
        &FlakeRef::new("github:example/fleet").unwrap(),
        &DeployedCommit::parse(&first).unwrap(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        matches!(&answer, Err(BehindUnknown::NotARepository(why)) if why.contains("not a local")),
        "{answer:?}"
    );

    // No commit yet, so there is no HEAD to count to.
    let empty = g.init("empty");
    let answer = g.ask(&empty, SOME_ID).await;
    assert_eq!(answer, Err(BehindUnknown::NoHead));
    // git missing altogether.
    let mut params = GitParams::new();
    let missing = g.path("no-such-git");
    params.program = missing.as_os_str();
    let answer = ask(&params, &repo, &first).await;
    assert!(
        matches!(&answer, Err(BehindUnknown::Git(why)) if why.contains("git rev-parse")),
        "{answer:?}"
    );
}

/// A partial clone fetches an object it lacks the moment one is asked for. Looking at the fleet
/// must not: the remote's `upload-pack` leaves a mark when anything reaches it.
#[tokio::test]
async fn no_remote_is_contacted_for_a_missing_commit() {
    let Some(g) = git() else { return };
    let origin = g.init("origin");
    g.run(&origin, &["config", "uploadpack.allowFilter", "true"]);
    g.run(
        &origin,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    g.commit(&origin, "one");
    let url = format!("file://{}", origin.display());
    g.run(
        g.dir.path(),
        &["clone", "-q", "--filter=blob:none", &url, "partial"],
    );
    let partial = g.path("partial");
    let newer = g.commit(&origin, "two");
    let mark = g.path("contacted");
    let upload = g.tools.script(
        g.dir.path(),
        "upload-pack",
        "@touch@ '@dir@/contacted'\nexec @git@ upload-pack \"$@\"",
    );
    g.run(
        &partial,
        &[
            "config",
            "remote.origin.uploadpack",
            upload.to_str().unwrap(),
        ],
    );

    assert_eq!(
        g.ask(&partial, &newer).await,
        Err(BehindUnknown::NotInCheckout)
    );
    assert!(!mark.exists(), "the remote was contacted");
    // The control: an unguarded git does fetch it from there, so the check above could fail.
    g.run(&partial, &["cat-file", "-e", &newer]);
    assert!(mark.exists(), "the setup would never have fetched");
}

/// The environment and the arguments, as git sees them.
#[tokio::test]
async fn the_commands_are_constant_but_for_the_id_and_kept_off_the_network() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let program = t.script(
        dir.path(),
        "git",
        &format!(
            "printf '%s\\n' \"$*\" >> '@dir@/argv'\n\
             printf '%s|%s|%s|%s\\n' \"$GIT_NO_LAZY_FETCH\" \"${{GIT_ALLOW_PROTOCOL-unset}}\" \
             \"$GIT_NO_REPLACE_OBJECTS\" \"$GIT_GRAFT_FILE\" >> '@dir@/env'\n\
             case \" $* \" in\n\
             *--is-shallow-repository*) echo false;;\n\
             *--verify*) echo {SOME_ID};;\n\
             *rev-list*) printf '1\\t2\\n';;\n\
             esac"
        ),
    );
    let mut params = common::patient_git();
    params.program = program.as_os_str();
    assert_eq!(ask(&params, dir.path(), SOME_ID).await, Ok(counts(2, 1)));
    let lines = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap();
    assert_eq!(
        lines("argv"),
        format!(
            "-c core.fsmonitor=false rev-parse --is-shallow-repository\n\
             -c core.fsmonitor=false rev-parse --verify --quiet {SOME_ID}^{{commit}}\n\
             -c core.fsmonitor=false rev-parse --verify --quiet HEAD^{{commit}}\n\
             -c core.fsmonitor=false rev-list --count --left-right {SOME_ID}...{SOME_ID} --\n"
        )
    );
    assert_eq!(lines("env"), "1||1|/dev/null\n".repeat(4));

    // Output that is not two counts is not read as one.
    let program = t.script(
        dir.path(),
        "git-odd",
        &format!(
            "case \" $* \" in\n\
             *--is-shallow-repository*) echo false;;\n\
             *--verify*) echo {SOME_ID};;\n\
             *rev-list*) echo 3;;\n\
             esac"
        ),
    );
    params.program = program.as_os_str();
    let answer = ask(&params, dir.path(), SOME_ID).await;
    assert!(
        matches!(&answer, Err(BehindUnknown::Git(why)) if why.contains("two counts")),
        "{answer:?}"
    );
}

/// Each command is inside its own timeout, and together they are past the one budget.
#[tokio::test]
async fn the_whole_look_has_one_budget() {
    let Some(t) = tools(&["sleep"]) else { return };
    let dir = tempdir();
    let program = t.script(
        dir.path(),
        "git",
        &format!(
            "@sleep@ 2\n\
             case \" $* \" in\n\
             *--is-shallow-repository*) echo false;;\n\
             *--verify*) echo {SOME_ID};;\n\
             *rev-list*) printf '0\\t0\\n';;\n\
             esac"
        ),
    );
    let mut params = GitParams::new();
    params.program = program.as_os_str();
    params.timeout = Duration::from_secs(5);
    let answer = ask(&params, dir.path(), SOME_ID).await;
    assert_eq!(
        answer,
        Err(BehindUnknown::Git(
            "counting commits timed out after 5s".to_owned()
        ))
    );
}

#[tokio::test]
async fn a_hung_git_times_out_and_a_cancelled_one_is_killed_and_reaped() {
    let Some(t) = tools(&["sleep"]) else { return };
    let hang = |dir: &Path| {
        t.script(
            dir,
            "git",
            &format!(
                "printf '%s\\n' $$ >> '@dir@/pids'\n@sleep@ {} &\n\
                 printf '%s\\n' $! >> '@dir@/pids'\nwait",
                common::OUTLIVES_PATIENT
            ),
        )
    };
    // The deadline grows until the fake got as far as writing both pids (AUS-47).
    let (why, took, pids) = common::grown(Duration::from_millis(300), async |timeout| {
        let dir = tempdir();
        let program = hang(dir.path());
        let mut params = GitParams::new();
        params.program = program.as_os_str();
        params.timeout = timeout;
        let started = Instant::now();
        let why = ask(&params, dir.path(), SOME_ID).await.unwrap_err();
        let took = started.elapsed();
        let pids: Vec<i32> = fs::read_to_string(dir.path().join("pids"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
        (pids.len() >= 2).then_some((why, took, pids))
    })
    .await;
    assert!(why.to_string().contains("timed out"), "{why}");
    assert!(took < common::PATIENT, "{took:?}");
    assert_eq!(still_alive_after_wait(&pids), Vec::<i32>::new());

    let dir = tempdir();
    let program = hang(dir.path());
    let pids = dir.path().join("pids");
    let cancel = CancellationToken::new();
    let canceller = {
        let (cancel, pids) = (cancel.clone(), pids.clone());
        tokio::task::spawn_blocking(move || {
            let p = wait_for_pids(&pids, 2);
            cancel.cancel();
            p
        })
    };
    let mut params = common::patient_git();
    params.program = program.as_os_str();
    let answer = commits_behind(
        &params,
        &FlakeRef::new(dir.path().to_str().unwrap()).unwrap(),
        &DeployedCommit::parse(SOME_ID).unwrap(),
        &cancel,
    )
    .await;
    assert_eq!(answer, Err(Cancelled));
    let spawned = canceller.await.unwrap();
    assert_eq!(still_alive_after_wait(&spawned), Vec::<i32>::new());
}

/// Replace refs and `info/grafts` give a commit other parents. A count over those says
/// "diverged" about a history that is linear.
#[tokio::test]
async fn rewritten_history_is_counted_as_it_was_committed() {
    let Some(g) = git() else { return };
    for (name, rewrite) in [("replaced", true), ("grafted", false)] {
        let repo = g.init(name);
        let first = g.commit(&repo, "0");
        for n in 1..6 {
            g.commit(&repo, &n.to_string());
        }
        let near = g.run(&repo, &["rev-parse", "HEAD~1"]);
        // `near` loses its parent.
        if rewrite {
            g.run(&repo, &["replace", "--graft", &near]);
        } else {
            fs::create_dir_all(repo.join(".git/info")).unwrap();
            fs::write(repo.join(".git/info/grafts"), format!("{near}\n")).unwrap();
        }
        let range = format!("{first}...HEAD");
        let plain = g.run(&repo, &["rev-list", "--count", "--left-right", &range]);
        assert_eq!(plain, "1\t2", "{name}: the setup rewrites nothing");
        assert_eq!(g.ask(&repo, &first).await, Ok(counts(5, 0)), "{name}");
    }
}

#[tokio::test]
async fn a_head_with_no_commit_is_its_own_answer() {
    let Some(g) = git() else { return };
    let repo = g.init("fleet");
    let first = g.commit(&repo, "one");
    // The commit is here, and HEAD is a branch nothing was committed to.
    g.run(&repo, &["checkout", "-q", "--orphan", "empty"]);
    assert_eq!(g.ask(&repo, &first).await, Err(BehindUnknown::NoHead));
    assert_eq!(g.ask(&repo, SOME_ID).await, Err(BehindUnknown::NoHead));
}

#[tokio::test]
async fn a_reference_with_a_query_is_not_counted_and_says_so() {
    let Some(g) = git() else { return };
    let repo = g.init("fleet");
    let first = g.commit(&repo, "one");
    for query in ["dir=nested", "ref=main"] {
        let reference = format!("git+file://{}?{query}", repo.display());
        let answer = commits_behind(
            &common::patient_git(),
            &FlakeRef::new(&reference).unwrap(),
            &DeployedCommit::parse(&first).unwrap(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(answer, Err(BehindUnknown::Query), "{query}");
    }
}

/// A fake git that answers the shallow check with `shallow` and the verify with `verify`.
async fn ask_fake(t: &Tools, shallow: &str, verify: &str) -> BehindAnswer {
    let dir = tempdir();
    let program = t.script(
        dir.path(),
        "git",
        &format!(
            "case \" $* \" in\n\
             *--is-shallow-repository*) {shallow};;\n\
             *--verify*) {verify};;\n\
             *rev-list*) printf '0\\t0\\n';;\n\
             esac"
        ),
    );
    let mut params = common::patient_git();
    params.program = program.as_os_str();
    ask(&params, dir.path(), SOME_ID).await
}

#[tokio::test]
async fn odd_output_and_other_failures_are_git_failures() {
    let Some(t) = tools(&[]) else { return };
    let found = format!("echo {SOME_ID}");

    let answer = ask_fake(&t, "echo perhaps", &found).await;
    assert!(
        matches!(&answer, Err(BehindUnknown::Git(why)) if why.contains("shallow")),
        "{answer:?}"
    );
    // Only exit 1 says "no such commit".
    let answer = ask_fake(&t, "echo false", "echo 'fatal: broken' >&2; exit 128").await;
    assert!(
        matches!(&answer, Err(BehindUnknown::Git(why)) if why.contains("fatal: broken")),
        "{answer:?}"
    );
    // git's words are cleaned and cut.
    let loud = format!(
        "printf '\\033[2Jfatal: {}\\n' >&2; exit 2",
        "x".repeat(2000)
    );
    let answer = ask_fake(&t, &loud, &found).await;
    let Err(BehindUnknown::Git(why)) = &answer else {
        panic!("{answer:?}");
    };
    assert_eq!(why.chars().count(), 300, "{why}");
    assert!(!why.contains('\u{1b}'), "{why:?}");
}

/// Linux keeps git under its address-space limit; `ulimit -v` is in KiB.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn on_linux_the_commands_run_under_the_memory_limit() {
    let Some(t) = tools(&[]) else { return };
    if common::find_on_path("prlimit").is_none() {
        assert!(!common::in_nix_build(), "prlimit is not on PATH");
        return;
    }
    let found = format!("echo {SOME_ID}");
    let limit = "ulimit -v >&2; exit 2";
    let answer = ask_fake(&t, limit, &found).await;
    let kib = format!(": {}", auspex_effects::cache::GIT_MEMORY_LIMIT >> 10);
    assert!(
        matches!(&answer, Err(BehindUnknown::Git(why)) if why.ends_with(&kib)),
        "{answer:?}"
    );
}
