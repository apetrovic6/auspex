//! The preview of what an update would restart: build the pending system here, copy it to the
//! machine, and run its `switch-to-configuration dry-activate` there as root.
//!
//! It follows `clan machines update` for a machine whose `deploy.buildHost` is `localhost`:
//! build here, `nix copy` to the target over `ssh-ng` with no signature check. It sets no
//! profile, touches no boot loader and runs no other action of the script.
//!
//! Every child is run by the process supervisor, so cancelling kills and reaps it. The one
//! thing that can outlive a cancel is the dry run itself, on the machine, which the script
//! limits to [`REMOTE_LIMIT_SECONDS`] there.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use auspex_domain::dryallow;
use auspex_domain::fleet::{MachineClass, SshOperation, SshOptions, Target, ssh_args};
use auspex_domain::observe::{ProbeOutcome, StorePath};
use auspex_domain::restarts::{
    MARKER, NO_ROOT, NOT_THERE, REMOTE_LIMIT_SECONDS, REMOTE_TIMED_OUT, ROOT_CHECK_SCRIPT,
    copy_argv, dry_run_script, invalid_paths_script,
};
use auspex_domain::text::sanitize_line;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::act::build_argv;
use crate::clan::{ClanError, ClanLine, ClanRun, RunParams, Stream, apply_run_environment, stream};
use crate::nix::FlakeRef;
use crate::process::{End, Limits, OnExit, command, run, spawn, spawn_error};
use crate::ssh::{ProbeParams, SshStartError, connect, connected, probe_argv};
use crate::text::{last_line, lossy};

/// The most the dry run may print. Past it there is no preview: a cut list reads as a short one.
pub const OUTPUT_CAP: usize = 256 * 1024;

/// How much of ssh's stderr is kept.
const STDERR_CAP: usize = 16 * 1024;

/// The most that is read of one of the system's own scripts, and of the list of missing paths.
const READ_CAP: usize = 4 * 1024 * 1024;

/// How long the switch lock may stay taken after a dry run auspex lost sight of: the limit on
/// the machine and `timeout`'s grace.
pub const LOCK_SECONDS: u64 = REMOTE_LIMIT_SECONDS + 10;

/// How long past the machine's own limit ssh is waited for.
const SLACK: Duration = Duration::from_secs(20);

/// What one preview needs.
pub struct DryRunParams<'a> {
    /// `nix`.
    pub nix: &'a OsStr,
    /// The fleet.
    pub flake: &'a FlakeRef,
    /// The machine's name.
    pub machine: &'a str,
    /// NixOS or darwin; darwin is refused.
    pub class: MachineClass,
    /// The nix system of the pending toplevel, and this machine's: they must be equal.
    pub system_type: Option<&'a str>,
    /// This machine's.
    pub local_system: &'a str,
    /// The pending system the operator was shown: the only one that is previewed.
    pub system: &'a StorePath,
    /// Where it goes.
    pub target: &'a Target,
    /// The probes' ssh settings; `deadline` bounds the root check.
    pub ssh: ProbeParams<'a>,
    /// The limits of the build and of the copy.
    pub run: RunParams,
    /// Where the built system is read from: `/`, but for tests.
    pub store_root: &'a Path,
    /// Set while the dry run may be running on the machine without auspex: after a cancel, a
    /// time-out or a lost connection it may hold the switch lock for [`LOCK_SECONDS`].
    pub may_hold: &'a AtomicBool,
}

/// Runs the preview and gives the lines the dry run printed. `say` gets the progress: auspex's
/// words as `None`, and what nix prints with its stream.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired: every child has been killed and reaped. Why there is no
/// preview is the inner error.
pub async fn preview(
    p: &DryRunParams<'_>,
    cancel: &CancellationToken,
    say: &(dyn Fn(Option<Stream>, &str) + Sync),
) -> Result<Result<Vec<String>, String>, Cancelled> {
    if p.class != MachineClass::Nixos {
        return Ok(Err(
            "it is a Mac: there is no dry run of an activation".to_owned()
        ));
    }
    if p.system_type != Some(p.local_system) {
        return Ok(Err(format!(
            "its system is not this machine's ({}): it cannot be built here",
            p.local_system
        )));
    }
    say(None, "preview: looking whether root can be had there");
    match connect(p.target, &p.ssh, cancel).await? {
        None => {}
        Some(ProbeOutcome::Unreachable { reason } | ProbeOutcome::Failed { reason }) => {
            return Ok(Err(format!("the machine cannot be reached: {reason}")));
        }
        Some(ProbeOutcome::Observed(_)) => {
            return Ok(Err("the connection check failed".to_owned()));
        }
    }
    let root = remote(
        p.target,
        &p.ssh,
        ROOT_CHECK_SCRIPT,
        (p.ssh.deadline, OUTPUT_CAP),
        cancel,
    );
    if let Err(failed) = root.await? {
        return Ok(Err(failed.why));
    }
    say(None, "preview: building the pending system here");
    if let Err(why) = build(p, cancel, say).await? {
        return Ok(Err(why));
    }
    // Before anything is copied: what else the dry run would run there, as root.
    if let Err(why) = allowed(p.store_root, p.system) {
        return Ok(Err(format!("{why}; nothing was copied")));
    }
    say(None, "preview: copying it to the machine");
    if let Err(why) = copy(p, cancel, say).await? {
        return Ok(Err(why));
    }
    say(
        None,
        "preview: running its dry run there as root; nothing is switched",
    );
    let script = dry_run_script(p.system);
    let limit = Duration::from_secs(REMOTE_LIMIT_SECONDS) + SLACK;
    p.may_hold.store(true, Ordering::SeqCst);
    let answer = remote(p.target, &p.ssh, &script, (limit, OUTPUT_CAP), cancel).await;
    let out = match answer {
        Ok(Ok(out)) => {
            p.may_hold.store(false, Ordering::SeqCst);
            out
        }
        Ok(Err(failed)) => {
            p.may_hold.store(failed.may_run, Ordering::SeqCst);
            return Ok(Err(failed.why));
        }
        Err(Cancelled) => {
            say(
                None,
                &format!(
                    "the dry run may go on on the machine for up to {LOCK_SECONDS} s; \
                     an update started meanwhile finds the switch lock taken"
                ),
            );
            return Err(Cancelled);
        }
    };
    let mut lines = out.split('\n').skip_while(|l| l.trim_end() != MARKER);
    if lines.next().is_none() {
        return Ok(Err("the machine did not run the dry run".to_owned()));
    }
    let lines: Vec<String> = lines.map(sanitize_line).filter(|l| !l.is_empty()).collect();
    for line in &lines {
        say(Some(Stream::Stdout), line);
    }
    Ok(Ok(lines))
}

/// Reads the built system's dry-activation script and pre-switch checks, and judges them
/// ([`dryallow`]).
fn allowed(root: &Path, system: &StorePath) -> Result<(), String> {
    let read = |path: String| {
        let at = root.join(path.trim_start_matches('/'));
        let mut text = String::new();
        File::open(&at)
            .and_then(|f| f.take(READ_CAP as u64 + 1).read_to_string(&mut text))
            .map_err(|e| format!("{path} cannot be read ({e})"))?;
        if text.len() > READ_CAP {
            return Err(format!("{path} is too large to be judged"));
        }
        Ok(text)
    };
    let system_path = system.as_str();
    let script = read(format!("{system_path}/dry-activate"))?;
    for program in dryallow::dry_activate(&script, system)? {
        // sops-nix's is compiled. A script of the same name could do anything.
        let mut magic = [0; 4];
        File::open(root.join(program.trim_start_matches('/')))
            .and_then(|mut f| f.read_exact(&mut magic))
            .map_err(|e| format!("{program} cannot be read ({e})"))?;
        if magic != *b"\x7fELF" {
            return Err(format!(
                "{program} is not the compiled program sops-nix installs secrets with"
            ));
        }
    }
    let switch = read(format!("{system_path}/bin/switch-to-configuration"))?;
    let checks = dryallow::pre_switch_path(&switch)
        .ok_or_else(|| "its switch script does not name its pre-switch checks".to_owned())?;
    dryallow::pre_switch(&read(format!("{}/bin/pre-switch-checks", checks.as_str()))?)
}

/// Which of `paths` are on the machine already. `None` when it cannot be asked: the estimate
/// is then as it was.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired.
pub async fn present_on<'a>(
    target: &Target,
    ssh: &ProbeParams<'_>,
    paths: impl Iterator<Item = &'a StorePath> + Clone,
    cancel: &CancellationToken,
) -> Result<Option<BTreeSet<StorePath>>, Cancelled> {
    // No connection of its own: that could ask for an approval just for this.
    if !connected(target, ssh, cancel).await? {
        return Ok(None);
    }
    let script = invalid_paths_script(paths.clone());
    let Ok(out) = remote(target, ssh, &script, (ssh.deadline, READ_CAP), cancel).await? else {
        return Ok(None);
    };
    let invalid: BTreeSet<&str> = out.lines().map(str::trim).collect();
    Ok(Some(
        paths
            .filter(|p| !invalid.contains(p.as_str()))
            .cloned()
            .collect(),
    ))
}

/// Why a script gave no answer.
struct Failed {
    why: String,
    /// It may still be running on the machine.
    may_run: bool,
}

/// One constant script on the stdin of `sh` on the machine: its stdout, or why not.
async fn remote(
    target: &Target,
    ssh: &ProbeParams<'_>,
    script: &str,
    (limit, cap): (Duration, usize),
    cancel: &CancellationToken,
) -> Result<Result<String, Failed>, Cancelled> {
    // Before ssh is started nothing runs there.
    let never = |why| {
        Ok(Err(Failed {
            why,
            may_run: false,
        }))
    };
    let args = match probe_argv(target, ssh) {
        Ok(a) => a,
        Err(why) => return never(why),
    };
    let cannot = |e: &std::io::Error| spawn_error("cannot run ssh", ssh.ssh_program, e);
    let mut cmd = match ssh.ssh_command() {
        Ok(c) => c,
        Err(SshStartError::Refused(why)) => return never(why),
        Err(SshStartError::CannotRun(e)) => return never(cannot(&e)),
    };
    cmd.args(args.iter().map(OsString::from));
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    let limits = Limits {
        stdout: cap,
        stderr: STDERR_CAP,
        memory: None,
    };
    // `LeaveGroup`, as for the probe: see `ssh::probe`.
    let ran = match run(
        cmd,
        Some(script.as_bytes().to_vec()),
        OnExit::LeaveGroup,
        limits,
        Instant::now() + limit,
        cancel,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return never(cannot(&e)),
    };
    let lost = |why| Ok(Err(Failed { why, may_run: true }));
    let status = match ran.end {
        End::Cancelled => return Err(Cancelled),
        End::TimedOut => return lost("the machine did not answer in time".to_owned()),
        End::Overflow => {
            return lost(format!(
                "it printed more than {cap} bytes, and a cut list would read as a short one"
            ));
        }
        End::Exited(status) => status,
    };
    // What the script said last: of the dry run it is on stdout, of ssh and sudo on stderr.
    let said = || {
        last_line(&lossy(&ran.stderr))
            .or_else(|| last_line(&lossy(&ran.stdout)))
            .unwrap_or_else(|| "it gave no reason".to_owned())
    };
    let code = status.code();
    // A lost connection, `timeout`'s two statuses, or ssh itself killed.
    let may_run = matches!(code, None | Some(255 | REMOTE_TIMED_OUT | 137));
    Ok((match code {
        Some(0) => ran
            .whole_stdout()
            .map(lossy)
            .map_err(|_| "its answer did not arrive whole".to_owned()),
        Some(NO_ROOT) => Err(format!(
            "root cannot be had there without a password: {}",
            said()
        )),
        Some(NOT_THERE) => Err("the system is not on the machine after the copy".to_owned()),
        Some(REMOTE_TIMED_OUT) => Err(format!(
            "the dry run passed {REMOTE_LIMIT_SECONDS} s on the machine and was stopped"
        )),
        Some(255) => Err(format!("ssh failed: {}", said())),
        code => Err(format!(
            "the dry run failed ({}): {}",
            code.map_or_else(|| "killed".to_owned(), |c| format!("status {c}")),
            said()
        )),
    })
    .map_err(|why| Failed { why, may_run }))
}

/// `nix build` of the machine's toplevel, as `b` runs it, which must give [`DryRunParams::system`].
async fn build(
    p: &DryRunParams<'_>,
    cancel: &CancellationToken,
    say: &(dyn Fn(Option<Stream>, &str) + Sync),
) -> Result<Result<(), String>, Cancelled> {
    let argv = match build_argv(p.flake, p.machine, p.class) {
        Ok(a) => a,
        Err(r) => return Ok(Err(r.to_string())),
    };
    let mut printed = Vec::new();
    if let Err(why) = nix(p, argv, &[], "the build", cancel, &mut |line| {
        if line.stream == Stream::Stdout {
            printed.push(line.text.clone());
        }
        say(Some(line.stream), &line.text);
    })
    .await?
    {
        return Ok(Err(why));
    }
    Ok(if printed.iter().any(|l| l == p.system.as_str()) {
        Ok(())
    } else {
        Err(
            "the build did not give the system the update dialog showed: the fleet changed"
                .to_owned(),
        )
    })
}

/// The copy to the machine, with auspex's ssh guards in `NIX_SSHOPTS`.
async fn copy(
    p: &DryRunParams<'_>,
    cancel: &CancellationToken,
    say: &(dyn Fn(Option<Stream>, &str) + Sync),
) -> Result<Result<(), String>, Cancelled> {
    let mut options = SshOptions::new(p.ssh.control_dir.as_str());
    options.connect_timeout = p.ssh.connect_timeout;
    options.operation = SshOperation::Copy;
    // No word of these has a space: the control directory and every option value are checked.
    let sshopts = match ssh_args(p.target, &options) {
        Ok(a) => a.join(" "),
        Err(e) => return Ok(Err(e.to_string())),
    };
    let argv = copy_argv(p.target, p.system)
        .into_iter()
        .map(OsString::from)
        .collect();
    nix(
        p,
        argv,
        &[("NIX_SSHOPTS", &sshopts)],
        "the copy to the machine",
        cancel,
        &mut |line| say(Some(line.stream), &line.text),
    )
    .await
}

/// Runs `nix` as an action runs it, handing each line to `line`.
async fn nix(
    p: &DryRunParams<'_>,
    argv: Vec<OsString>,
    env: &[(&str, &str)],
    what: &str,
    cancel: &CancellationToken,
    line: &mut (dyn FnMut(ClanLine) + Send),
) -> Result<Result<(), String>, Cancelled> {
    let cannot = |e: &std::io::Error| spawn_error("cannot run nix", p.nix, e);
    let mut cmd = match command(p.nix) {
        Ok(c) => c,
        Err(e) => return Ok(Err(cannot(&e))),
    };
    cmd.args(argv);
    apply_run_environment(&mut cmd);
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never");
    for (name, value) in env {
        cmd.env(name, value);
    }
    if let Some(dir) = p.flake.local_dir() {
        cmd.current_dir(dir);
    }
    let spawned = match spawn(cmd, false, OnExit::KillGroup, None) {
        Ok(s) => s,
        Err(e) => return Ok(Err(cannot(&e))),
    };
    let (tx, mut rx): (UnboundedSender<ClanLine>, _) = unbounded_channel();
    let work = stream(spawned, &p.run, cancel, tx);
    tokio::pin!(work);
    let mut last = String::new();
    let mut keep = |l: ClanLine| {
        if l.stream == Stream::Stderr && !l.text.trim().is_empty() {
            last.clone_from(&l.text);
        }
        line(l);
    };
    let ran: Result<ClanRun, ClanError> = loop {
        tokio::select! {
            biased;
            Some(l) = rx.recv() => keep(l),
            r = &mut work => break r?,
        }
    };
    while let Ok(l) = rx.try_recv() {
        keep(l);
    }
    Ok(match ran {
        Ok(run) if run.end.success() && !run.unread => Ok(()),
        Ok(_) => Err(format!("{what} failed: {}", sanitize_line(&last))),
        Err(e) => Err(format!("{what} failed: {e}")),
    })
}
