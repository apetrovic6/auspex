//! The two reads behind the vars tab (AUS-20).
//!
//! `clan vars check <machine>` and a `nix eval` of generator names. Both only read, and neither
//! one's output is kept beyond the names: not in an error, a log or a `Debug`.
//!
//! **What `clan vars check` does** (read in clan-cli, `clan_lib/vars/check.py`): it evaluates
//! the fleet and looks at files. It does not decrypt, prompt, write to the fleet or commit:
//! sops recipients are read from the encrypted file's metadata, and the age store's
//! health check only asks whether an identity exists. It is run by [`clan::run`] all the same:
//! no terminal, stdin on `/dev/null`, no askpass, its own process group.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::Duration;

use auspex_domain::fleet::{MachineClass, is_plain_name};
use auspex_domain::vars::{CheckParser, Findings, Listing, parse_listing};
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::clan::{self, ClanLine, RunEnd, RunParams, Stream};
use crate::nix::{FlakeRef, STDERR_CAP};
use crate::process::{
    End, Limits, OnExit, address_space_limit, command, describe_status, run, spawn_error,
};
use crate::text::lossy;

/// The longest line of clan's output looked at.
const LINE_CAP: usize = 8 * 1024;
/// The most lines of clan's output looked at.
const MAX_LINES: u64 = 20_000;
/// How much of the names' `nix eval` is read.
const NAMES_STDOUT_CAP: usize = 4 * 1024 * 1024;

/// What `nix eval` applies to `config.clan.core.vars.generators`: names and the share flag.
/// `attrNames` forces no file, so no value, prompt or script is evaluated.
pub const NAMES_APPLY: &str =
    "g: builtins.mapAttrs (_: v: { share = v.share; files = builtins.attrNames v.files; }) g";

/// The argv of `nix` for the names of `machine`'s generators.
#[must_use]
pub fn names_argv(flake: &FlakeRef, machine: &str, class: MachineClass) -> Vec<String> {
    let set = match class {
        MachineClass::Nixos => "nixosConfigurations",
        MachineClass::Darwin => "darwinConfigurations",
    };
    vec![
        "eval".to_owned(),
        "--json".to_owned(),
        "--impure".to_owned(),
        "--no-write-lock-file".to_owned(),
        "--apply".to_owned(),
        NAMES_APPLY.to_owned(),
        "--".to_owned(),
        format!(
            "{}#{set}.{machine}.config.clan.core.vars.generators",
            flake.as_str()
        ),
    ]
}

/// `nix` for the names: the argv and, as for `clan`, no prompts.
fn names_command(
    nix: &OsStr,
    flake: &FlakeRef,
    machine: &str,
    class: MachineClass,
) -> std::io::Result<tokio::process::Command> {
    let mut cmd = command(nix)?;
    cmd.args(names_argv(flake, machine, class));
    clan::apply_run_environment(&mut cmd);
    Ok(cmd)
}

/// Runs `clan vars check <machine>` and reads its record.
///
/// The inner error is auspex's own words.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired; clan's process group has been killed and reaped.
pub async fn check(
    program: &Path,
    flake: &FlakeRef,
    machine: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Result<Findings, String>, Cancelled> {
    // An empty name would check the whole fleet, one starting with `-` would be an option.
    if !is_plain_name(machine) {
        return Ok(Err("refused: not a machine name".to_owned()));
    }
    let args = ["vars", "check", machine].map(OsString::from);
    let params = RunParams {
        timeout,
        line_cap: LINE_CAP,
        max_lines: MAX_LINES,
    };
    let (tx, mut rx) = unbounded_channel::<ClanLine>();
    let mut parser = CheckParser::new(machine);
    let feed = |parser: &mut CheckParser, line: ClanLine| match line.stream {
        Stream::Stderr => parser.line(&line.text),
        Stream::Stdout => parser.stdout(&line.text),
    };
    let work = clan::run(program, flake, &args, &params, cancel, tx);
    tokio::pin!(work);
    let ran = loop {
        tokio::select! {
            ran = &mut work => break ran?,
            Some(line) = rx.recv() => feed(&mut parser, line),
        }
    };
    while let Ok(line) = rx.try_recv() {
        feed(&mut parser, line);
    }
    let ran = match ran {
        Ok(r) => r,
        Err(e) => return Ok(Err(e.to_string())),
    };
    if ran.lines_dropped > 0 || ran.unread {
        parser.lost();
    }
    Ok(match ran.end {
        RunEnd::TimedOut => Err(format!("clan vars check timed out after {timeout:?}")),
        RunEnd::Exited { code, .. } => parser.finish(code),
    })
}

/// Lists `machine`'s generators with `nix eval`.
///
/// The inner error never carries nix's stderr: a failing evaluation can print what it was
/// holding.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired; nix's process group has been killed and reaped.
pub async fn names(
    nix: &OsStr,
    flake: &FlakeRef,
    machine: &str,
    class: MachineClass,
    timeout: Duration,
    max_memory_mib: u32,
    cancel: &CancellationToken,
) -> Result<Result<Listing, String>, Cancelled> {
    if !is_plain_name(machine) {
        return Ok(Err("refused: not a machine name".to_owned()));
    }
    let what = "cannot list the generators";
    let cmd = match names_command(nix, flake, machine, class) {
        Ok(c) => c,
        Err(e) => return Ok(Err(spawn_error(what, nix, &e))),
    };
    let memory = address_space_limit(max_memory_mib);
    let limits = Limits {
        stdout: NAMES_STDOUT_CAP,
        stderr: STDERR_CAP,
        memory,
    };
    let deadline = Instant::now() + timeout;
    let ran = match run(cmd, None, OnExit::KillGroup, limits, deadline, cancel).await {
        Ok(r) => r,
        Err(e) => return Ok(Err(spawn_error(what, nix, &e))),
    };
    Ok(match ran.end {
        End::Cancelled => return Err(Cancelled),
        End::TimedOut => Err(format!("{what}: nix eval timed out after {timeout:?}")),
        End::Overflow => Err(format!("{what}: nix eval printed too much")),
        End::Exited(s) if !s.success() => {
            let status = describe_status(Some(s));
            let limit = memory.map_or_else(String::new, |bytes| {
                format!(
                    " (memory limited to {} MiB: eval.max_memory_mb)",
                    bytes >> 20
                )
            });
            Err(format!("{what}: nix eval {status}{limit}"))
        }
        End::Exited(_) => ran.whole_stdout().map_or_else(
            |_| Err(format!("{what}: its output was not read to the end")),
            |out| parse_listing(&lossy(out)),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_name_that_is_not_plain_starts_nothing() {
        let flake = FlakeRef::new("/nonexistent-fleet").expect("a reference");
        let cancel = CancellationToken::new();
        let nowhere = Path::new("/nonexistent-program");
        for name in ["", "-h", "--flake", "a b", "a.b"] {
            let checked = check(nowhere, &flake, name, Duration::from_secs(1), &cancel).await;
            let listed = names(
                nowhere.as_os_str(),
                &flake,
                name,
                MachineClass::Nixos,
                Duration::from_secs(1),
                64,
                &cancel,
            )
            .await;
            let refused = "refused: not a machine name".to_owned();
            assert_eq!(checked, Ok(Err(refused.clone())), "{name:?}");
            assert_eq!(listed, Ok(Err(refused)), "{name:?}");
        }
    }

    #[test]
    fn the_names_eval_is_given_no_way_to_prompt() {
        let flake = FlakeRef::new("/nonexistent-fleet").expect("a reference");
        let cmd = names_command("/nix".as_ref(), &flake, "m", MachineClass::Nixos).expect("cmd");
        let env: std::collections::BTreeMap<_, _> = cmd.as_std().get_envs().collect();
        for name in ["SSH_ASKPASS", "GIT_ASKPASS", "SUDO_ASKPASS"] {
            assert_eq!(env.get(OsStr::new(name)), Some(&None), "{name}");
        }
        assert_eq!(
            env.get(OsStr::new("SSH_ASKPASS_REQUIRE")),
            Some(&Some(OsStr::new("never")))
        );
    }

    #[test]
    fn a_mac_is_read_from_its_own_configurations() {
        let flake = FlakeRef::new("/nonexistent-fleet").expect("a reference");
        let last = |class| names_argv(&flake, "m", class).pop().expect("argv");
        assert!(
            last(MachineClass::Darwin)
                .ends_with("#darwinConfigurations.m.config.clan.core.vars.generators")
        );
        assert!(
            last(MachineClass::Nixos)
                .ends_with("#nixosConfigurations.m.config.clan.core.vars.generators")
        );
    }
}
