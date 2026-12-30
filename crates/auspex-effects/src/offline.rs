//! How `nix` is run so that it neither fetches nor builds: the option diff (AUS-22) and the
//! comparison of machines (AUS-24) share it.
//!
//! `--offline` only turns substituters off: a flake input that is not in the store would still
//! be fetched. So `git` may use the `file` protocol alone and every download of `nix`'s own goes
//! to a proxy that is not there. `--max-jobs 0` and no builders keep the daemon from building,
//! and so from fetching, anything for an import-from-derivation. Mercurial obeys neither (its
//! ssh does not use the proxy), so `nix` finds an `hg` of auspex's first, which does nothing
//! and fails: a flake that needs `hg` run cannot be evaluated this way.

use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::inspect::clean;

/// Where no proxy listens (the discard port), for every download `nix` would make.
const DEAD_PROXY: &str = "http://127.0.0.1:1";

/// What stands where `hg` is looked for.
const NO_HG: &str = "#!/bin/sh\necho 'auspex runs no hg here' >&2\nexit 1\n";

/// What [`NO_HG`] says when it is run.
const NO_HG_SAYS: &[u8] = b"auspex runs no hg here\n";

/// The options, for any `nix` command.
pub const ARGS: [&str; 7] = [
    "--offline",
    // The dead proxy answers at once; do not try it again and again.
    "--download-attempts",
    "1",
    "--max-jobs",
    "0",
    "--builders",
    "",
];

/// The directory of the `hg` that does nothing. It must outlive the `nix` it was made for.
#[must_use = "the directory goes when this is dropped"]
pub struct NoHg(
    #[cfg_attr(not(test), expect(dead_code, reason = "held for its drop"))] tempfile::TempDir,
);

/// Runs the stand-in once. Where it cannot be run (a temporary directory mounted `noexec`, no
/// `/bin/sh`), looking for `hg` along `PATH` would go on to the user's.
fn stands_in(hg: &Path) -> io::Result<()> {
    let mut tries = 0;
    let ran = loop {
        match std::process::Command::new(hg).stdin(Stdio::null()).output() {
            // A process started meanwhile by another thread still holds the file as written.
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
            ran => break ran,
        }
    };
    let why = match ran {
        Ok(out) if out.stderr == NO_HG_SAYS && !out.status.success() => return Ok(()),
        Ok(_) => "it did not answer as it should".to_owned(),
        Err(e) => e.to_string(),
    };
    Err(io::Error::other(format!(
        "auspex's stand-in for hg cannot be run in the temporary directory: {why}"
    )))
}

/// The environment that goes with [`ARGS`]. Fails when the `hg` stand-in cannot be written or
/// run, and then `nix` must not be run.
pub fn env(cmd: &mut tokio::process::Command) -> io::Result<NoHg> {
    cmd.env("GIT_ALLOW_PROTOCOL", "file");
    for name in ["http_proxy", "https_proxy", "ftp_proxy", "all_proxy"] {
        cmd.env(name, DEAD_PROXY)
            .env(name.to_ascii_uppercase(), DEAD_PROXY);
    }
    cmd.env_remove("NO_PROXY").env_remove("no_proxy");

    let dir = tempfile::Builder::new().prefix("auspex-no-hg-").tempdir()?;
    let hg = dir.path().join("hg");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&hg)?
        .write_all(NO_HG.as_bytes())?;
    stands_in(&hg)?;
    let set = cmd
        .as_std()
        .get_envs()
        .find(|(name, _)| *name == "PATH")
        .and_then(|(_, value)| value.map(ToOwned::to_owned));
    let path = set.or_else(|| std::env::var_os("PATH")).unwrap_or_default();
    let first = std::iter::once(dir.path().to_path_buf());
    let joined = std::env::join_paths(first.chain(std::env::split_paths(&path)))
        .map_err(io::Error::other)?;
    cmd.env("PATH", joined);
    Ok(NoHg(dir))
}

/// The first line of nix's own message in `said`. A configuration's text further along it, in
/// a trace or quoted inside another message, is not looked at.
fn message(said: &str) -> String {
    let text = clean::error_text(said.as_bytes(), false);
    let first = text.lines().next().unwrap_or_default();
    first.strip_prefix("error: ").unwrap_or(first).to_owned()
}

/// Whether `nix` failed for wanting something from the network.
pub fn wanted_the_network(said: &str) -> bool {
    let message = message(said);
    [
        "unable to download",
        "Failed to fetch git repository",
        // An archive that is read while it downloads.
        "Failed to open archive (Source threw exception: error: unable to download",
    ]
        .iter()
        .any(|m| message.starts_with(m))
        // git says why on a line of its own, before nix says that it failed.
        || (message.starts_with("program ")
            && said.lines().any(|l| l.starts_with("fatal: transport '")))
}

/// Whether it failed for wanting to build something.
pub fn wanted_to_build(said: &str) -> bool {
    let message = message(said);
    // The second is how nix 2.35 puts a build no slot will ever take. With the store's path: a
    // package may say "Cannot build …" of itself.
    ["Unable to start any build", "Cannot build '/nix/store/"]
        .iter()
        .any(|m| message.starts_with(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `cmd` does with the variable: its value, or `(removed)`.
    fn env_of(cmd: &tokio::process::Command, name: &str) -> Option<String> {
        let (_, value) = cmd.as_std().get_envs().find(|(n, _)| *n == name)?;
        Some(value.map_or_else(|| "(removed)".to_owned(), |v| v.to_string_lossy().into()))
    }

    #[test]
    fn no_address_is_left_to_go_round_the_dead_proxy() {
        let mut cmd = tokio::process::Command::new("true");
        cmd.env("NO_PROXY", "example.invalid")
            .env("no_proxy", "example.invalid");
        let _no_hg = env(&mut cmd).unwrap();
        for name in ["NO_PROXY", "no_proxy"] {
            assert_eq!(env_of(&cmd, name).as_deref(), Some("(removed)"), "{name}");
        }
        assert_eq!(env_of(&cmd, "https_proxy").as_deref(), Some(DEAD_PROXY));
    }

    /// A fake `hg` first on the user's `PATH` is never reached, whatever it is asked.
    #[tokio::test]
    async fn no_hg_of_the_users_is_started() {
        let users = tempfile::tempdir().unwrap();
        let ran = users.path().join("ran");
        let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\n", ran.display());
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(users.path().join("hg"))
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args([
            "-c",
            "hg clone ssh://invalid.invalid/x; hg clone http://invalid.invalid/x",
        ])
        .env("PATH", users.path());
        let no_hg = env(&mut cmd).unwrap();
        let out = cmd.output().await.unwrap();
        assert!(!ran.exists(), "the user's hg ran");
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(said.matches("auspex runs no hg").count(), 2, "{said}");
        let dir = no_hg.0.path().to_path_buf();
        drop(no_hg);
        assert!(!dir.exists());
    }

    /// As in a directory mounted `noexec`: `PATH` would be followed past it.
    #[test]
    fn a_stand_in_that_cannot_be_run_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        for (name, mode, text, says) in [
            ("not-allowed", 0o600, NO_HG, "ermission"),
            ("no-shell", 0o700, "#!/nowhere/sh\n", "No such file"),
            ("another", 0o700, "#!/bin/sh\nexit 1\n", "did not answer"),
        ] {
            let path = dir.path().join(name);
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&path)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
            let why = stands_in(&path).unwrap_err().to_string();
            assert!(why.contains(says), "{name}: {why}");
        }
    }

    #[test]
    fn only_nixs_own_message_says_what_it_wanted() {
        for own in [
            "error: unable to download 'http://x.invalid/a': Couldn't connect",
            "fatal: transport 'http' not allowed\nerror: program 'git' failed with exit code 128",
            "error:\n       … while fetching\n\n       error: unable to download 'x'",
        ] {
            assert!(wanted_the_network(own), "{own}");
        }
        assert!(wanted_to_build("error: Cannot build '/nix/store/a.drv'."));
        for theirs in [
            "error: foo is required to build bar",
            "error: we are unable to download it",
            "error: a 'max-jobs' setting of 0",
            "trace: Cannot build it\nerror: boom: transport 'http' not allowed",
            "error: the Cannot build case",
            "error: Cannot build Swift for this platform",
        ] {
            assert!(!wanted_the_network(theirs), "{theirs}");
            assert!(!wanted_to_build(theirs), "{theirs}");
        }
    }
}
