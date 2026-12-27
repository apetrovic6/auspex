//! Keep `Cargo.lock` covering the workspace after a generator edits it (RT-76).
//!
//! A generator that adds a member or a dependency (`cli add`, `add-shell`, `add-client`,
//! `cargo xtask add-database`, …) writes manifests and nothing else, and the lock catches up on
//! the next cargo command — unless the next thing that reads it is CI. Every pipeline stage runs
//! `--locked` against sources vendored from the committed lock, so a lock without the new
//! member's dependencies fails the delta dependency layer with "no matching package named
//! `boltffi` found", which names a crate rather than the stale file. That was auspex's first
//! `ci-pure`.
//!
//! The refresh also decides WHICH versions the new dependencies get. Resolved cold, cargo takes
//! the newest compatible release; the snapshot's lock (`nix/deps-base/Cargo.lock`, which `cli new`
//! leaves as the template's) already names a version of nearly every crate an archetype uses, and
//! the bottom dependency layer holds exactly those builds. So the snapshot's registry entries for
//! semver-compatibility slots the live lock lacks are appended first: cargo prefers a locked
//! version for a package it needs and prunes the entries nothing needs, which leaves the lock as
//! small as a cold resolve and its new crates as the ones the bottom layer already compiled —
//! without competing with versions the live lock has already moved ahead of the snapshot (RT-137).
//! Measured on `new --drop-example` + `add crux-app --shells tui`: 26 of 609 registry crates
//! outside the template's lock resolved cold, 0 of 603 seeded.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

/// The snapshot's lock, relative to the workspace root.
pub const SNAPSHOT_LOCK: &str = "nix/deps-base/Cargo.lock";

/// Re-resolve `root/Cargo.lock` for the workspace as it now stands.
///
/// New packages prefer the snapshot's versions. Resolution runs offline first (the vendored
/// sandbox, a laptop with a warm registry), then online; on failure the lock is left exactly as
/// it was found.
///
/// # Errors
///
/// When the live lock cannot be parsed, or `cargo metadata` fails both offline and online.
pub fn refresh(root: &Path) -> Result<()> {
    refresh_with(root, run)
}

/// Run one `cargo metadata`, which re-resolves its workspace's lock as a side effect. The error
/// is cargo's stderr, kept for the report `refresh` prints when both attempts fail.
fn run(mut command: Command) -> std::result::Result<(), String> {
    match command.output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
        Err(error) => Err(format!("could not run cargo: {error}")),
    }
}

/// One resolve of the workspace whose manifest is `manifest`: offline, or online.
fn metadata_command(manifest: &Path, offline: bool) -> Command {
    let mut command = Command::new("cargo");
    command
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(manifest)
        .stdout(Stdio::null());
    if offline {
        command.arg("--offline");
    }
    command
}

/// [`refresh`] with the command runner injected: `run(command)` runs one `cargo metadata` and
/// says whether it worked. Everything else, which commands and in what order, stays here, so
/// the tests see the commands cargo would get (`--offline` first, then without it) and the
/// restore after a double failure, without a registry or a network (RT-89). Only [`run`]
/// itself is left to the real-cargo tests in `main.rs`.
fn refresh_with(
    root: &Path,
    mut run: impl FnMut(Command) -> std::result::Result<(), String>,
) -> Result<()> {
    let lock_path = root.join("Cargo.lock");
    let manifest = root.join("Cargo.toml");
    let mut resolve = |offline| run(metadata_command(&manifest, offline));
    let original = std::fs::read_to_string(&lock_path).ok();
    let snapshot = std::fs::read_to_string(root.join(SNAPSHOT_LOCK)).ok();
    let seeded = match (&original, &snapshot) {
        (Some(live), Some(snapshot)) => {
            let (merged, added) = seed(live, snapshot)?;
            if added > 0 {
                std::fs::write(&lock_path, merged).context("writing the seeded Cargo.lock")?;
            }
            added
        }
        _ => 0,
    };

    // Offline first; its error is kept, because when the online attempt fails too the cause is
    // as likely a manifest the generator wrote as the network, and cargo's message says which.
    if let Err(offline) = resolve(true)
        && let Err(online) = resolve(false)
    {
        // The seeded entries are only useful to a resolve that ran; left behind, they are a
        // lock full of packages nothing uses.
        if let Some(original) = &original {
            std::fs::write(&lock_path, original).context("restoring Cargo.lock")?;
        }
        bail!(
            "could not re-resolve Cargo.lock for the new workspace. CI builds `--locked`, and a \
             lock without the new dependencies fails it: fix what cargo reports below, run any \
             cargo command, and commit Cargo.lock.\n\
             cargo metadata --offline:\n{offline}\n\
             cargo metadata:\n{online}"
        );
    }
    if seeded > 0 {
        println!(
            "  ✓ updated Cargo.lock (new dependencies prefer the versions in {SNAPSHOT_LOCK})"
        );
    } else {
        println!("  ✓ updated Cargo.lock");
    }
    Ok(())
}

/// A registry package's Cargo semver-compatibility slot: `(name, source, (major, minor, patch))`.
///
/// Cargo can lock at most one version per slot. Measured against `cargo metadata`, when a lockfile
/// carries two semver-compatible versions of the same crate (a bumped live entry plus an older
/// entry seeded from `nix/deps-base/Cargo.lock`), Cargo picks the lower version and downgrades the
/// live lock (RT-137). Skipping any slot already present in the live lock avoids that conflict,
/// while keying by slot rather than bare name still seeds genuinely absent incompatible tracks
/// (e.g. `syn 1.x` alongside `syn 2.x`) so new dependencies hit L0.
type CompatKey = (String, String, (u64, u64, u64));

/// Cargo's semver-compatibility slot for a `Cargo.lock` version string.
///
/// `major > 0` maps to `(major, 0, 0)`, `0.minor.x` (`minor > 0`) to `(0, minor, 0)`, and
/// `0.0.patch` to `(0, 0, patch)`. Build metadata (`+…`) is stripped before pre-release (`-…`)
/// because real lockfile versions carry `-` inside `+build` (e.g. `0.23.10+spec-1.0.0`,
/// `0.11.1+wasi-snapshot-preview1`).
fn semver_compat(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.split('+').next()?.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(match (major, minor) {
        (1.., _) => (major, 0, 0),
        (0, 1..) => (0, minor, 0),
        (0, 0) => (0, 0, patch),
    })
}

/// Compatibility key for a `registry+` `[[package]]` table, or `None` for path, git, or malformed
/// entries.
fn registry_compat_key(table: &toml_edit::Table) -> Option<CompatKey> {
    let field = |name: &str| table.get(name).and_then(toml_edit::Item::as_str);
    let source = field("source")?;
    if !source.starts_with("registry+") {
        return None;
    }
    let compat = semver_compat(field("version")?)?;
    Some((field("name")?.to_owned(), source.to_owned(), compat))
}

/// Append the snapshot's registry packages for semver-compatibility slots the live lock lacks.
///
/// Returns the merged text and how many entries were added. Entries whose `(name, source,
/// semver_compat)` slot is already present in `live` are skipped so an older snapshot never
/// competes with (and downgrades) an already-locked dependency; absent incompatible tracks (such
/// as `syn 1.x` when `live` only locks `syn 2.x`) are still seeded. Git and path packages are not
/// carried: a git entry pins a rev the live tree may have moved on from, and path packages are
/// workspace members. The locks are edited as TOML documents, not as text, so line endings,
/// `[metadata]` or `[[patch.unused]]` tables in either file cannot leak into the other; a snapshot
/// that does not parse seeds nothing (seeding is an optimisation, the resolve still runs).
///
/// # Errors
///
/// When the live lock is not valid TOML.
pub fn seed(live: &str, snapshot: &str) -> Result<(String, usize)> {
    let mut document = live
        .parse::<toml_edit::DocumentMut>()
        .context("parsing Cargo.lock")?;
    let Ok(snapshot) = snapshot.parse::<toml_edit::DocumentMut>() else {
        return Ok((live.to_owned(), 0));
    };
    let Some(candidates) = snapshot
        .get("package")
        .and_then(toml_edit::Item::as_array_of_tables)
    else {
        return Ok((live.to_owned(), 0));
    };
    let mut present: HashSet<CompatKey> = document
        .get("package")
        .and_then(toml_edit::Item::as_array_of_tables)
        .map(|packages| packages.iter().filter_map(registry_compat_key).collect())
        .unwrap_or_default();

    let additions: Vec<toml_edit::Table> = candidates
        .iter()
        .filter(|table| registry_compat_key(table).is_some_and(|key| present.insert(key)))
        .cloned()
        .collect();
    if additions.is_empty() {
        return Ok((live.to_owned(), 0));
    }
    let added = additions.len();
    let packages = document
        .entry("package")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .context("Cargo.lock's `package` is not an array of tables")?;
    for table in additions {
        packages.push(table);
    }
    Ok((document.to_string(), added))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
        [[package]]\nname = \"serde\"\nversion = \"1.0.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"aa\"\n";

    const SNAPSHOT: &str = "version = 4\n\n[[package]]\nname = \"counter\"\nversion = \"0.1.0\"\n\n\
        [[package]]\nname = \"serde\"\nversion = \"1.0.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"aa\"\n\n\
        [[package]]\nname = \"boltffi\"\nversion = \"0.3.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"bb\"\ndependencies = [\n \"serde\",\n]\n\n\
        [[package]]\nname = \"forked\"\nversion = \"0.1.0\"\nsource = \"git+https://example.com/forked?rev=1#1\"\n";

    #[test]
    fn only_the_snapshots_missing_registry_packages_are_appended() {
        let (merged, added) = seed(LIVE, SNAPSHOT).expect("seed");
        assert_eq!(added, 1, "{merged}");
        let names = names(&merged);
        assert_eq!(
            names,
            [
                ("app".to_owned(), "0.1.0".to_owned()),
                ("serde".to_owned(), "1.0.1".to_owned()),
                ("boltffi".to_owned(), "0.3.0".to_owned()),
            ],
            "the workspace member and the git package stay out, serde is not duplicated"
        );
        assert!(
            merged.contains("dependencies = [\n \"serde\",\n]"),
            "{merged}"
        );
    }

    fn names(lock: &str) -> Vec<(String, String)> {
        let document = lock
            .parse::<toml_edit::DocumentMut>()
            .expect("the lock parses");
        document["package"]
            .as_array_of_tables()
            .expect("packages")
            .iter()
            .map(|t| {
                (
                    t["name"].as_str().expect("name").to_owned(),
                    t["version"].as_str().expect("version").to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn crlf_and_trailing_tables_neither_hide_entries_nor_leak() {
        let snapshot = format!("{SNAPSHOT}\n[metadata]\nold = \"v1\"\n").replace('\n', "\r\n");
        let live = format!("{LIVE}\n[metadata]\nmine = \"kept\"\n");
        let (merged, added) = seed(&live, &snapshot).expect("seed");
        assert_eq!(added, 1, "{merged}");
        assert!(names(&merged).contains(&("boltffi".to_owned(), "0.3.0".to_owned())));
        assert!(merged.contains("mine = \"kept\""), "{merged}");
        assert!(!merged.contains("old = "), "{merged}");
    }

    #[test]
    fn a_snapshot_that_does_not_parse_seeds_nothing() {
        let (merged, added) = seed(LIVE, "[[package]\nname = ").expect("seed");
        assert_eq!((merged.as_str(), added), (LIVE, 0));
    }

    /// A workspace root holding the live lock `LIVE` and the snapshot lock `SNAPSHOT`, which
    /// seeds one package (`boltffi`) into it.
    fn workspace() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("a temporary directory");
        std::fs::write(root.path().join("Cargo.lock"), LIVE).expect("the live lock");
        let snapshot = root.path().join(SNAPSHOT_LOCK);
        std::fs::create_dir_all(snapshot.parent().expect("a parent")).expect("nix/deps-base");
        std::fs::write(snapshot, SNAPSHOT).expect("the snapshot lock");
        root
    }

    fn lock(root: &Path) -> String {
        std::fs::read_to_string(root.join("Cargo.lock")).expect("the lock")
    }

    #[test]
    fn both_resolves_failing_restore_the_lock_as_it_was_found() {
        let root = workspace();
        let mut calls = Vec::new();
        let error = refresh_with(root.path(), |command| {
            let offline = attempt(&command, root.path());
            // Each resolve sees the seeded lock, so the restore below undoes a real write.
            assert!(
                lock(root.path()).contains("boltffi"),
                "seeded before resolving"
            );
            calls.push(offline);
            Err(format!("resolve failed (offline: {offline})"))
        })
        .expect_err("two failed resolves fail the refresh");
        assert_eq!(calls, [true, false]);
        assert_eq!(
            lock(root.path()),
            LIVE,
            "the seeded entries are rolled back"
        );
        let message = format!("{error:#}");
        assert!(
            message.contains("resolve failed (offline: true)")
                && message.contains("resolve failed (offline: false)"),
            "both of cargo's errors are reported: {message}"
        );
    }

    #[test]
    fn a_failed_offline_resolve_falls_back_to_an_online_one() {
        let root = workspace();
        let mut calls = Vec::new();
        refresh_with(root.path(), |command| {
            let offline = attempt(&command, root.path());
            calls.push(offline);
            if offline {
                return Err("no cached index".to_owned());
            }
            std::fs::write(root.path().join("Cargo.lock"), "resolved online")
                .map_err(|e| e.to_string())
        })
        .expect("the online resolve succeeds");
        assert_eq!(calls, [true, false], "offline first, online second");
        assert_eq!(lock(root.path()), "resolved online", "cargo's lock is kept");
    }

    #[test]
    fn a_successful_offline_resolve_does_not_go_online() {
        let root = workspace();
        let mut calls = Vec::new();
        refresh_with(root.path(), |command| {
            let offline = attempt(&command, root.path());
            calls.push(offline);
            Ok(())
        })
        .expect("the offline resolve succeeds");
        assert_eq!(calls, [true]);
        assert!(
            lock(root.path()).contains("boltffi"),
            "the seeded lock stays"
        );
    }

    /// Checks that `command` is the `cargo metadata` resolve of `root`'s workspace, and says
    /// whether it is the offline attempt. What cargo is told, not a flag beside it: `--offline`
    /// on the command is what keeps a sandbox or a laptop off the network (RT-89 review, F2).
    fn attempt(command: &Command, root: &Path) -> bool {
        assert_eq!(command.get_program(), "cargo");
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args.first().map(String::as_str),
            Some("metadata"),
            "{args:?}"
        );
        let at = args
            .iter()
            .position(|a| a == "--manifest-path")
            .expect("--manifest-path");
        assert_eq!(
            Path::new(&args[at + 1]),
            root.join("Cargo.toml"),
            "{args:?}"
        );
        // `--frozen` and `--locked` forbid the very rewrite the refresh is for.
        assert!(
            !args.iter().any(|a| a == "--frozen" || a == "--locked"),
            "{args:?}"
        );
        args.iter().any(|a| a == "--offline")
    }

    // `refresh` itself, with the real `cargo metadata`, is tested from the binary's tests
    // (`mains_effects_refresh_the_lock_with_cargo`), not here: a child process spawned from this
    // test binary inherits, between fork and exec, the descriptors `recipe`'s tests hold flocks
    // on, and their re-lock then fails as "held by another generator" (measured: 30 of 60 runs).

    #[test]
    fn a_lock_that_already_covers_the_snapshot_is_unchanged() {
        let (merged, added) = seed(LIVE, LIVE).expect("seed");
        assert_eq!(added, 0);
        assert_eq!(merged, LIVE);
    }

    fn registry_pkg(name: &str, version: &str) -> String {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             checksum = \"00\"\n"
        )
    }

    #[test]
    fn semver_compat_parses_tracks_build_metadata_and_prereleases() {
        assert_eq!(semver_compat("1.0.157"), Some((1, 0, 0)));
        assert_eq!(semver_compat("1.0.151"), Some((1, 0, 0)));
        assert_eq!(semver_compat("2.5.9"), Some((2, 0, 0)));
        assert_eq!(semver_compat("2.0.0-beta.1"), Some((2, 0, 0)));
        assert_eq!(semver_compat("0.2.19"), Some((0, 2, 0)));
        assert_eq!(semver_compat("0.2.17"), Some((0, 2, 0)));
        assert_eq!(semver_compat("0.23.10+spec-1.0.0"), Some((0, 23, 0)));
        assert_eq!(
            semver_compat("0.11.1+wasi-snapshot-preview1"),
            Some((0, 11, 0))
        );
        assert_eq!(semver_compat("0.0.8-zed"), Some((0, 0, 8)));
        assert_eq!(semver_compat("0.0.9"), Some((0, 0, 9)));
        assert_eq!(semver_compat("0.0.0-alpha.1"), Some((0, 0, 0)));
        assert_eq!(semver_compat("1.2"), None);
        assert_eq!(semver_compat("1.2.3.4"), None);
        assert_eq!(semver_compat("not-a-version"), None);
    }

    #[test]
    fn already_locked_semver_compatible_tracks_are_not_seeded() {
        let live = [
            "version = 4\n".to_owned(),
            registry_pkg("pin-project-lite", "0.2.19"),
            registry_pkg("serde_json", "1.0.157"),
            registry_pkg("url", "2.5.9"),
            registry_pkg("form_urlencoded", "1.2.3"),
            registry_pkg("toml_edit", "0.23.10+spec-1.0.0"),
            registry_pkg("zed_dep", "0.0.8-zed"),
            registry_pkg("pinned_older", "1.0.1"),
        ]
        .join("\n");
        let snapshot = [
            "version = 4\n".to_owned(),
            registry_pkg("pin-project-lite", "0.2.17"),
            registry_pkg("serde_json", "1.0.151"),
            registry_pkg("url", "2.5.8"),
            registry_pkg("form_urlencoded", "1.2.2"),
            registry_pkg("toml_edit", "0.23.9+spec-1.0.0"),
            registry_pkg("zed_dep", "0.0.8"),
            registry_pkg("pinned_older", "1.0.5"),
            registry_pkg("boltffi", "0.3.0"),
        ]
        .join("\n");

        let (merged, added) = seed(&live, &snapshot).expect("seed");
        assert_eq!(added, 1, "{merged}");
        let got = names(&merged);
        assert!(got.contains(&("boltffi".to_owned(), "0.3.0".to_owned())));
        assert!(!got.contains(&("pin-project-lite".to_owned(), "0.2.17".to_owned())));
        assert!(!got.contains(&("serde_json".to_owned(), "1.0.151".to_owned())));
        assert!(!got.contains(&("url".to_owned(), "2.5.8".to_owned())));
        assert!(!got.contains(&("form_urlencoded".to_owned(), "1.2.2".to_owned())));
        assert!(!got.contains(&("toml_edit".to_owned(), "0.23.9+spec-1.0.0".to_owned())));
        assert!(!got.contains(&("zed_dep".to_owned(), "0.0.8".to_owned())));
        assert!(!got.contains(&("pinned_older".to_owned(), "1.0.5".to_owned())));
    }

    #[test]
    fn missing_semver_incompatible_tracks_are_still_seeded() {
        let live = [
            "version = 4\n".to_owned(),
            registry_pkg("syn", "2.0.119"),
            registry_pkg("toml_edit", "0.23.10+spec-1.0.0"),
            registry_pkg("zed_dep", "0.0.8-zed"),
        ]
        .join("\n");
        let snapshot = [
            "version = 4\n".to_owned(),
            registry_pkg("syn", "1.0.109"),
            registry_pkg("syn", "2.0.100"),
            registry_pkg("toml_edit", "0.25.13+spec-1.1.0"),
            registry_pkg("zed_dep", "0.0.7"),
        ]
        .join("\n");

        let (merged, added) = seed(&live, &snapshot).expect("seed");
        assert_eq!(added, 3, "{merged}");
        let got = names(&merged);
        assert!(got.contains(&("syn".to_owned(), "1.0.109".to_owned())));
        assert!(got.contains(&("toml_edit".to_owned(), "0.25.13+spec-1.1.0".to_owned())));
        assert!(got.contains(&("zed_dep".to_owned(), "0.0.7".to_owned())));
        assert!(
            !got.contains(&("syn".to_owned(), "2.0.100".to_owned())),
            "live already locks syn 2.x: {merged}"
        );
    }

    #[test]
    fn workspace_member_does_not_block_registry_seed_and_snapshot_duplicates_seed_once() {
        let live = "version = 4\n\n[[package]]\nname = \"foo\"\nversion = \"0.1.0\"\n";
        let snapshot = [
            "version = 4\n".to_owned(),
            registry_pkg("foo", "0.1.5"),
            registry_pkg("foo", "0.1.2"),
        ]
        .join("\n");

        let (merged, added) = seed(live, &snapshot).expect("seed");
        assert_eq!(added, 1, "{merged}");
        let got = names(&merged);
        assert!(got.contains(&("foo".to_owned(), "0.1.5".to_owned())));
        assert!(!got.contains(&("foo".to_owned(), "0.1.2".to_owned())));
    }

    #[test]
    fn refresh_does_not_seed_lagging_snapshot_entries_for_locked_tracks() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let live = format!(
            "version = 4\n\n{}",
            registry_pkg("pin-project-lite", "0.2.19")
        );
        let snapshot = format!(
            "version = 4\n\n{}",
            registry_pkg("pin-project-lite", "0.2.17")
        );
        std::fs::write(root.path().join("Cargo.lock"), &live).expect("the live lock");
        let snapshot_path = root.path().join(SNAPSHOT_LOCK);
        std::fs::create_dir_all(snapshot_path.parent().expect("a parent")).expect("nix/deps-base");
        std::fs::write(snapshot_path, snapshot).expect("the snapshot lock");

        refresh_with(root.path(), |command| {
            let _ = attempt(&command, root.path());
            assert_eq!(
                lock(root.path()),
                live,
                "Cargo must never see the stale snapshot version alongside the bumped live lock"
            );
            Ok(())
        })
        .expect("refresh succeeds");
    }
}
