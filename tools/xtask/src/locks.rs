//! The two locks have to agree about the inputs both of them consume.
//!
//! `flake.lock` is canonical (decision 1): it is what a product carries, what `nix build`
//! reads, and what `nix/template-pin.nix` gets the origin revision from. `devenv.lock` is
//! what the dev shell and CI build with, and it is a *different lock file* — devenv has its
//! own inputs (devenv itself, git-hooks) and its own resolver, so the two
//! cannot be one file.
//!
//! They therefore drift, and the drift is invisible until it bites: `rust-overlay` at two
//! revisions is two toolchains, so the dev shell's clippy and the flake's crane build use
//! different compilers while both are called "the pinned toolchain"; `connectrpc` at two
//! revisions is two sets of buf plugins, so the committed generated code is checked against
//! one and products generate with the other. A dev shell that resolves a different nixpkgs
//! than the flake is the same class of bug with a larger blast radius.
//!
//! `just lock::sync` is the one command that rewrites `devenv.yaml`'s URLs to the revisions
//! `flake.lock` holds; this check is what proves it was run. It runs in `cargo xtask check`,
//! so a lock bump that touches one file and not the other fails with both revisions named.

use std::path::Path;

use anyhow::{Context as _, Result};
use serde_json::Value;

/// The inputs both locks carry, and which therefore have to be at the same revision.
///
/// Named rather than computed as "every input the two have in common": devenv and git-hooks
/// are devenv's alone by design, and the point of this list is that these four are *not*.
pub const SHARED_INPUTS: &[&str] = &["nixpkgs", "crane", "rust-overlay", "connectrpc"];

/// Compare the shared inputs' locked revisions, reporting each disagreement.
///
/// # Errors
///
/// Returns an error only if a lock file exists and cannot be read or parsed. A product that
/// has switched off devenv has no `devenv.lock`, and there is then nothing to compare — that
/// is not a problem, because a second lock is the only thing that could disagree.
pub fn check(root: &Path, checked: &mut usize, problems: &mut Vec<String>) -> Result<()> {
    let flake_path = root.join("flake.lock");
    let devenv_path = root.join("devenv.lock");

    if !devenv_path.is_file() {
        // Devenv removed on purpose (`docs/adr/0026`'s "delete devenv.* and the devenv-only
        // nix/*.nix, and nothing else"). One lock cannot drift from itself.
        *checked += 1;
        return Ok(());
    }

    let flake = read_lock(&flake_path)?;
    let devenv = read_lock(&devenv_path)?;
    *checked += 2;

    for name in SHARED_INPUTS {
        *checked += 1;
        let flake_rev = locked_rev(&flake, name);
        let devenv_rev = locked_rev(&devenv, name);
        match (flake_rev, devenv_rev) {
            (None, None) => {
                problems.push(format!(
                    "{name} is in neither lock — SHARED_INPUTS names it, so either both files \
                     should carry it or the list should not name it"
                ));
            }
            (Some(rev), None) => problems.push(format!(
                "{name} is locked at {rev} in flake.lock but is not a devenv input at all — \
                 the dev shell and the flake cannot agree about an input only one of them has"
            )),
            (None, Some(rev)) => problems.push(format!(
                "{name} is locked at {rev} in devenv.lock but is not a flake input at all — \
                 flake.lock is canonical, so the flake needs the input or devenv does not"
            )),
            (Some(flake_rev), Some(devenv_rev)) if flake_rev != devenv_rev => {
                problems.push(format!(
                    "{name} is locked at two revisions: flake.lock has {flake_rev}, \
                     devenv.lock has {devenv_rev}. flake.lock is canonical — run \
                     `just lock::sync` to point devenv.yaml at the flake's revisions"
                ));
            }
            (Some(_), Some(_)) => {}
        }
    }

    Ok(())
}

/// `wasm-bindgen` in Cargo.lock must match the `wasm-bindgen-cli` the web build pins (RT-153).
///
/// trunk runs the CLI over the crate's output, and a newer CLI refuses an older crate, so the
/// two move together. `nix/web.nix` and `nix/pipeline/pipeline.nix` each carry the versioned
/// alias (`wasm-bindgen-cli_0_2_129`); either one that disagrees with the lock is a problem.
///
/// # Errors
///
/// Returns an error only if a `Cargo.lock` that exists cannot be read or parsed. A product
/// without a `wasm-bindgen` crate has no web shell and nothing to compare.
pub fn check_wasm_bindgen_cli(
    root: &Path,
    checked: &mut usize,
    problems: &mut Vec<String>,
) -> Result<()> {
    let Some(crate_version) = cargo_package_version(root, "wasm-bindgen")? else {
        // No web shell: no `wasm-bindgen` crate, and nothing to compare the CLI against.
        *checked += 1;
        return Ok(());
    };
    for file in ["nix/web.nix", "nix/pipeline/pipeline.nix"] {
        *checked += 1;
        let path = root.join(file);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(cli) = wasm_bindgen_cli_version(&text) else {
            continue;
        };
        if cli != crate_version {
            problems.push(format!(
                "{file} pins {cli} but Cargo.lock locks wasm-bindgen {crate_version}: the \
                 `wasm-bindgen-cli` alias moves with the crate, so `cargo update -p \
                 wasm-bindgen` must also change it here"
            ));
        }
    }
    Ok(())
}

/// The `wasm-bindgen` crate version a `Cargo.lock` resolves, if it locks it at all.
fn cargo_package_version(root: &Path, name: &str) -> Result<Option<String>> {
    let path = root.join("Cargo.lock");
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).context("reading Cargo.lock")?;
    let lock: toml::Table = toml::from_str(&text).context("parsing Cargo.lock")?;
    Ok(lock
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .find(|package| package.get("name").and_then(toml::Value::as_str) == Some(name))
        .and_then(|package| package.get("version").and_then(toml::Value::as_str))
        .map(ToOwned::to_owned))
}

/// The version a nix file pins as `wasm-bindgen-cli_<x_y_z>`, with underscores turned back
/// into dots: `wasm-bindgen-cli_0_2_129` → `0.2.129`.
fn wasm_bindgen_cli_version(text: &str) -> Option<String> {
    let prefix = "wasm-bindgen-cli_";
    let version = text
        .find(prefix)
        .map(|start| &text[start + prefix.len()..])?
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '_')
        .collect::<String>();
    (!version.is_empty()).then(|| version.replace('_', "."))
}

fn read_lock(path: &Path) -> Result<Value> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// The `locked.rev` a lock records for a root input, if it has both the input and a revision.
///
/// Resolved through the root node's `inputs` rather than by guessing a node name: a lock file
/// is free to name the node anything (`nixpkgs_2` in `devenv.lock`, because devenv resolves
/// its own nixpkgs first), and only the root's mapping is meaningful.
fn locked_rev(lock: &Value, name: &str) -> Option<String> {
    let root = lock.get("root")?.as_str()?;
    let nodes = lock.get("nodes")?.as_object()?;
    let inputs = nodes.get(root)?.get("inputs")?.as_object()?;
    let node = inputs.get(name)?.as_str()?;
    nodes
        .get(node)?
        .get("locked")?
        .get("rev")?
        .as_str()
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    /// A lock with `inputs` mapped into node names, the way Nix writes one.
    fn lock(root: &str, inputs: &[(&str, &str)]) -> Value {
        let mut nodes = serde_json::Map::new();
        let mut root_inputs = serde_json::Map::new();
        for (name, rev) in inputs {
            // Every node gets its own node name, the way a lock with a repeated input does.
            let node_name = format!("{name}_node");
            nodes.insert(
                node_name.clone(),
                json!({ "locked": { "rev": rev, "type": "github" } }),
            );
            root_inputs.insert((*name).to_owned(), json!(node_name));
        }
        nodes.insert(root.to_owned(), json!({ "inputs": root_inputs }));
        json!({ "nodes": nodes, "root": root, "version": 7 })
    }

    fn repo(flake: &Value, devenv: &Value) -> TempDir {
        let dir = TempDir::new().expect("a temp dir");
        std::fs::write(dir.path().join("flake.lock"), flake.to_string()).expect("write flake.lock");
        std::fs::write(dir.path().join("devenv.lock"), devenv.to_string())
            .expect("write devenv.lock");
        dir
    }

    fn problems(dir: &Path) -> Vec<String> {
        let mut checked = 0;
        let mut problems = Vec::new();
        check(dir, &mut checked, &mut problems).expect("the fixture parses");
        problems
    }

    fn agreeing(rev: &str) -> Value {
        lock(
            "root",
            &SHARED_INPUTS
                .iter()
                .map(|name| (*name, rev))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn two_locks_at_the_same_revisions_are_silent() {
        let dir = repo(&agreeing("aaa"), &agreeing("aaa"));
        assert_eq!(problems(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn a_drifted_input_is_reported_with_both_revisions() {
        let flake = lock(
            "root",
            &[
                ("nixpkgs", "flake-nixpkgs"),
                ("crane", "same"),
                ("rust-overlay", "same"),
                ("connectrpc", "same"),
            ],
        );
        let devenv = lock(
            "root",
            &[
                ("nixpkgs", "devenv-nixpkgs"),
                ("crane", "same"),
                ("rust-overlay", "same"),
                ("connectrpc", "same"),
            ],
        );
        let dir = repo(&flake, &devenv);

        let problems = problems(dir.path());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("flake-nixpkgs") && problems[0].contains("devenv-nixpkgs"),
            "the failure must name both revisions, got: {}",
            problems[0]
        );
        assert!(
            problems[0].contains("just lock::sync"),
            "the failure must say how to fix it, got: {}",
            problems[0]
        );
    }

    #[test]
    fn an_input_only_one_lock_has_is_reported_rather_than_skipped() {
        let flake = lock("root", &[("nixpkgs", "aaa")]);
        let devenv = lock("root", &[("nixpkgs", "aaa"), ("crane", "bbb")]);
        let dir = repo(&flake, &devenv);

        let problems = problems(dir.path());
        assert!(
            problems.iter().any(|p| p.contains("crane")),
            "an input one lock does not have is drift too: {problems:?}"
        );
    }

    #[test]
    fn a_product_without_devenv_has_nothing_to_compare() {
        let dir = TempDir::new().expect("a temp dir");
        std::fs::write(dir.path().join("flake.lock"), agreeing("aaa").to_string())
            .expect("write flake.lock");

        assert_eq!(problems(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn the_node_name_is_read_from_the_root_rather_than_guessed() {
        // `devenv.lock` really does call its nixpkgs node `nixpkgs_2`, because devenv resolves
        // its own nixpkgs first. A check that guessed the node name would fail on a lock that is
        // perfectly consistent.
        let dir = TempDir::new().expect("a temp dir");
        let flake = json!({
            "nodes": {
                "root": { "inputs": { "nixpkgs": "nixpkgs" } },
                "nixpkgs": { "locked": { "rev": "same" } }
            },
            "root": "root"
        });
        let devenv = json!({
            "nodes": {
                "root": { "inputs": { "nixpkgs": "nixpkgs_2" } },
                "nixpkgs": { "locked": { "rev": "someone-elses" } },
                "nixpkgs_2": { "locked": { "rev": "same" } }
            },
            "root": "root"
        });
        std::fs::write(dir.path().join("flake.lock"), flake.to_string()).expect("write flake.lock");
        std::fs::write(dir.path().join("devenv.lock"), devenv.to_string())
            .expect("write devenv.lock");

        // The other three shared inputs are absent from both locks, which is reported; what
        // matters here is that nixpkgs itself is not one of the findings.
        let problems = problems(dir.path());
        assert!(
            !problems
                .iter()
                .any(|p| p.contains("nixpkgs is locked at two")),
            "the root's node mapping must be followed, got: {problems:?}"
        );
    }

    fn wasm_bindgen_lock(version: &str) -> String {
        format!(
            "version = 4\n\n[[package]]\nname = \"wasm-bindgen\"\nversion = \"{version}\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        )
    }

    fn wasm_bindgen_repo(lock: &str, web: &str, pipeline: &str) -> TempDir {
        let dir = TempDir::new().expect("a temp dir");
        std::fs::create_dir_all(dir.path().join("nix/pipeline")).expect("mkdir nix/pipeline");
        std::fs::write(dir.path().join("Cargo.lock"), lock).expect("write Cargo.lock");
        std::fs::write(dir.path().join("nix/web.nix"), web).expect("write web.nix");
        std::fs::write(dir.path().join("nix/pipeline/pipeline.nix"), pipeline)
            .expect("write pipeline.nix");
        dir
    }

    fn wasm_bindgen_problems(dir: &Path) -> Vec<String> {
        let mut checked = 0;
        let mut problems = Vec::new();
        check_wasm_bindgen_cli(dir, &mut checked, &mut problems).expect("the fixture parses");
        problems
    }

    #[test]
    fn a_wasm_bindgen_cli_that_matches_the_lock_is_silent() {
        let dir = wasm_bindgen_repo(
            &wasm_bindgen_lock("0.2.129"),
            "  wasm-bindgen-cli_0_2_129\n",
            "  wasm-bindgen-cli = pkgs.wasm-bindgen-cli_0_2_129;\n",
        );
        assert_eq!(wasm_bindgen_problems(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn a_wasm_bindgen_cli_that_drifted_from_the_lock_is_reported() {
        let dir = wasm_bindgen_repo(
            &wasm_bindgen_lock("0.2.126"),
            "  wasm-bindgen-cli_0_2_129\n",
            "  wasm-bindgen-cli = pkgs.wasm-bindgen-cli_0_2_129;\n",
        );
        let problems = wasm_bindgen_problems(dir.path());
        assert_eq!(problems.len(), 2, "{problems:#?}");
        for (problem, file) in [
            (&problems[0], "nix/web.nix"),
            (&problems[1], "nix/pipeline/pipeline.nix"),
        ] {
            assert!(problem.contains(file), "{problem}");
            assert!(
                problem.contains("0.2.129") && problem.contains("0.2.126"),
                "{problem}"
            );
        }
    }

    #[test]
    fn a_product_without_wasm_bindgen_has_no_cli_to_compare() {
        let dir = TempDir::new().expect("a temp dir");
        std::fs::create_dir_all(dir.path().join("nix")).expect("mkdir nix");
        std::fs::write(dir.path().join("Cargo.lock"), "version = 4\n").expect("write");
        std::fs::write(dir.path().join("nix/web.nix"), "wasm-bindgen-cli_0_2_129\n")
            .expect("write");
        assert_eq!(wasm_bindgen_problems(dir.path()), Vec::<String>::new());
    }
}
