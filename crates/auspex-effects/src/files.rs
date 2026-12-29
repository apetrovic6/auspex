//! How many of the commits a machine is behind touch a file that machine imports.
//!
//! The files are what `nix -v` says it evaluates: one machine per process, with a constant
//! expression ([`FILES_EXPR`]) whose only inputs are two `--argstr` strings, so a machine's
//! name is data and never Nix source. nix prints `evaluating file '<path>'` for each file;
//! those under the fleet's own source (the second thing the expression returns) are kept,
//! relative to it. The message is not a stable interface, so a run that names no file there is
//! [`FilesUnknown::Unnamed`], never a count of 0.
//!
//! The list is cached beside the evaluation, under the evaluation's key, and only when the tree
//! did not change during the run (see [`crate::cache`]). The history is then read with
//! `git log --raw` and intersected with the list here: no path is ever given to git.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use auspex_domain::behind::DeployedCommit;
use auspex_domain::files::{
    FilesAnswer, FilesUnknown, count_touching, evaluating_path, is_cut_off, under_root,
};
use auspex_domain::text::sanitize_line;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::behind::HEAD_COMMIT;
use crate::cache::{
    CacheParams, GitFailure, GitParams, TreeKey, git_offline, lookup_files, out_of_memory,
    store_files, tree_key,
};
use crate::nix::{EvalMachine, FlakeRef, eval_machines_json};
use crate::process::{
    Head, Line, Lines, OnExit, PIPE_GRACE, Spawned, command, describe_status, spawn, spawn_error,
};
use crate::text::{lossy, reason};

/// The default `nix-instantiate` program, looked up on `PATH`.
pub const DEFAULT_NIX_INSTANTIATE: &str = "nix-instantiate";

/// One machine's toplevel, instantiated, and the fleet's source: `[drvPath, outPath]`.
///
/// A function of `flake` (a flake reference) and `machines` (the same JSON list of
/// `{"name", "class"}` the evaluation takes, holding one machine). Making `drvPath` is what
/// makes nix evaluate everything the toplevel needs; the attributes are those of
/// [`crate::nix::EVAL_EXPR`].
pub const FILES_EXPR: &str = r#"{ flake, machines }:
let
  f = builtins.getFlake flake;
  m = builtins.head (builtins.fromJSON machines);
  toplevel =
    if m.class == "darwin"
    then f.darwinConfigurations.${m.name}.system
    else f.nixosConfigurations.${m.name}.config.system.build.toplevel;
in
[ toplevel.drvPath f.sourceInfo.outPath ]
"#;

/// The longest line of nix's output that is read: 64 KiB. A path is at most 4 KiB, so a
/// longer line names no file.
const LINE_CAP: usize = 64 * 1024;

/// The most distinct store files one evaluation may name. A NixOS machine names a few thousand,
/// nixpkgs' included.
pub const MAX_FILES: usize = 100_000;

/// The most of nix's JSON answer kept: two store paths.
const STDOUT_CAP: usize = 64 * 1024;

/// How many of nix's other lines are kept, for the reason of a failure.
const KEPT_LINES: usize = 40;

/// The most of `git log`'s output read: 16 MiB.
pub const MAX_LOG_BYTES: usize = 16 * 1024 * 1024;

/// The most of a failure's words kept.
const WHY_CHARS: usize = 300;

/// What the count needs.
#[derive(Debug, Clone, Copy)]
pub struct FilesParams<'a> {
    /// The program: [`DEFAULT_NIX_INSTANTIATE`] (from `PATH`) or a path.
    pub program: &'a OsStr,
    /// The evaluation's deadline; past it its process group is killed.
    pub timeout: Duration,
    /// How git is run, for the key and the log.
    pub git: GitParams<'a>,
    /// Where lists are kept, or `None` for no caching.
    pub cache_dir: Option<&'a Path>,
    /// [`MAX_FILES`], lowered by tests.
    pub max_files: usize,
    /// [`MAX_LOG_BYTES`], lowered by tests.
    pub max_log_bytes: usize,
    /// `eval.max_memory_mb`: the evaluation's address space, where it can be limited (Linux).
    pub max_memory_mib: u32,
    /// What is remembered between the machines and the refreshes of one run.
    pub session: Option<&'a Session>,
}

/// What one run of auspex remembers of its listings.
#[derive(Debug, Default)]
pub struct Session {
    /// Listings that failed, by cache key and machine: the same tree would fail again, and a
    /// refresh must not pay for it twice.
    failures: Mutex<HashMap<(String, String), FilesUnknown>>,
    /// The one tree key of a headless run, which evaluates nothing: its lookups share it.
    tree: tokio::sync::OnceCell<Option<(PathBuf, TreeKey)>>,
}

impl FilesParams<'_> {
    /// `nix-instantiate` from `PATH`, 5 minutes, 4096 MiB, `git` from `PATH`, no cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            program: OsStr::new(DEFAULT_NIX_INSTANTIATE),
            timeout: Duration::from_secs(300),
            git: GitParams::new(),
            cache_dir: None,
            max_files: MAX_FILES,
            max_log_bytes: MAX_LOG_BYTES,
            max_memory_mib: 4096,
            session: None,
        }
    }
}

impl Default for FilesParams<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// The exact argv (after the program) of one machine's listing.
#[must_use]
pub fn files_argv(flake: &FlakeRef, machine: &EvalMachine) -> Vec<OsString> {
    let list = eval_machines_json(std::slice::from_ref(machine));
    [
        "--eval",
        "--strict",
        "--json",
        // Instantiating, as the evaluation does: import-from-derivation needs it.
        "--read-write-mode",
        // As the scan: a `pure-eval` in `nix.conf` must not refuse the fleet's reference.
        "--impure",
        "-v",
        "--log-format",
        "raw",
        "--argstr",
        "flake",
        flake.as_str(),
        "--argstr",
        "machines",
        &list,
        "--expr",
        FILES_EXPR,
    ]
    .into_iter()
    .map(Into::into)
    .collect()
}

/// How many commits of `commit..head` touch a file `machine` imports, or `flake.lock`.
///
/// `head` is what the commits behind were counted against; a checkout that is no longer there,
/// or that moves meanwhile, is [`FilesUnknown::CheckoutChanged`].
///
/// With `evaluate` false (a headless run) nix is never run: a cached list, or
/// [`FilesUnknown::NotComputed`].
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired; every process group has been killed and reaped.
pub async fn commits_touching_files(
    params: &FilesParams<'_>,
    flake: &FlakeRef,
    machine: &EvalMachine,
    (commit, head): (&DeployedCommit, &str),
    evaluate: bool,
    cancel: &CancellationToken,
) -> Result<FilesAnswer, Cancelled> {
    let (Some(dir), Some(top), false) = (flake.local_dir(), flake.repo_top(), flake.has_query())
    else {
        return Ok(Err(FilesUnknown::Git(
            "the fleet is not a local git repository".to_owned(),
        )));
    };
    if let Err(why) = still_at(params, &dir, head, cancel).await? {
        return Ok(Err(why));
    }
    let mut files = match files_of(params, flake, &dir, machine, evaluate, cancel).await? {
        Ok(files) => files,
        Err(why) => return Ok(Err(why)),
    };
    files.insert(lock_file(&dir, top));
    let range = format!("{}..{head}", commit.id());
    let args = [
        "log",
        "-z",
        // The modes, to see symlinks and submodules.
        "--raw",
        // A rename is its two names: the new one is in the list.
        "--no-renames",
        // A setting of the operator's must not hide a submodule that moved.
        "--ignore-submodules=none",
        "--no-ext-diff",
        "--no-textconv",
        // The operator's settings that would add words or change the names.
        "--no-show-signature",
        "--no-relative",
        // An ordinary merge has no diff of its own; one that differs from every parent does.
        "--diff-merges=dense-combined",
        "--format=%x01%H",
        &range,
        "--",
    ];
    let log = git_offline(&params.git, &dir, &args, params.max_log_bytes, cancel).await?;
    if let Err(why) = still_at(params, &dir, head, cancel).await? {
        return Ok(Err(why));
    }
    Ok(match log {
        Ok(log) => match count_touching(&log, &files) {
            Ok(Some(count)) => Ok(count),
            Ok(None) => Err(FilesUnknown::LinkChanged),
            Err(why) => Err(FilesUnknown::Git(why)),
        },
        Err(GitFailure::TooLarge(_)) => Err(FilesUnknown::HistoryTooLarge),
        Err(e) => Err(FilesUnknown::Git(short(&e.into_message()))),
    })
}

/// Whether `HEAD` of the checkout in `dir` is still `head`.
async fn still_at(
    params: &FilesParams<'_>,
    dir: &Path,
    head: &str,
    cancel: &CancellationToken,
) -> Result<Result<(), FilesUnknown>, Cancelled> {
    let args = ["rev-parse", "--verify", "--quiet", HEAD_COMMIT];
    Ok(
        match git_offline(&params.git, dir, &args, 4096, cancel).await? {
            Ok(out) if out.strip_suffix(b"\n") == Some(head.as_bytes()) => Ok(()),
            Ok(_) => Err(FilesUnknown::CheckoutChanged),
            Err(e) => Err(FilesUnknown::Git(short(&e.into_message()))),
        },
    )
}

/// `flake.lock` of the flake in `dir`, relative to the repository's top `top`, as git names it.
fn lock_file(dir: &Path, top: &Path) -> String {
    dir.strip_prefix(top)
        .unwrap_or_else(|_| Path::new(""))
        .join("flake.lock")
        .to_string_lossy()
        .into_owned()
}

fn short(why: &str) -> String {
    sanitize_line(why).chars().take(WHY_CHARS).collect()
}

/// The list of the files `machine` imports: cached, or measured and then cached.
async fn files_of(
    params: &FilesParams<'_>,
    flake: &FlakeRef,
    dir: &Path,
    machine: &EvalMachine,
    evaluate: bool,
    cancel: &CancellationToken,
) -> Result<Result<BTreeSet<String>, FilesUnknown>, Cancelled> {
    let cache = CacheParams {
        cache_dir: params.cache_dir,
        flake_dir: dir,
        git: params.git,
    };
    let key = || async {
        let key = tree_key(flake, &cache, cancel).await?;
        Ok::<_, Cancelled>(key.ok().map(|(dir, tree)| (dir.to_path_buf(), tree)))
    };
    let before = match params.session {
        // A run that evaluates nothing looks every machine up under one key.
        Some(session) if !evaluate => session.tree.get_or_try_init(key).await?.clone(),
        _ => key().await?,
    };
    if let Some((cache_dir, tree)) = &before
        && let Some(files) = lookup_files(cache_dir, tree, &machine.name).await
    {
        return Ok(Ok(files));
    }
    if !evaluate {
        return Ok(Err(FilesUnknown::NotComputed));
    }
    let failed_before = params
        .session
        .zip(before.as_ref())
        .map(|(session, (_, tree))| {
            let id = (tree.key.as_str().to_owned(), machine.name.clone());
            (session, id)
        });
    if let Some((session, id)) = &failed_before
        && let Some(why) = session
            .failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
    {
        return Ok(Err(why.clone()));
    }
    let listed = run(params, flake, machine, cancel).await?;
    if let Some((cache_dir, tree)) = &before {
        // As for the evaluation: a tree that was written during the run may have been read
        // half old and half new.
        if key().await?.is_none_or(|(_, after)| after != *tree) {
            return Ok(Err(FilesUnknown::CheckoutChanged));
        }
        match &listed {
            // A failed write costs the next run an evaluation, and nothing else.
            Ok(files) => {
                let _ = store_files(cache_dir, tree, &machine.name, files).await;
            }
            Err(why) => {
                if let Some((session, id)) = failed_before {
                    session
                        .failures
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id, why.clone());
                }
            }
        }
    }
    Ok(listed)
}

/// What one run of nix said.
#[derive(Default)]
struct Said {
    /// Every store file it named.
    named: BTreeSet<Vec<u8>>,
    too_many: bool,
    /// A name it did not print whole.
    cut_off: bool,
    other: VecDeque<String>,
}

impl Said {
    fn line(&mut self, line: Line, max_files: usize) {
        let Line::Full(bytes) = line else { return };
        self.cut_off |= is_cut_off(&bytes);
        match evaluating_path(&bytes) {
            Some(path) if path.starts_with(b"/nix/store/") => {
                if self.named.len() >= max_files && !self.named.contains(path) {
                    self.too_many = true;
                } else {
                    self.named.insert(path.to_vec());
                }
            }
            // The checkout's own `flake.nix`, nix's internal files.
            Some(_) => {}
            None => {
                if self.other.len() == KEPT_LINES {
                    self.other.pop_front();
                }
                self.other.push_back(lossy(&bytes));
            }
        }
    }
}

/// Why the run stopped being read.
enum Stop {
    Exited(std::process::ExitStatus),
    Unfinished,
    TimedOut,
    TooMany,
    /// More on stdout than [`STDOUT_CAP`].
    TooMuchOutput,
    Cancelled,
    Failed(std::io::Error),
}

/// Runs nix for `machine` and reads what it names as it prints it.
async fn run(
    params: &FilesParams<'_>,
    flake: &FlakeRef,
    machine: &EvalMachine,
    cancel: &CancellationToken,
) -> Result<Result<BTreeSet<String>, FilesUnknown>, Cancelled> {
    let failed = |why: String| Ok(Err(FilesUnknown::Evaluation(short(&why))));
    let what = "nix-instantiate";
    let spawned = command(params.program).and_then(|mut cmd| {
        cmd.args(files_argv(flake, machine));
        spawn(cmd, false, OnExit::KillGroup, memory_limit(params))
    });
    let mut sp = match spawned {
        Ok(s) => s,
        Err(e) => return failed(spawn_error(what, params.program, &e)),
    };
    lower_priority(&sp);
    let mut said = Said::default();
    let mut out = Head::new(STDOUT_CAP);
    let stop = pump(&mut sp, &mut out, &mut said, params, cancel).await;
    let status = match stop {
        Stop::Cancelled => {
            sp.kill_and_reap().await;
            return Err(Cancelled);
        }
        Stop::TimedOut => {
            sp.kill_and_reap().await;
            return failed(format!("{what} timed out after {:?}", params.timeout));
        }
        Stop::TooMany => {
            sp.kill_and_reap().await;
            return Ok(Err(FilesUnknown::TooManyFiles));
        }
        Stop::TooMuchOutput => {
            sp.kill_and_reap().await;
            return failed(format!(
                "{what} printed more than {STDOUT_CAP} bytes to stdout"
            ));
        }
        Stop::Failed(e) => {
            sp.kill_and_reap().await;
            return failed(format!("waiting for {what} failed: {e}"));
        }
        Stop::Unfinished => return failed(format!("the output of {what} was not read to the end")),
        Stop::Exited(status) => status,
    };
    if !status.success() {
        let text = said.other.make_contiguous().join("\n");
        let mut why = reason(&text).unwrap_or_default();
        if out_of_memory(&text, status)
            && let Some(limit) = memory_limit(params)
        {
            // The limit applied, which this process's own may have put below the configured.
            why = format!(
                "out of memory under a limit of {} MiB (eval.max_memory_mb or lower): {why}",
                limit >> 20
            );
        }
        return failed(format!("{what} {}: {why}", describe_status(Some(status))));
    }
    let Ok([_, root]) = serde_json::from_slice::<[String; 2]>(&out.buf) else {
        return failed(format!("{what} did not say where the fleet's source is"));
    };
    let mut files = BTreeSet::new();
    for path in &said.named {
        let Some(rel) = under_root(root.as_bytes(), path) else {
            continue;
        };
        // git's names are compared as text, so a name that is not text would be missed.
        match OsString::from_vec(rel.to_vec()).into_string() {
            Ok(rel) => files.insert(rel),
            Err(bad) => {
                let bad = lossy(bad.as_bytes());
                return failed(format!("a file name is not UTF-8: {bad}"));
            }
        };
    }
    Ok(if said.cut_off {
        Err(FilesUnknown::Unreadable)
    } else if files.is_empty() {
        Err(FilesUnknown::Unnamed)
    } else {
        Ok(files)
    })
}

/// The address space the evaluation may have: `eval.max_memory_mb`, or this process's own hard
/// limit when that is lower (it cannot be raised). `None` where no limit can be set.
fn memory_limit(params: &FilesParams<'_>) -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let wanted = u64::from(params.max_memory_mib.max(1)) << 20;
    let hard = rustix::process::getrlimit(rustix::process::Resource::As).maximum;
    Some(hard.map_or(wanted, |hard| wanted.min(hard)))
}

/// The listing is the least urgent thing auspex does: it yields the CPU to everything else.
/// Set just after the spawn (before it, only `unsafe` could), and inherited by its children.
fn lower_priority(sp: &Spawned) {
    let pid = sp
        .child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw);
    if let Some(pid) = pid {
        // Refused is harmless: it then runs as anything else does.
        let _ = rustix::process::setpriority_process(Some(pid), 19);
    }
}

/// Reads stdout (capped) and stderr (line by line) until nix has exited and both have ended.
async fn pump(
    sp: &mut Spawned,
    out: &mut Head,
    said: &mut Said,
    params: &FilesParams<'_>,
    cancel: &CancellationToken,
) -> Stop {
    let deadline = Instant::now() + params.timeout;
    let mut out_pipe = sp.child.stdout.take();
    let mut lines = sp.child.stderr.take().map(|e| Lines::new(e, LINE_CAP));
    let mut exited = None;
    let mut limit = deadline;
    loop {
        let out_done = out_pipe.is_none() || out.done;
        let err_done = lines.as_ref().is_none_or(|l| l.done);
        if said.too_many {
            break Stop::TooMany;
        }
        // Nothing more is read, so nix would block on the pipe until the time limit.
        if out.truncated {
            break Stop::TooMuchOutput;
        }
        if let Some(status) = exited
            && out_done
            && err_done
        {
            // A line past the end of a pipe that failed would be a file not counted.
            let whole = lines.as_ref().is_some_and(|l| l.eof) && out.eof;
            break if whole || !std::process::ExitStatus::success(&status) {
                Stop::Exited(status)
            } else {
                Stop::Unfinished
            };
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => break Stop::Cancelled,
            () = sleep_until(limit) => {
                break if exited.is_some() { Stop::Unfinished } else { Stop::TimedOut };
            }
            status = sp.exited(), if exited.is_none() => match status {
                Ok(status) => {
                    exited = Some(status);
                    limit = deadline.max(Instant::now() + PIPE_GRACE);
                }
                Err(e) => break Stop::Failed(e),
            },
            line = async {
                match lines.as_mut() {
                    Some(l) => l.next().await,
                    None => None,
                }
            }, if !err_done => {
                if let Some(line) = line {
                    said.line(line, params.max_files);
                }
            }
            () = async {
                if let Some(pipe) = out_pipe.as_mut() {
                    out.step(pipe).await;
                }
            }, if !out_done => {}
        }
    }
}
