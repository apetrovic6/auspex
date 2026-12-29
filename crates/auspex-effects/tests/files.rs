//! The count of commits touching a machine's files: real `git` in temporary repositories, and a
//! fake `nix-instantiate` that prints what a test gives it. One test asks the real nix whether
//! it still names its files that way. No network and no real fleet.

#![cfg(unix)]

mod common;

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use auspex_domain::behind::DeployedCommit;
use auspex_domain::files::{FilesAnswer, FilesUnknown};
use auspex_domain::fleet::MachineClass;
use auspex_effects::files::{FILES_EXPR, FilesParams, Session, commits_touching_files, files_argv};
use auspex_effects::nix::{EvalMachine, FlakeRef};
use auspex_effects::{CancellationToken, Cancelled};
use common::{
    OUTLIVES_PATIENT, PATIENT, Tools, cleanup, find_on_path, in_nix_build, still_alive_after_wait,
    tempdir, tools, wait_for_pids,
};

/// The source root the fake nix says the fleet is at.
const ROOT: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source";

fn machine(name: &str) -> EvalMachine {
    EvalMachine {
        name: name.to_owned(),
        class: MachineClass::Nixos,
    }
}

/// A repository, a cache, a real `git` that cannot see this user's configuration, and a fake
/// `nix-instantiate`.
struct World {
    tools: Tools,
    dir: tempfile::TempDir,
    repo: PathBuf,
    git: PathBuf,
    nix: PathBuf,
    cache: PathBuf,
}

/// The fake: counts its runs, keeps its arguments, runs `@dir@/before` when there is one,
/// prints `@dir@/stderr` to stderr and answers with the root.
const FAKE_NIX: &str = "
echo run >> '@dir@/runs'
: > '@dir@/argv'
for a in \"$@\"; do printf '%s\\0' \"$a\" >> '@dir@/argv'; done
if [ -f '@dir@/before' ]; then . '@dir@/before'; fi
@cat@ '@dir@/stderr' >&2
printf '[\"/nix/store/x.drv\",\"ROOT\"]\\n'
";

fn world() -> Option<World> {
    let tools = tools(&["git", "cat", "sleep"])?;
    let dir = tempdir();
    let git = tools.script(
        dir.path(),
        "git-isolated",
        "HOME='@dir@' XDG_CONFIG_HOME='@dir@' GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
         exec @git@ \"$@\"",
    );
    let nix = tools.script(dir.path(), "nix", &FAKE_NIX.replace("ROOT", ROOT));
    let repo = dir.path().join("fleet");
    let cache = dir.path().join("cache");
    fs::create_dir(&repo).unwrap();
    let w = World {
        tools,
        dir,
        repo,
        git,
        nix,
        cache,
    };
    w.git(&["init", "-q", "-b", "main"]);
    w.says(&["flake.nix", "mod/a.nix"]);
    Some(w)
}

impl World {
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new(&self.git)
            .current_dir(&self.repo)
            .args(["-c", "user.name=auspex", "-c", "user.email=auspex@invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Writes `path` and commits everything; returns the commit.
    fn commit(&self, path: &str, text: &str) -> String {
        self.write(path, text);
        self.commit_all(path)
    }

    fn commit_all(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// The fake nix names these files of the source, among lines that are not the fleet's.
    fn says(&self, files: &[&str]) {
        let mut text = String::from(
            "evaluating file '\u{ab}nix-internal\u{bb}/derivation-internal.nix'\n\
             warning: something\n\
             evaluating file '/nix/store/other-source/mod/other.nix'\n",
        );
        writeln!(text, "evaluating file '{}/flake.nix'", self.repo.display()).unwrap();
        writeln!(text, "evaluating file '{ROOT}/../escape.nix'").unwrap();
        for f in files {
            writeln!(text, "evaluating file '{ROOT}/{f}'").unwrap();
        }
        fs::write(self.dir.path().join("stderr"), text).unwrap();
    }

    fn params(&self) -> FilesParams<'_> {
        let mut p = FilesParams::new();
        p.program = self.nix.as_os_str();
        p.git = common::patient_git();
        p.git.program = self.git.as_os_str();
        p.cache_dir = Some(&self.cache);
        p.timeout = PATIENT;
        p
    }

    fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    fn runs(&self) -> usize {
        fs::read_to_string(self.dir.path().join("runs")).map_or(0, |s| s.lines().count())
    }

    async fn ask_with(&self, params: &FilesParams<'_>, since: &str, evaluate: bool) -> FilesAnswer {
        commits_touching_files(
            params,
            &FlakeRef::new(self.repo.to_str().unwrap()).unwrap(),
            &machine("luna"),
            (&DeployedCommit::parse(since).unwrap(), &self.head()),
            evaluate,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    async fn ask(&self, since: &str) -> FilesAnswer {
        self.ask_with(&self.params(), since, true).await
    }

    /// The count without the cache, so each call measures.
    async fn fresh(&self, since: &str) -> FilesAnswer {
        let mut p = self.params();
        p.cache_dir = None;
        self.ask_with(&p, since, true).await
    }
}

/// A repository with the flake, an imported module, a data file and another module.
fn fleet(w: &World) -> String {
    w.write("flake.nix", "{}");
    w.write("flake.lock", "{}");
    w.write("mod/a.nix", "1");
    w.write("mod/unused.nix", "1");
    w.write("data.json", "1");
    w.commit_all("base")
}

#[tokio::test]
async fn only_commits_that_touch_an_imported_file_or_the_lock_count() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    assert_eq!(w.fresh(&base).await, Ok(0));
    w.commit("mod/unused.nix", "2");
    w.commit("data.json", "2");
    // Another root's file of the same name is not the fleet's.
    w.commit("mod/other.nix", "1");
    w.commit_all("empty");
    assert_eq!(w.fresh(&base).await, Ok(0));
    w.commit("mod/a.nix", "2");
    w.commit("flake.lock", "{ }");
    // Two of the list in one commit count once.
    w.write("flake.nix", "{ }");
    w.commit("mod/a.nix", "3");
    assert_eq!(w.fresh(&base).await, Ok(3));
    assert_eq!(w.runs(), 3, "one run per listing");
}

#[tokio::test]
async fn renamed_files_count_by_their_new_name_and_deleted_ones_do_not() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    w.git(&["rm", "-q", "mod/unused.nix"]);
    w.commit_all("deleted, and not in the list");
    w.git(&["mv", "data.json", "mod/renamed.nix"]);
    w.commit_all("renamed to a file the machine imports");
    w.git(&["mv", "mod/a.nix", "mod/b.nix"]);
    w.commit_all("renamed away: its old name is not in the current list");
    w.says(&["flake.nix", "mod/renamed.nix", "mod/b.nix"]);
    assert_eq!(w.fresh(&base).await, Ok(2));
}

#[tokio::test]
async fn an_ordinary_merge_does_not_count_and_a_change_made_in_a_merge_does() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    w.git(&["checkout", "-q", "-b", "side"]);
    w.commit("mod/a.nix", "side");
    w.git(&["checkout", "-q", "main"]);
    w.commit("mod/unused.nix", "main");
    w.git(&["merge", "-q", "--no-ff", "-m", "merge", "side"]);
    assert_eq!(
        w.fresh(&base).await,
        Ok(1),
        "the side's commit, not the merge"
    );

    let before = w.git(&["rev-parse", "HEAD"]);
    w.git(&["checkout", "-q", "-b", "other"]);
    w.commit("data.json", "other");
    w.git(&["checkout", "-q", "main"]);
    w.commit("mod/unused.nix", "again");
    w.git(&["merge", "-q", "--no-ff", "--no-commit", "other"]);
    w.commit("mod/a.nix", "changed only in the merge");
    assert_eq!(w.fresh(&before).await, Ok(1), "the merge itself");
}

#[tokio::test]
async fn a_nested_flake_s_lock_is_the_one_beside_it() {
    let Some(w) = world() else { return };
    w.write("nested/flake.nix", "{}");
    w.write("nested/flake.lock", "{}");
    w.write("flake.lock", "{}");
    let base = w.commit_all("base");
    w.commit("flake.lock", "1");
    w.says(&["nested/flake.nix"]);
    let nested = FlakeRef::new(w.repo.join("nested").to_str().unwrap()).unwrap();
    let ask = async || {
        let mut p = w.params();
        p.cache_dir = None;
        commits_touching_files(
            &p,
            &nested,
            &machine("luna"),
            (&DeployedCommit::parse(&base).unwrap(), &w.head()),
            true,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
    };
    assert_eq!(ask().await, Ok(0));
    w.commit("nested/flake.lock", "1");
    assert_eq!(ask().await, Ok(1));
}

#[tokio::test]
async fn a_nix_that_names_no_file_is_unknown_and_never_zero() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    w.commit("mod/a.nix", "2");
    // Lines about other roots only.
    w.says(&[]);
    assert_eq!(w.ask(&base).await, Err(FilesUnknown::Unnamed));
    fs::write(w.dir.path().join("stderr"), "warning: nothing else\n").unwrap();
    assert_eq!(w.ask(&base).await, Err(FilesUnknown::Unnamed));
    // Nothing was cached from either.
    w.says(&["mod/a.nix"]);
    assert_eq!(w.ask(&base).await, Ok(1));
    assert_eq!(w.runs(), 3);
}

#[tokio::test]
async fn a_failed_evaluation_says_why() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    fs::write(
        w.dir.path().join("before"),
        "echo 'error: boom' >&2; exit 1",
    )
    .unwrap();
    let why = w.ask(&base).await.unwrap_err().to_string();
    assert!(why.contains("exited 1") && why.contains("boom"), "{why}");
}

#[tokio::test]
async fn the_caps_give_unknown_not_a_smaller_number() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    w.commit("mod/a.nix", "2");
    let mut p = w.params();
    p.cache_dir = None;
    // `says` names two store files of its own besides the two here.
    p.max_files = 3;
    assert_eq!(
        w.ask_with(&p, &base, true).await,
        Err(FilesUnknown::TooManyFiles)
    );
    p.max_files = 4;
    assert_eq!(w.ask_with(&p, &base, true).await, Ok(1));
    p.max_log_bytes = 20;
    assert_eq!(
        w.ask_with(&p, &base, true).await,
        Err(FilesUnknown::HistoryTooLarge)
    );
}

#[tokio::test]
async fn an_unchanged_checkout_runs_nix_once() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    w.commit("mod/a.nix", "2");
    assert_eq!(w.ask(&base).await, Ok(1));
    assert_eq!(w.ask(&base).await, Ok(1));
    assert_eq!(
        w.ask_with(&w.params(), &base, false).await,
        Ok(1),
        "headless"
    );
    assert_eq!(w.runs(), 1);
    // A commit is a new key.
    w.commit("mod/a.nix", "3");
    assert_eq!(
        w.ask_with(&w.params(), &base, false).await,
        Err(FilesUnknown::NotComputed)
    );
    assert_eq!(w.runs(), 1, "headless never runs nix");
    assert_eq!(w.ask(&base).await, Ok(2));
    assert_eq!(w.runs(), 2);
}

#[tokio::test]
async fn a_tree_written_during_the_run_is_unknown_and_not_stored() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    w.commit("mod/a.nix", "2");
    // Edited and put back: the bytes are the same, the run guard is not.
    let file = w.repo.join("mod/a.nix");
    fs::write(
        w.dir.path().join("before"),
        format!("echo 9 > '{0}'; echo -n 2 > '{0}'", file.display()),
    )
    .unwrap();
    assert_eq!(w.ask(&base).await, Err(FilesUnknown::CheckoutChanged));
    assert_eq!(
        w.ask_with(&w.params(), &base, false).await,
        Err(FilesUnknown::NotComputed),
        "nothing was stored"
    );
    fs::remove_file(w.dir.path().join("before")).unwrap();
    assert_eq!(w.ask(&base).await, Ok(1));
    assert_eq!(w.runs(), 2);
}

/// A fake that starts a child of its own, writes both pids and waits.
fn hang(w: &World) -> PathBuf {
    let pids = w.dir.path().join("pids");
    fs::write(
        w.dir.path().join("before"),
        format!(
            "echo $$ >> '{0}'; '{1}' {OUTLIVES_PATIENT} & echo $! >> '{0}'; wait",
            pids.display(),
            w.tools.get("sleep").display()
        ),
    )
    .unwrap();
    pids
}

#[tokio::test]
async fn the_deadline_kills_the_whole_group() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    let pids = hang(&w);
    let mut p = w.params();
    // Long enough for the fake to start its child on a loaded machine.
    p.timeout = common::scaled(Duration::from_secs(5));
    let why = w.ask_with(&p, &base, true).await.unwrap_err().to_string();
    assert!(why.contains("timed out"), "{why}");
    let pids = wait_for_pids(&pids, 2);
    let left = still_alive_after_wait(&pids);
    cleanup(&left);
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn a_cancel_kills_the_whole_group() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    let pids = hang(&w);
    let params = w.params();
    let flake = FlakeRef::new(w.repo.to_str().unwrap()).unwrap();
    let commit = DeployedCommit::parse(&base).unwrap();
    let luna = machine("luna");
    let cancel = CancellationToken::new();
    let head = w.head();
    let call = commits_touching_files(&params, &flake, &luna, (&commit, &head), true, &cancel);
    let stop = async {
        let pids = pids.clone();
        let found = tokio::task::spawn_blocking(move || wait_for_pids(&pids, 2))
            .await
            .unwrap();
        cancel.cancel();
        found
    };
    let (answer, pids) = tokio::join!(call, stop);
    assert_eq!(answer, Err(Cancelled));
    let left = still_alive_after_wait(&pids);
    cleanup(&left);
    assert!(left.is_empty(), "{left:?}");
}

/// A machine's name is data: it reaches nix as JSON in one `--argstr`, and the expression is
/// constant.
#[test]
fn the_name_is_data_in_the_argv() {
    let nasty = "x\"; builtins.abort \"pwned";
    let flake = FlakeRef::new("git+file:///x").unwrap();
    let argv = files_argv(&flake, &machine(nasty));
    let argv: Vec<_> = argv.iter().map(|a| a.to_str().unwrap()).collect();
    let at = argv.iter().position(|a| *a == "machines").unwrap();
    assert_eq!(argv[at - 1], "--argstr");
    let list: serde_json::Value = serde_json::from_str(argv[at + 1]).unwrap();
    assert_eq!(list[0]["name"], nasty);
    assert_eq!(argv.last(), Some(&FILES_EXPR));
    assert!(!FILES_EXPR.contains("pwned"));
    assert!(argv.contains(&"-v"));
    assert!(argv.contains(&"--impure"), "as the scan");
}

#[tokio::test]
async fn a_head_that_moved_is_unknown_before_during_and_after() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    let counted = w.commit("mod/a.nix", "2");
    w.commit("mod/a.nix", "3");
    let flake = FlakeRef::new(w.repo.to_str().unwrap()).unwrap();
    let commit = DeployedCommit::parse(&base).unwrap();
    let mut p = w.params();
    p.cache_dir = None;
    let ask = async |p: &FilesParams<'_>, head: &str| {
        let luna = machine("luna");
        let cancel = CancellationToken::new();
        commits_touching_files(p, &flake, &luna, (&commit, head), true, &cancel)
            .await
            .unwrap()
    };
    // Since the count.
    assert_eq!(ask(&p, &counted).await, Err(FilesUnknown::CheckoutChanged));
    assert_eq!(w.runs(), 0);
    // While nix ran (no cache key to notice it).
    let head = w.head();
    fs::write(
        w.dir.path().join("before"),
        format!(
            "'{}' -C '{}' -c user.name=a -c user.email=a@invalid commit -q --allow-empty -m x",
            w.git.display(),
            w.repo.display()
        ),
    )
    .unwrap();
    assert_eq!(ask(&p, &head).await, Err(FilesUnknown::CheckoutChanged));
    // While the log was read.
    fs::remove_file(w.dir.path().join("before")).unwrap();
    let late = w.tools.script(
        w.dir.path(),
        "git-late",
        &format!(
            "case \" $* \" in\n\
             *' log '*) '{git}' \"$@\"; '{git}' -c user.name=a -c user.email=a@invalid commit -q --allow-empty -m late;;\n\
             *) exec '{git}' \"$@\";;\n\
             esac",
            git = w.git.display()
        ),
    );
    let head = w.head();
    p.git.program = late.as_os_str();
    assert_eq!(ask(&p, &head).await, Err(FilesUnknown::CheckoutChanged));
}

#[tokio::test]
async fn a_changed_symlink_or_submodule_is_not_a_count() {
    let Some(w) = world() else { return };
    fleet(&w);
    std::os::unix::fs::symlink("a.nix", w.repo.join("mod/link.nix")).unwrap();
    let base = w.commit_all("a link");
    w.commit("mod/a.nix", "2");
    assert_eq!(w.fresh(&base).await, Ok(1));
    fs::remove_file(w.repo.join("mod/link.nix")).unwrap();
    std::os::unix::fs::symlink("unused.nix", w.repo.join("mod/link.nix")).unwrap();
    w.commit_all("the link points elsewhere");
    assert_eq!(w.fresh(&base).await, Err(FilesUnknown::LinkChanged));
    let base = w.head();
    let entry = format!("160000,{base},sm");
    w.git(&["update-index", "--add", "--cacheinfo", &entry]);
    w.git(&["commit", "-q", "-m", "a submodule"]);
    w.git(&["config", "diff.ignoreSubmodules", "all"]);
    assert_eq!(w.fresh(&base).await, Err(FilesUnknown::LinkChanged));
}

#[tokio::test]
async fn a_name_that_cannot_be_read_back_makes_the_run_unknown() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    let stderr = w.dir.path().join("stderr");
    let text =
        format!("evaluating file '{ROOT}/mod/a.nix'\nevaluating file '{ROOT}/mod/b\nc.nix'\n");
    fs::write(&stderr, text).unwrap();
    assert_eq!(w.fresh(&base).await, Err(FilesUnknown::Unreadable));
    let mut bytes = format!("evaluating file '{ROOT}/mod/").into_bytes();
    bytes.extend_from_slice(b"\xff.nix'\n");
    fs::write(&stderr, bytes).unwrap();
    let why = w.fresh(&base).await.unwrap_err().to_string();
    assert!(why.contains("not UTF-8"), "{why}");
}

/// More than the 64 KiB kept and a pipe buffer besides: a fake that nobody reads from blocks.
#[tokio::test]
async fn too_much_on_stdout_is_answered_at_once() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    fs::write(w.dir.path().join("before"), "printf '%0300000d' 0").unwrap();
    let mut p = w.params();
    p.cache_dir = None;
    p.timeout = PATIENT;
    let began = std::time::Instant::now();
    let why = w.ask_with(&p, &base, true).await.unwrap_err().to_string();
    assert!(began.elapsed() < PATIENT / 2, "{:?}", began.elapsed());
    assert!(why.contains("more than 65536 bytes to stdout"), "{why}");
}

/// A process outside the fake's group holds its pipes open after it has exited.
#[tokio::test]
async fn output_not_read_to_the_end_is_not_a_list() {
    let (Some(w), Some(t)) = (world(), tools(&["setsid", "sleep"])) else {
        return;
    };
    let base = fleet(&w);
    let holder = w.dir.path().join("holder");
    fs::write(
        w.dir.path().join("before"),
        format!(
            "'{setsid}' /bin/sh -c 'echo $$ > \"$1\"; exec \"$2\" {OUTLIVES_PATIENT}' sh '{pid}' \
             '{sleep}' &\nwhile [ ! -s '{pid}' ]; do '{sleep}' 0.02; done",
            setsid = t.get("setsid").display(),
            sleep = t.get("sleep").display(),
            pid = holder.display(),
        ),
    )
    .unwrap();
    let mut p = w.params();
    p.cache_dir = None;
    // The refusal comes when this passes with the pipes still open.
    p.timeout = common::scaled(Duration::from_secs(5));
    let why = w.ask_with(&p, &base, true).await.unwrap_err().to_string();
    cleanup(&wait_for_pids(&holder, 1));
    assert!(why.contains("not read to the end"), "{why}");
}

/// Written, such an entry would take the space and never be read back.
#[tokio::test]
async fn a_list_too_large_to_read_back_is_not_cached() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    let largest = || {
        let mut dirs = vec![w.cache.clone()];
        let mut largest = 0;
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).into_iter().flatten() {
                let entry = entry.unwrap();
                let meta = entry.metadata().unwrap();
                if meta.is_dir() {
                    dirs.push(entry.path());
                } else {
                    largest = largest.max(meta.len());
                }
            }
        }
        largest
    };
    // 5,000 names of 3,500 bytes: over 16 MiB.
    let long = "x".repeat(3500);
    let names: Vec<String> = (0..5000).map(|i| format!("{i}/{long}")).collect();
    w.says(&names.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(w.ask(&base).await, Ok(0));
    assert!(largest() < 16 * 1024 * 1024, "{}", largest());
    // The same cache does keep a list of an ordinary size.
    w.commit("mod/a.nix", "2");
    w.says(&["mod/a.nix"]);
    assert_eq!(w.ask(&base).await, Ok(1));
    assert_eq!(w.ask(&base).await, Ok(1));
    assert_eq!(w.runs(), 2);
}

/// git never tracks a path through a link, and nix names the path the link resolves to, so a
/// change below a symlinked directory is counted under the name both use.
#[tokio::test]
async fn a_change_below_a_symlinked_directory_is_counted() {
    let Some(w) = world() else { return };
    w.write("flake.nix", "{}");
    w.write("mod/a.nix", "1");
    std::os::unix::fs::symlink("mod", w.repo.join("linked")).unwrap();
    let base = w.commit_all("base");
    w.says(&["flake.nix", "mod/a.nix"]);
    w.commit("linked/a.nix", "2");
    assert_eq!(w.fresh(&base).await, Ok(1));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_evaluation_is_niced_and_its_memory_bounded() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    let dir = w.dir.path().display().to_string();
    fs::write(
        w.dir.path().join("before"),
        format!(
            "'{}' 1; read -r s < /proc/$$/stat; echo \"$s\" > '{dir}/stat'; ulimit -v > '{dir}/as'",
            w.tools.get("sleep").display()
        ),
    )
    .unwrap();
    let mut p = w.params();
    p.cache_dir = None;
    p.max_memory_mib = 512;
    assert_eq!(w.ask_with(&p, &base, true).await, Ok(0));
    assert_eq!(
        fs::read_to_string(w.dir.path().join("as")).unwrap().trim(),
        "524288"
    );
    let stat = fs::read_to_string(w.dir.path().join("stat")).unwrap();
    // Field 19; the state, after the parenthesised name, is field 3.
    let nice = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(16);
    assert_eq!(nice, Some("19"), "{stat}");
}

#[tokio::test]
async fn a_failure_is_remembered_under_its_key() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    fs::write(
        w.dir.path().join("before"),
        "echo 'error: boom' >&2; exit 1",
    )
    .unwrap();
    let session = Session::default();
    let mut p = w.params();
    p.session = Some(&session);
    let first = w.ask_with(&p, &base, true).await;
    assert!(first.is_err());
    assert_eq!(w.ask_with(&p, &base, true).await, first);
    assert_eq!(w.runs(), 1, "a refresh does not pay again");
    w.commit("mod/a.nix", "2");
    fs::remove_file(w.dir.path().join("before")).unwrap();
    assert_eq!(w.ask_with(&p, &base, true).await, Ok(1), "a new key");
}

#[tokio::test]
async fn a_headless_run_computes_one_tree_key_for_all_machines() {
    let Some(w) = world() else { return };
    let base = fleet(&w);
    let logged = w.tools.script(
        w.dir.path(),
        "git-logged",
        &format!(
            "echo \"$*\" >> '@dir@/gitlog'\nexec '{}' \"$@\"",
            w.git.display()
        ),
    );
    let session = Session::default();
    let mut p = w.params();
    p.git.program = logged.as_os_str();
    p.session = Some(&session);
    for _ in 0..3 {
        assert_eq!(
            w.ask_with(&p, &base, false).await,
            Err(FilesUnknown::NotComputed)
        );
    }
    let log = fs::read_to_string(w.dir.path().join("gitlog")).unwrap();
    assert_eq!(log.matches("ls-files").count(), 1, "{log}");
}

/// The one thing no fake can show: that this nix still names the files it evaluates, under the
/// root the expression returns. Skipped without nix, and in a Nix build (no daemon there).
#[tokio::test]
async fn the_real_nix_names_the_files_a_machine_imports() {
    if in_nix_build() || find_on_path("nix-instantiate").is_none() {
        eprintln!("SKIPPED: no nix to evaluate with");
        return;
    }
    let Some(w) = world() else { return };
    w.write(
        "flake.nix",
        "{ outputs = _: { nixosConfigurations.luna.config.system.build.toplevel = derivation { \
         name = \"x\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; \
         v = import (./. + \"/sp ace/q'x.nix\"); d = builtins.readFile ./data.json; }; }; }",
    );
    w.write("sp ace/q'x.nix", "1");
    w.write("unused.nix", "1");
    w.write("data.json", "1");
    let base = w.commit_all("base");
    w.commit("unused.nix", "2");
    w.commit("data.json", "2");
    w.commit("sp ace/q'x.nix", "2");
    let mut p = w.params();
    p.program = std::ffi::OsStr::new("nix-instantiate");
    p.timeout = Duration::from_secs(600);
    assert_eq!(w.ask_with(&p, &base, true).await, Ok(1));
}
