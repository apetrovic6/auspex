//! The config inspector's evaluator: one long-lived `nix repl` child per inspector session.
//!
//! # How `nix repl` behaves on pipes (measured with nix 2.35)
//!
//! No prompt and no echo; each input line is answered as it arrives, so the pipes need no
//! terminal. Values go to stdout, coloured with ANSI even under `NO_COLOR`; errors and `trace:`
//! lines go to stderr, after a two-line banner. A printed string is one line: only `\`, `"`,
//! newline, carriage return, tab and `${` are escaped, every other byte is raw. An error leaves
//! the repl running.
//!
//! # Framing
//!
//! After each expression the line `builtins.trace "M" "M"` is sent, `M` random for that request.
//! It puts `trace: M` on stderr and `"M"` on stdout, so both streams say where the answer ends
//! and nothing a configuration prints can be taken for it: it cannot know `M`.
//!
//! # Limits
//!
//! A request has a time limit and its output a byte limit; past either, on cancellation and on
//! exit the whole process group is killed and reaped, and the next request starts a new repl.
//! The evaluator's heap is capped with `GC_MAXIMUM_HEAP_SIZE`, past which nix aborts with
//! "out of memory". (Not an address-space limit: nix reserves far more than it uses, and macOS
//! cannot set one.)
//!
//! Nothing an answer holds is logged here: not values, not error texts.
//!
//! A repl that answers for a comparison ([`What::Compare`], [`What::Source`]) neither fetches
//! nor builds (`offline.rs`). With [`Job::at`] it is of the flake at that commit of the local
//! checkout.
//!
//! # Error texts
//!
//! Nix prints values in errors. Each error is cut down here ([`clean`]) before it leaves this
//! module, and a node with a secret-looking name that was not asked to be shown gets none of it.

pub mod clean;
mod compare;
mod files;
mod origin;

use std::ffi::OsString;
use std::hash::{BuildHasher as _, Hasher as _};
use std::time::Duration;

use auspex_domain::behind::DeployedCommit;
use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::compare::Compared;
use auspex_domain::inspect::files::What;
use auspex_domain::inspect::{
    Answer, HIDDEN_ERROR, Loaded, NAMES_SHOWN, Path, STRING_BYTES, Segment, Value, parse_answer,
    secret_path,
};
use auspex_domain::text::sanitize_line;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::nix::FlakeRef;
use crate::process::{End, Limits, OnExit, PIPE_GRACE, Spawned, command, run as run_child, spawn};
use crate::{Cancelled, deployed, offline};

/// The most one request may print on stdout.
pub const ANSWER_CAP: usize = 1024 * 1024;
/// The stderr kept: its end, where the error is.
const STDERR_KEPT: usize = 64 * 1024;

/// What the evaluator runs and how long it may take.
#[derive(Debug, Clone)]
pub struct Params {
    /// The `nix` program.
    pub program: OsString,
    /// The `git` program, which says whether a deployed commit is in the checkout.
    pub git: OsString,
    /// The bound on one request, the flake's loading included.
    pub timeout: Duration,
    /// The evaluator's largest heap, MiB.
    pub max_memory_mib: u32,
}

/// One node to look at.
#[derive(Debug)]
pub struct Job {
    pub flake: String,
    pub machine: String,
    pub class: MachineClass,
    pub path: Path,
    /// Whether a leaf's value may be sent.
    pub reveal: bool,
    /// The node's value, or something else about it or about the files.
    pub what: What,
    /// The deployed commit: with [`What::Compare`] the flake is read as it was there, with
    /// [`What::Source`] it is only looked for.
    pub at: Option<DeployedCommit>,
    /// Cancelling it ends the repl.
    pub cancel: CancellationToken,
    pub reply: oneshot::Sender<Result<Answer, Cancelled>>,
}

/// A Nix string literal holding `s`. Every `$` is escaped, so nothing in it can interpolate.
#[must_use]
pub fn nix_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// An expression whose value is `name`: a string literal, and for one with other control
/// characters, which must not reach the repl's line, one built with `fromJSON`.
fn name_expr(name: &str) -> String {
    if !name
        .chars()
        .any(|c| c.is_control() && !"\n\r\t".contains(c))
    {
        return nix_string(name);
    }
    let json = serde_json::Value::String(name.to_owned()).to_string();
    // JSON leaves DEL and C1 raw.
    let json: String = json
        .chars()
        .map(|c| {
            if c.is_control() {
                format!("\\u{:04x}", u32::from(c))
            } else {
                c.to_string()
            }
        })
        .collect();
    format!("(builtins.fromJSON {})", nix_string(&json))
}

/// The expression for `path` under `root`. Names are data: each is a string literal, and one
/// with other control characters, which must not reach the repl's line, is built with
/// `fromJSON`.
#[must_use]
pub fn path_expr(root: &str, path: &[Segment]) -> String {
    let mut out = root.to_owned();
    for segment in path {
        out = match segment {
            Segment::Index(i) => format!("(builtins.elemAt {out} {i})"),
            Segment::Attr(a) => {
                let name = name_expr(a);
                if name.starts_with('"') {
                    format!("{out}.{name}")
                } else {
                    format!("(builtins.getAttr {name} {out})")
                }
            }
        };
    }
    out
}

/// The function that looks at a node: one string, a JSON header, a newline and the payload.
/// Strings are cut here and sent raw, so a cut through a character cannot fail the answer.
fn describe_line() -> String {
    format!(
        "__auspex_d = reveal: v: let t = builtins.typeOf v; h = a: p: builtins.toJSON a + \"\\n\" + p; \
         in if t == \"set\" && v ? type && (builtins.tryEval (v.type == \"derivation\")).value \
         then h ({{ t = \"drv\"; }} // (if reveal then {{ }} else {{ hidden = true; }})) \
         (if !reveal then \"\" else if v ? name then toString v.name else \"?\") \
         else if t == \"set\" then let names = builtins.attrNames v; n = builtins.length names; in \
         h {{ t = \"set\"; inherit n; }} (builtins.toJSON (builtins.genList (builtins.elemAt names) \
         (if n < {NAMES_SHOWN} then n else {NAMES_SHOWN}))) \
         else if t == \"list\" then h {{ t = \"list\"; n = builtins.length v; }} \"\" \
         else if t == \"lambda\" then h {{ t = \"function\"; }} \"\" \
         else if !reveal then h {{ inherit t; hidden = true; }} \"\" \
         else if t == \"string\" then h {{ t = \"string\"; n = builtins.stringLength v; }} \
         (builtins.substring 0 {STRING_BYTES} v) \
         else if t == \"path\" then h {{ inherit t; }} (toString v) \
         else h {{ inherit t; }} (builtins.toJSON v)"
    )
}

/// The line that asks which revision the flake is.
const SOURCE_EXPR: &str = "builtins.toJSON { rev = __auspex_f.sourceInfo.shortRev or null; \
                           dirty = __auspex_f.sourceInfo.dirtyShortRev or null; \
                           full = __auspex_f.sourceInfo.rev or null; \
                           hash = __auspex_f.sourceInfo.narHash or null; \
                           modified = __auspex_f.sourceInfo.lastModified or null; \
                           out = __auspex_f.sourceInfo.outPath or null; }";

/// What tells one state of the flake from another: the locked revision, or for a dirty tree the
/// hash of its files (failing that, when it was last modified).
fn fingerprint(json: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
    ["full", "hash", "modified"].iter().find_map(|k| {
        value
            .get(k)
            .filter(|v| !v.is_null())
            .map(|v| format!("{k} {v}"))
    })
}

/// The flake's own source in the store.
fn source_root(json: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
    value
        .get("out")
        .and_then(serde_json::Value::as_str)
        .filter(|p| p.starts_with('/') && p.len() > "/nix/store/".len())
        .map(str::to_owned)
}

fn shown_source(json: &[u8]) -> String {
    let value: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
    let get = |k: &str| {
        value
            .get(k)
            .and_then(serde_json::Value::as_str)
            .map(sanitize_line)
    };
    match (get("rev"), get("dirty")) {
        (Some(rev), _) => format!("rev {rev}"),
        (None, Some(dirty)) => format!(
            "rev {} + uncommitted changes",
            dirty.trim_end_matches("-dirty")
        ),
        (None, None) => "not a git revision".to_owned(),
    }
}

/// The string a printed line holds: inside the first and last quote, unescaped. Bytes, since
/// a cut string need not be UTF-8.
fn unquote(line: &[u8]) -> Option<Vec<u8>> {
    let start = line.iter().position(|&b| b == b'"')?;
    let end = line.iter().rposition(|&b| b == b'"')?;
    let mut bytes = line.get(start + 1..end)?.iter().copied();
    let mut out = Vec::with_capacity(end - start);
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        out.push(match bytes.next()? {
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            other => other,
        });
    }
    Some(out)
}

fn marker() -> String {
    // `RandomState` is seeded from the system; no dependency for one unguessable word.
    let word = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("auspex-{:016x}{:016x}", word(), word())
}

/// Why a request got no answer. The repl is dead or must be.
enum Broken {
    Cancelled,
    Failed(String),
}

struct Repl {
    child: Spawned,
    /// For a comparison's: after `child`, so that nix is gone before it.
    _no_hg: Option<offline::NoHg>,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: ChildStderr,
    source: Option<String>,
    /// Where the flake's own source is.
    root: Option<String>,
    loaded_as: Loaded,
    /// What this repl was loaded with.
    loaded: (String, String, MachineClass),
}

/// The lines before the answer's end, from each stream. `out` is `None` when nothing but
/// blank lines was printed: the expression failed, and `err` says why.
struct Said {
    out: Option<Vec<u8>>,
    err: Vec<u8>,
}

/// The offset of the line in `buf` that holds `needle`, once that line is whole.
fn line_with(buf: &[u8], needle: &[u8]) -> Option<usize> {
    let at = buf.windows(needle.len()).position(|w| w == needle)?;
    buf[at..].contains(&b'\n').then(|| {
        buf[..at]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |n| n + 1)
    })
}

impl Repl {
    fn start(params: &Params, job: &Job, flake: &str, number: u32) -> Result<Self, String> {
        let mut cmd = command(&params.program)
            .map_err(|e| format!("cannot run {}: {e}", params.program.to_string_lossy()))?;
        cmd.args([
            "repl",
            "--quiet",
            "--extra-experimental-features",
            "nix-command flakes",
            "--option",
            "debugger-on-trace",
            "false",
            "--option",
            "accept-flake-config",
            "false",
        ])
        .current_dir("/")
        .env(
            "GC_MAXIMUM_HEAP_SIZE",
            (u64::from(params.max_memory_mib.max(1)) << 20).to_string(),
        );
        let no_hg = if matches!(job.what, What::Compare | What::Source) {
            cmd.args(offline::ARGS);
            Some(offline::env(&mut cmd).map_err(|e| format!("nix was not started: {e}"))?)
        } else {
            None
        };
        let mut child = spawn(cmd, true, OnExit::KillGroup, None)
            .map_err(|e| format!("cannot start nix repl: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (
            child.child.stdin.take(),
            child.child.stdout.take(),
            child.child.stderr.take(),
        ) else {
            return Err("cannot start nix repl: no pipes".to_owned());
        };
        Ok(Self {
            child,
            _no_hg: no_hg,
            stdin,
            stdout,
            stderr,
            source: None,
            root: None,
            loaded_as: Loaded {
                repl: number,
                fingerprint: None,
            },
            loaded: (flake.to_owned(), job.machine.clone(), job.class),
        })
    }

    /// Sends `lines` and reads up to the marker on both streams.
    async fn ask(
        &mut self,
        lines: &str,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Said, Broken> {
        let mark = marker();
        let input = format!("{lines}\nbuiltins.trace \"{mark}\" \"{mark}\"\n");
        let traced = format!("trace: {mark}");
        let quoted = format!("\"{mark}\"");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (mut out_chunk, mut err_chunk) = (vec![0; 8192], vec![0; 8192]);
        let (mut out_eof, mut err_eof, mut written) = (false, false, false);
        let stdin = &mut self.stdin;
        let write = async move {
            // A broken pipe shows as the end of stdout, with the reason on stderr.
            let _ = stdin.write_all(input.as_bytes()).await;
            let _ = stdin.flush().await;
        };
        tokio::pin!(write);
        let mut give_up = None;
        loop {
            if let (Some(o), Some(e)) = (
                line_with(&out, quoted.as_bytes()),
                line_with(&err, traced.as_bytes()),
            ) {
                let answer = out[..o]
                    .split(|&b| b == b'\n')
                    .rfind(|l| l.contains(&b'"'))
                    .map(<[u8]>::to_vec);
                err.truncate(e);
                return Ok(Said { out: answer, err });
            }
            if out_eof && err_eof {
                return Err(Broken::Failed(format!(
                    "nix repl ended\n{}",
                    clean::error_text(&err, true)
                )));
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Broken::Cancelled),
                () = sleep_until(deadline) => return Err(Broken::Failed(
                    "the evaluation timed out; the next request starts a new nix repl".to_owned(),
                )),
                // Gone, but something still holds a pipe open.
                () = sleep_until(give_up.unwrap_or(deadline)), if give_up.is_some() => {
                    (out_eof, err_eof) = (true, true);
                }
                () = &mut write, if !written => written = true,
                n = self.stdout.read(&mut out_chunk), if !out_eof => match n {
                    Ok(0) | Err(_) => {
                        out_eof = true;
                        give_up = Some(Instant::now() + PIPE_GRACE);
                    }
                    Ok(n) => {
                        out.extend_from_slice(&out_chunk[..n]);
                        if out.len() > ANSWER_CAP {
                            return Err(Broken::Failed(format!(
                                "the answer is larger than {} KiB",
                                ANSWER_CAP >> 10
                            )));
                        }
                    }
                },
                n = self.stderr.read(&mut err_chunk), if !err_eof => match n {
                    Ok(0) | Err(_) => err_eof = true,
                    Ok(n) => {
                        err.extend_from_slice(&err_chunk[..n]);
                        if err.len() > 2 * STDERR_KEPT {
                            err.drain(..err.len() - STDERR_KEPT);
                        }
                    }
                },
            }
        }
    }

    /// Defines what every request uses, and finds the revision.
    async fn load(
        &mut self,
        job: &Job,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<(), Broken> {
        let flake = FlakeRef::new(&self.loaded.0).map_err(|e| Broken::Failed(e.0))?;
        let system = format!(
            "__auspex_f.{}.{}",
            job.class.flake_output(),
            nix_string(&job.machine)
        );
        let lines = format!(
            "__auspex_f = builtins.getFlake {}\n__auspex_m = {system}\n\
             __auspex_c = __auspex_m.config\n{}\n{}\n{}\n{}",
            nix_string(flake.as_str()),
            describe_line(),
            origin::DEFINITIONS,
            files::DEFINITIONS,
            compare::DEFINITIONS
        );
        // Definitions are lazy in the repl: why a flake does not load is said by what needs it.
        self.ask(&lines, deadline, cancel).await?;
        let said = self.ask(SOURCE_EXPR, deadline, cancel).await?;
        let Some(json) = said.out.as_deref().and_then(unquote) else {
            return Err(Broken::Failed(clean::error_text(&said.err, false)));
        };
        self.source = Some(shown_source(&json));
        self.root = source_root(&json);
        self.loaded_as.fingerprint = fingerprint(&json);
        Ok(())
    }

    async fn look(
        &mut self,
        job: &Job,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Result<Value, String>, Broken> {
        let line = format!(
            "__auspex_d {} {}",
            job.reveal,
            path_expr("__auspex_c", &job.path)
        );
        let said = self.ask(&line, deadline, cancel).await?;
        let Some(printed) = said.out.as_deref().and_then(unquote) else {
            return Ok(Err(clean::error_text(&said.err, false)));
        };
        let split = printed.iter().position(|&b| b == b'\n').unwrap_or(0);
        let header = String::from_utf8_lossy(&printed[..split]);
        let payload = String::from_utf8_lossy(printed.get(split + 1..).unwrap_or_default());
        Ok(parse_answer(&header, &payload))
    }
}

/// The flake `job` is about: the configured one, or for a deployed side the one at its
/// commit. The inner error is why the deployed source cannot be read.
async fn reference(
    params: &Params,
    job: &Job,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Result<String, String>, Cancelled> {
    let Some(commit) = &job.at else {
        return Ok(Ok(job.flake.clone()));
    };
    let flake = match FlakeRef::new(&job.flake) {
        Ok(flake) => flake,
        Err(e) => return Ok(Err(e.0)),
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let found = deployed::find(&params.git, left, &flake, commit, cancel).await?;
    Ok(found
        .map(|d| d.reference)
        .map_err(|why| sanitize_line(&why)))
}

/// Whether the deployed commit's lock file has all its inputs ([`deployed::UNLOCKED`]), asked
/// of `nix flake metadata`: the repl cannot be told to refuse. Any other failure of nix is said
/// in its own words.
async fn locks_all(
    params: &Params,
    reference: &str,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Result<(), String>, Cancelled> {
    let mut cmd = match command(&params.program) {
        Ok(cmd) => cmd,
        Err(e) => {
            let program = params.program.to_string_lossy();
            return Ok(Err(format!("cannot run {program}: {e}")));
        }
    };
    cmd.args([
        "--extra-experimental-features",
        "nix-command flakes",
        "--option",
        "accept-flake-config",
        "false",
        "flake",
        "metadata",
    ])
    .args(offline::ARGS)
    .args([deployed::LOCKED_ONLY, "--", reference])
    .current_dir("/")
    .env(
        "GC_MAXIMUM_HEAP_SIZE",
        (u64::from(params.max_memory_mib.max(1)) << 20).to_string(),
    );
    let _no_hg = match offline::env(&mut cmd) {
        Ok(guard) => guard,
        Err(e) => return Ok(Err(format!("nix was not started: {e}"))),
    };
    let limits = Limits {
        stdout: ANSWER_CAP,
        stderr: STDERR_KEPT,
        memory: None,
    };
    let ran = match run_child(cmd, None, OnExit::KillGroup, limits, deadline, cancel).await {
        Ok(ran) => ran,
        Err(e) => return Ok(Err(format!("cannot start nix: {e}"))),
    };
    Ok(match ran.end {
        End::Cancelled => return Err(Cancelled),
        End::TimedOut => Err("the evaluation timed out".to_owned()),
        End::Overflow => Err("nix printed too much about the deployed commit".to_owned()),
        End::Exited(status) if status.success() => Ok(()),
        End::Exited(_) if deployed::unlocked(&ran.stderr) => Err(deployed::UNLOCKED.to_owned()),
        End::Exited(status) => {
            let mut why = clean::error_text(&ran.stderr, status.code().is_none());
            compare::explain(&mut why);
            Err(why)
        }
    })
}

/// The first and the last step of `D`: with a commit, that it can be read; then which state the
/// checkout is in. A checkout that does not load has no state, and its own side says why.
async fn source(
    repl: &mut Option<Repl>,
    params: &Params,
    job: &Job,
    started: &mut u32,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Answer, Broken> {
    let cancelled = |Cancelled| Broken::Cancelled;
    match reference(params, job, deadline, cancel)
        .await
        .map_err(cancelled)?
    {
        Err(why) => return Ok(Answer::failed(why)),
        Ok(deployed) if job.at.is_some() => {
            let locked = locks_all(params, &deployed, deadline, cancel).await;
            if let Err(why) = locked.map_err(cancelled)? {
                return Ok(Answer::failed(why));
            }
        }
        Ok(_) => {}
    }
    *started += 1;
    let mut new = Repl::start(params, job, &job.flake, *started).map_err(Broken::Failed)?;
    let loaded = match new.load(job, deadline, cancel).await {
        Ok(()) => new.loaded_as.clone(),
        Err(Broken::Failed(_)) => Loaded {
            repl: *started,
            fingerprint: None,
        },
        Err(cancelled) => {
            new.child.kill_and_reap().await;
            return Err(cancelled);
        }
    };
    let source = new.source.clone();
    // Never asked anything else.
    new.child.kill_and_reap().await;
    if let Some(mut old) = repl.take() {
        old.child.kill_and_reap().await;
    }
    Ok(Answer {
        source,
        node: Ok(Value::Compared(Box::new(Compared::Looked))),
        loaded: Some(loaded),
    })
}

/// Answers `job` with `repl`, starting one if needed. `Err` when the repl must be ended.
async fn run(
    repl: &mut Option<Repl>,
    params: &Params,
    job: &Job,
    started: &mut u32,
    cancel: &CancellationToken,
) -> Result<Answer, Broken> {
    let deadline = Instant::now() + params.timeout;
    if job.what == What::Source {
        return source(repl, params, job, started, deadline, cancel).await;
    }
    let flake = match reference(params, job, deadline, cancel)
        .await
        .map_err(|Cancelled| Broken::Cancelled)?
    {
        Ok(flake) => flake,
        Err(why) => return Ok(Answer::failed(why)),
    };
    let wanted = (flake.clone(), job.machine.clone(), job.class);
    if repl.as_ref().is_some_and(|r| r.loaded != wanted)
        && let Some(mut old) = repl.take()
    {
        old.child.kill_and_reap().await;
    }
    if repl.is_none() {
        *started += 1;
        let new = repl.insert(Repl::start(params, job, &flake, *started).map_err(Broken::Failed)?);
        new.load(job, deadline, cancel).await?;
    }
    let slot = repl;
    let Some(repl) = slot.as_mut() else {
        return Err(Broken::Failed("no nix repl".to_owned()));
    };
    let (node, dead) = match job.what {
        What::Node => (repl.look(job, deadline, cancel).await?, false),
        What::Origin => {
            let (found, dead) = origin::look(repl, job, deadline, cancel).await?;
            (Ok(Value::Origin(Box::new(found))), dead)
        }
        What::Files | What::FileRows(_) | What::FileRow(_) => {
            (files::look(repl, job, deadline, cancel).await?, false)
        }
        What::Compare => (compare::look(repl, job, deadline, cancel).await?, false),
        What::Source => return Ok(Answer::failed("the evaluator was asked twice")),
    };
    let answer = Answer {
        source: repl.source.clone(),
        node,
        loaded: Some(repl.loaded_as.clone()),
    };
    // A field that timed out or ran out of memory: what was read is kept, the repl is not.
    if dead && let Some(mut old) = slot.take() {
        old.child.kill_and_reap().await;
    }
    Ok(answer)
}

/// One inspector session: answers `jobs` in order until the sender is dropped or `cancel`
/// fires, and returns only once the repl and its process group are gone.
pub async fn session(
    params: Params,
    mut jobs: mpsc::UnboundedReceiver<Job>,
    cancel: CancellationToken,
) {
    let mut repl: Option<Repl> = None;
    let mut started = 0;
    loop {
        let job = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            job = jobs.recv() => match job {
                Some(job) => job,
                None => break,
            },
        };
        // The session's end cancels the job in hand too.
        let stop = job.cancel.child_token();
        let result = tokio::select! {
            r = run(&mut repl, &params, &job, &mut started, &stop) => r,
            () = cancel.cancelled() => Err(Broken::Cancelled),
        };
        let answer = match result {
            Ok(answer) => Ok(answer),
            Err(broken) => {
                if let Some(mut dead) = repl.take() {
                    dead.child.kill_and_reap().await;
                }
                match broken {
                    Broken::Cancelled => Err(Cancelled),
                    Broken::Failed(why) => Ok(Answer::failed(why)),
                }
            }
        };
        // Said of a comparison, what nix wanted and was not given is what the operator needs.
        let answer = answer.map(|mut a| {
            if matches!(job.what, What::Compare | What::Source)
                && let Err(why) = &mut a.node
            {
                compare::explain(why);
            }
            a
        });
        // A node with a secret-looking name that is not to be shown: none of what was said.
        let answer = answer.map(|mut a| {
            // (What `D`'s first look says is auspex's own or about loading, not about the node.)
            if a.node.is_err() && !job.reveal && job.what != What::Source && secret_path(&job.path)
            {
                a.node = Err(HIDDEN_ERROR.to_owned());
            }
            a
        });
        let _ = job.reply.send(answer);
    }
    if let Some(mut repl) = repl {
        repl.child.kill_and_reap().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_string_literals_that_cannot_interpolate() {
        assert_eq!(nix_string("a\"b\\c\n"), r#""a\"b\\c\n""#);
        assert_eq!(nix_string("${abort 1}"), r#""\${abort 1}""#);
        assert_eq!(nix_string("$${x}"), r#""\$\${x}""#);
        let path = [
            Segment::Attr("a.b".to_owned()),
            Segment::Index(2),
            Segment::Attr("e\u{1b}".to_owned()),
        ];
        let expr = path_expr("c", &path);
        assert_eq!(
            expr,
            r#"(builtins.getAttr (builtins.fromJSON "\"e\\u001b\"") (builtins.elemAt c."a.b" 2))"#
        );
        assert!(!expr.contains('\u{1b}'));
    }

    #[test]
    fn printed_strings_are_read_back() {
        let line = b"\x1b[35;1m\"a\\\"b\\\\n\\n\\${x}\"\x1b[0m";
        assert_eq!(unquote(line).unwrap(), b"a\"b\\n\n${x}");
        assert_eq!(unquote(b"no quotes"), None);
    }

    #[test]
    fn the_source_says_whether_the_tree_is_dirty() {
        assert_eq!(shown_source(br#"{"rev":"abc","dirty":null}"#), "rev abc");
        assert_eq!(
            shown_source(br#"{"rev":null,"dirty":"abc-dirty"}"#),
            "rev abc + uncommitted changes"
        );
    }

    #[test]
    fn markers_differ() {
        assert_ne!(marker(), marker());
    }
}
