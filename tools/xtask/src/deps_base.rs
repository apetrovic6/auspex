//! What the dependency snapshot `nix/deps-base` does not cover (RT-87).
//!
//! `just deps::rebase-deps` copies the workspace's manifests into `nix/deps-base`, and the bottom
//! dependency layer (L0, [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)) is built from that copy alone. A manifest edited afterwards
//! leaves the copy behind, and nothing used to say so: `just deps::drift` compares the two LOCKS,
//! so a new dependency, or a feature turned on for an old one, did not show until someone read
//! L1's `compiled N registry crates` line.
//!
//! Measured (RT-87, [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)'s amendment of that name): a stale snapshot does not break the
//! build. L1 runs every one of L0's passes over the LIVE manifests and lock, the per-crate `-p`
//! passes included (RT-94), so it compiles whatever the snapshot lacks, and the service packages
//! and `ci-xtask-check`, which `registryGuard` checks (RT-95), find those units in L1. It costs
//! time whenever L1 rebuilds, which is what this reports, as a note, never a failure.
//!
//! What is compared is what reaches a registry unit, not text, per member manifest:
//!
//! - its registry and git dependency declarations (kind, target, package, source, features,
//!   `default-features`, `optional`), with `workspace = true` resolved against each tree's own
//!   `[workspace.dependencies]`; path dependencies are members, whose source the layers stub;
//! - the registry-dependency features its `[features]` table can turn on (`serde/rc`,
//!   `serde?/rc`), which change a unit when the member's feature is selected, as a `-p` pass or a
//!   default does;
//! - and, for the tree, the root manifest's `[profile]`, `[patch]` and `[replace]` leaves and the
//!   cargo config's leaves outside `[alias]`.
//!
//! A member the snapshot also has (same path) is compared with its own copy there, so a
//! declaration it takes over from another member is reported: it changes that member's `-p`
//! features. A member the snapshot lacks (the template's example app renamed by `cli new`, or a
//! member added since) is compared with the snapshot as a whole, so a renamed crate that declares
//! what the old one did is quiet, and so is a new member that declares only what some snapshot
//! member already did. Only what the live tree adds or changes is reported. What it dropped
//! costs nothing, or is the feature-unification floor of [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)'s RT-76 amendment, which a
//! rebase is not advised for.
//!
//! Not covered, because only a resolve can tell: features that unification turns on through
//! other members' choices, and which of a member's own features a build selects. The note is a
//! cheap reading of the manifests, not L1's unit graph; L1's printed counts remain the measure.
//!
//! The note is local: CI's stages are built from a source that leaves `nix/deps-base` out (it is
//! L0's input, not theirs), so `ci-xtask-check` runs this with no snapshot and prints nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, Result};

use crate::repo;

/// The snapshot, relative to the workspace root.
pub const SNAPSHOT: &str = "nix/deps-base";

/// The dependency tables of a manifest, at the top level and under `[target.<cfg>]`.
const KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// The root manifest's tables that change every unit they reach.
const ROOT_TABLES: [&str; 3] = ["profile", "patch", "replace"];

/// Print what the snapshot does not cover, for `cargo xtask check`: one line, and the list
/// under `--breakdown` (`verbose`). A note, never a failure: the build is right either way, and
/// a product on the template's snapshot is not advised to rebase for every declaration the
/// template lacks ([ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md), RT-76 amendment), so a list it would see on every check, told not
/// to act on, is kept behind the flag.
pub fn note(root: &Path, verbose: bool) {
    for line in note_lines(root, verbose) {
        println!("{line}");
    }
}

/// The lines [`note`] prints.
fn note_lines(root: &Path, verbose: bool) -> Vec<String> {
    let items = match uncovered(root) {
        Ok(Some(items)) if !items.is_empty() => items,
        Ok(_) => return Vec::new(),
        Err(error) => {
            return vec![format!(
                "  ! {SNAPSHOT}: not compared with the workspace: {error:#}"
            )];
        }
    };
    let mut lines = vec![format!(
        "  ! {SNAPSHOT}: {} dependency declaration(s) or setting(s) the snapshot does not cover. \
         Not an error: the delta layer (L1) compiles what they reach, whenever it rebuilds. Rebase \
         (`just deps::rebase-deps`) by [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)'s policy, not for this note alone.{}",
        items.len(),
        if verbose {
            ""
        } else {
            " `--breakdown` lists them."
        }
    )];
    if verbose {
        lines.extend(items.iter().map(|item| format!("      • {item}")));
    }
    lines
}

/// What the live tree declares and the snapshot does not, one line each, or `None` when there
/// is no snapshot (a tree without one builds L0 from itself, [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)).
///
/// # Errors
///
/// When a manifest or cargo config of either tree is not valid TOML.
pub fn uncovered(root: &Path) -> Result<Option<Vec<String>>> {
    let snapshot = root.join(SNAPSHOT);
    if !snapshot.join("Cargo.toml").is_file() {
        return Ok(None);
    }
    let live = Declarations::read(root)?;
    let base = Declarations::read(&snapshot)?;
    let anywhere: BTreeSet<&String> = base.members.values().flatten().collect();

    let mut lines = Vec::new();
    for (member, items) in &live.members {
        let missing: Vec<&String> = base.members.get(member).map_or_else(
            || {
                items
                    .iter()
                    .filter(|item| !anywhere.contains(item))
                    .collect()
            },
            |own| items.difference(own).collect(),
        );
        lines.extend(missing.into_iter().map(|item| format!("{member}: {item}")));
    }
    lines.extend(
        live.settings
            .difference(&base.settings)
            .map(|setting| format!("{setting} (not in the snapshot)")),
    );
    Ok(Some(lines))
}

/// One tree's dependency-relevant declarations.
struct Declarations {
    /// Per member manifest, by path relative to the tree (the root's own `Cargo.toml` among
    /// them), its dependency declarations and the dependency features its `[features]` can turn
    /// on, canonically spelled.
    members: BTreeMap<String, BTreeSet<String>>,
    /// Every leaf of the root manifest's [`ROOT_TABLES`] and of the cargo config outside
    /// `[alias]`, as `<file>: <dotted.key> = <value>`. Leaves, so that what a product DROPS (`new`
    /// strips the template-only argon2 profile) is not reported, only what it adds or changes.
    settings: BTreeSet<String>,
}

impl Declarations {
    fn read(tree: &Path) -> Result<Self> {
        let manifest = read_toml(&tree.join("Cargo.toml"))?;
        let workspace = manifest.get("workspace").and_then(toml::Value::as_table);
        let empty = toml::Table::new();
        let shared = workspace
            .and_then(|w| w.get("dependencies"))
            .and_then(toml::Value::as_table)
            .unwrap_or(&empty);

        let mut dirs: Vec<std::path::PathBuf> = workspace
            .and_then(|w| w.get("members"))
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .flat_map(|glob| repo::expand(tree, glob))
            .filter(|dir| dir.join("Cargo.toml").is_file())
            .collect();
        dirs.sort();
        dirs.dedup();

        let mut members = BTreeMap::new();
        // The root manifest's own `[dependencies]`, when it is a package too.
        for dir in std::iter::once(tree.to_path_buf()).chain(dirs) {
            let path = dir.join("Cargo.toml");
            let table = if dir == tree {
                manifest.clone()
            } else {
                read_toml(&path)?
            };
            members.insert(repo::rel(tree, &path), declarations(&table, shared));
        }

        let mut settings = BTreeSet::new();
        for key in ROOT_TABLES {
            if let Some(value) = manifest.get(key) {
                leaves("Cargo.toml", key, value, &mut settings);
            }
        }
        let config_path = tree.join(".cargo/config.toml");
        if config_path.is_file() {
            for (key, value) in read_toml(&config_path)? {
                if key != "alias" {
                    leaves(".cargo/config.toml", &key, &value, &mut settings);
                }
            }
        }
        Ok(Self { members, settings })
    }
}

/// Every leaf under `key`, as `<file>: <dotted.key> = <value>`; an array is one leaf.
fn leaves(file: &str, key: &str, value: &toml::Value, out: &mut BTreeSet<String>) {
    match value {
        toml::Value::Table(table) => {
            for (child, value) in table {
                leaves(file, &format!("{key}.{child}"), value, out);
            }
        }
        leaf => {
            out.insert(format!("{file}: {key} = {leaf}"));
        }
    }
}

fn read_toml(path: &Path) -> Result<toml::Table> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.parse::<toml::Table>()
        .with_context(|| format!("parsing {}", path.display()))
}

/// A manifest's registry and git dependency declarations, and the dependency features its
/// `[features]` table can turn on, canonically spelled.
fn declarations(manifest: &toml::Table, shared: &toml::Table) -> BTreeSet<String> {
    let mut scopes: Vec<(String, &toml::Table)> = vec![(String::new(), manifest)];
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for (cfg, table) in targets {
            if let Some(table) = table.as_table() {
                scopes.push((format!("target.{cfg}."), table));
            }
        }
    }
    let mut out = BTreeSet::new();
    // Each non-path dependency's key, mapped to its package: `[features]` names a dependency
    // by key, and a renamed one (`package = "…"`) builds the package.
    let mut registry_keys: BTreeMap<&str, String> = BTreeMap::new();
    for (prefix, scope) in scopes {
        for kind in KINDS {
            let Some(table) = scope.get(kind).and_then(toml::Value::as_table) else {
                continue;
            };
            for (key, spec) in table {
                if let Some((package, spelled)) = spell(key, spec, shared) {
                    out.insert(format!("{prefix}{kind} {spelled}"));
                    registry_keys.insert(key, package);
                }
            }
        }
    }
    let features = manifest.get("features").and_then(toml::Value::as_table);
    for value in features.into_iter().flat_map(|t| t.values()) {
        for entry in value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
        {
            // `dep:x` only makes an optional dependency live (its declaration says `optional`);
            // `x/f` and `x?/f` turn on `f` in dependency `x`, the case that changes a unit.
            let Some((dependency, feature)) = entry.split_once('/') else {
                continue;
            };
            if let Some(package) = registry_keys.get(dependency.trim_end_matches('?')) {
                out.insert(format!("features can enable {package}/{feature}"));
            }
        }
    }
    out
}

/// One dependency, as its package and `<package> <source> features=[…] …`, or `None` for a path
/// dependency.
fn spell(key: &str, spec: &toml::Value, shared: &toml::Table) -> Option<(String, String)> {
    let mut fields = as_fields(spec);
    if fields.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        // `workspace = true` takes the shared entry and adds the member's own features and
        // `optional`; `default-features` stays the shared entry's.
        let mut resolved = shared.get(key).map(as_fields).unwrap_or_default();
        let mut features = feature_set(&resolved);
        features.extend(feature_set(&fields));
        resolved.insert(
            "features".to_owned(),
            toml::Value::Array(features.into_iter().map(toml::Value::String).collect()),
        );
        if let Some(optional) = fields.get("optional") {
            resolved.insert("optional".to_owned(), optional.clone());
        }
        fields = resolved;
    }
    if fields.contains_key("path") {
        return None;
    }
    let package = fields
        .get("package")
        .and_then(toml::Value::as_str)
        .unwrap_or(key)
        .to_owned();
    let source = ["git", "branch", "tag", "rev", "registry", "version"]
        .iter()
        .filter_map(|&field| Some(format!("{field}={}", fields.get(field)?)))
        .collect::<Vec<_>>()
        .join(" ");
    let features = feature_set(&fields).into_iter().collect::<Vec<_>>();
    let default_features = fields
        .get("default-features")
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    let optional = fields
        .get("optional")
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);
    let spelled = format!(
        "{package} {source} features={features:?} default-features={default_features} \
         optional={optional}"
    );
    Some((package, spelled))
}

/// A dependency spec as a table: `"1"` is `{ version = "1" }`.
fn as_fields(spec: &toml::Value) -> toml::Table {
    match spec {
        toml::Value::Table(table) => table.clone(),
        other => {
            let mut table = toml::Table::new();
            table.insert("version".to_owned(), other.clone());
            table
        }
    }
}

fn feature_set(fields: &toml::Table) -> BTreeSet<String> {
    fields
        .get("features")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "[workspace]\nmembers = [\"crates/*\"]\n\n\
        [workspace.dependencies]\nserde = { version = \"1\", default-features = false }\n\
        tokio = \"1\"\n\n[profile.dev.package.gpui]\nopt-level = 3\n";

    const MEMBER: &str = "[package]\nname = \"counter-core\"\nversion = \"0.1.0\"\n\n\
        [dependencies]\n# why serde\nserde = { workspace = true, features = [\"derive\"] }\n\
        counter-types = { path = \"../types\" }\n\n\
        [target.'cfg(unix)'.dev-dependencies]\ntokio = { workspace = true }\n";

    /// A workspace in `dir` with one member, `crates/<member>`.
    fn tree(dir: &Path, root: &str, member: &str, manifest: &str) {
        std::fs::create_dir_all(dir.join("crates").join(member)).expect("member dir");
        std::fs::write(dir.join("Cargo.toml"), root).expect("root");
        std::fs::write(dir.join("crates").join(member).join("Cargo.toml"), manifest)
            .expect("member");
    }

    /// The live tree in a temporary root, with the snapshot under `nix/deps-base`.
    fn workspace(live: (&str, &str, &str), snapshot: (&str, &str, &str)) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("a temporary directory");
        tree(dir.path(), live.0, live.1, live.2);
        tree(
            &dir.path().join(SNAPSHOT),
            snapshot.0,
            snapshot.1,
            snapshot.2,
        );
        dir
    }

    fn report(dir: &tempfile::TempDir) -> Vec<String> {
        uncovered(dir.path())
            .expect("the trees parse")
            .expect("there is a snapshot")
    }

    #[test]
    fn a_comment_a_reformat_or_a_rename_is_not_drift() {
        let reformatted = MEMBER
            .replace("# why serde\n", "# a different comment\n")
            .replace(
                "serde = { workspace = true, features = [\"derive\"] }",
                "serde.workspace = true\nserde.features = [ \"derive\" ]",
            )
            .replace("counter-core", "ledger-core")
            .replace(
                "counter-types = { path = \"../types\" }",
                "ledger-types = { path = \"../ledger-types\" }",
            );
        let dir = workspace((ROOT, "ledger", &reformatted), (ROOT, "counter", MEMBER));
        assert_eq!(report(&dir), Vec::<String>::new());
    }

    #[test]
    fn a_new_dependency_or_feature_is_reported_with_the_member_declaring_it() {
        let changed = MEMBER.replace("[\"derive\"]", "[\"derive\", \"rc\"]")
            + "\n[dependencies.smallvec]\nversion = \"1.13\"\n";
        let dir = workspace((ROOT, "counter", &changed), (ROOT, "counter", MEMBER));
        let lines = report(&dir);
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(
            lines
                .iter()
                .all(|l| l.starts_with("crates/counter/Cargo.toml: dependencies ")),
            "{lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("serde ") && l.contains("\"rc\""))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("smallvec version=\"1.13\""))
        );
    }

    #[test]
    fn a_workspace_dependency_change_reaches_the_members_using_it() {
        let root = ROOT.replace(
            "tokio = \"1\"",
            "tokio = { version = \"1\", features = [\"rt\"] }",
        );
        let dir = workspace((&root, "counter", MEMBER), (ROOT, "counter", MEMBER));
        let lines = report(&dir);
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].contains("target.cfg(unix).dev-dependencies tokio"),
            "{lines:#?}"
        );
    }

    #[test]
    fn root_profiles_and_cargo_config_flags_are_compared_but_aliases_are_not() {
        let root = ROOT.replace("opt-level = 3", "opt-level = 1");
        let dir = workspace((&root, "counter", MEMBER), (ROOT, "counter", MEMBER));
        std::fs::create_dir_all(dir.path().join(".cargo")).expect("live .cargo");
        std::fs::create_dir_all(dir.path().join(SNAPSHOT).join(".cargo")).expect("base .cargo");
        std::fs::write(
            dir.path().join(".cargo/config.toml"),
            "[alias]\nxtask = \"run -p xtask --\"\nmine = \"run -p mine --\"\n",
        )
        .expect("live config");
        std::fs::write(
            dir.path().join(SNAPSHOT).join(".cargo/config.toml"),
            "[alias]\ncli = \"run -p cli --\"\nxtask = \"run -p xtask --\"\n",
        )
        .expect("base config");
        assert_eq!(
            report(&dir),
            ["Cargo.toml: profile.dev.package.gpui.opt-level = 1 (not in the snapshot)"]
        );

        std::fs::write(
            dir.path().join(".cargo/config.toml"),
            "[build]\nrustflags = [\"-Cdebuginfo=0\"]\n",
        )
        .expect("live config");
        assert!(
            report(&dir)
                .iter()
                .any(|l| l.starts_with(".cargo/config.toml: build.rustflags = ")),
            "{:#?}",
            report(&dir)
        );
    }

    #[test]
    fn a_profile_override_the_live_tree_dropped_is_not_reported() {
        // `cli new` strips the template-only argon2 profile from a product's manifest.
        let snapshot = format!("{ROOT}\n[profile.dev.package.argon2]\nopt-level = 3\n");
        let dir = workspace((ROOT, "counter", MEMBER), (&snapshot, "counter", MEMBER));
        assert_eq!(report(&dir), Vec::<String>::new());
    }

    #[test]
    fn a_dependency_the_live_tree_dropped_is_not_reported() {
        let fewer = MEMBER.replace(
            "[target.'cfg(unix)'.dev-dependencies]\ntokio = { workspace = true }\n",
            "",
        );
        let dir = workspace((ROOT, "counter", &fewer), (ROOT, "counter", MEMBER));
        assert_eq!(report(&dir), Vec::<String>::new());
    }

    #[test]
    fn no_snapshot_reports_nothing() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        tree(dir.path(), ROOT, "counter", MEMBER);
        assert!(uncovered(dir.path()).expect("parses").is_none());
    }

    /// A workspace in `dir` whose members are `crates/<name>` for each `(name, manifest)`.
    fn members(dir: &Path, root: &str, members: &[(&str, &str)]) {
        std::fs::create_dir_all(dir).expect("tree");
        std::fs::write(dir.join("Cargo.toml"), root).expect("root");
        for (name, manifest) in members {
            std::fs::create_dir_all(dir.join("crates").join(name)).expect("member dir");
            std::fs::write(dir.join("crates").join(name).join("Cargo.toml"), manifest)
                .expect("member");
        }
    }

    const PLAIN: &str = "[package]\nname = \"plain\"\nversion = \"0.1.0\"\n";

    #[test]
    fn a_declaration_another_member_already_had_is_reported_for_the_member_taking_it() {
        // `xtask` gaining `tracing.workspace = true` that `api` already declares: the snapshot
        // has the declaration, but not for `xtask`, whose `-p` pass now compiles it (RT-87
        // review, case D).
        let dir = tempfile::tempdir().expect("a temporary directory");
        let taken = format!(
            "{PLAIN}\n[dependencies]\nserde = {{ workspace = true, features = [\"derive\"] }}\n"
        );
        members(dir.path(), ROOT, &[("counter", MEMBER), ("plain", &taken)]);
        members(
            &dir.path().join(SNAPSHOT),
            ROOT,
            &[("counter", MEMBER), ("plain", PLAIN)],
        );
        let lines = report(&dir);
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].starts_with("crates/plain/Cargo.toml: dependencies serde "),
            "{lines:#?}"
        );
    }

    #[test]
    fn a_new_member_declaring_only_what_the_snapshot_has_is_quiet() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let copy = MEMBER.replace("counter-core", "copy-core");
        members(dir.path(), ROOT, &[("counter", MEMBER), ("copy", &copy)]);
        members(&dir.path().join(SNAPSHOT), ROOT, &[("counter", MEMBER)]);
        assert_eq!(report(&dir), Vec::<String>::new());

        let more = format!("{copy}\n[dependencies.itoa]\nversion = \"1\"\n");
        members(dir.path(), ROOT, &[("counter", MEMBER), ("copy", &more)]);
        assert_eq!(
            report(&dir),
            [
                "crates/copy/Cargo.toml: dependencies itoa version=\"1\" features=[] \
              default-features=true optional=false"
            ]
        );
    }

    #[test]
    fn a_features_table_turning_on_a_dependency_feature_is_reported() {
        let with_features = format!(
            "{MEMBER}\n[features]\ndefault = [\"rc\"]\nrc = [\"serde/rc\"]\n\
             weak = [\"serde?/alloc\"]\nlocal = [\"counter-types/native\", \"dep:serde\"]\n"
        );
        let dir = workspace((ROOT, "counter", &with_features), (ROOT, "counter", MEMBER));
        assert_eq!(
            report(&dir),
            [
                "crates/counter/Cargo.toml: features can enable serde/alloc",
                "crates/counter/Cargo.toml: features can enable serde/rc",
            ],
            "a path dependency's feature and `dep:` are not registry features"
        );
    }

    #[test]
    fn every_field_of_a_declaration_is_in_its_spelling() {
        let parse = |spec: &str| -> toml::Value {
            format!("x = {spec}").parse::<toml::Table>().expect("spec")["x"].clone()
        };
        let shared: toml::Table = "x = \"1\"".parse().expect("shared");
        let spelled = |spec: &str| spell("x", &parse(spec), &shared).expect("not a path").1;
        let plain = spelled("\"1\"");
        for (spec, expect) in [
            ("{ version = \"1\", optional = true }", "optional=true"),
            (
                "{ version = \"1\", default-features = false }",
                "default-features=false",
            ),
            ("{ version = \"1\", package = \"y\" }", "y version="),
            (
                "{ git = \"https://g\", rev = \"r1\" }",
                "git=\"https://g\" rev=\"r1\"",
            ),
            ("{ git = \"https://g\", branch = \"b\" }", "branch=\"b\""),
            ("{ git = \"https://g\", tag = \"t\" }", "tag=\"t\""),
            (
                "{ version = \"1\", registry = \"mine\" }",
                "registry=\"mine\"",
            ),
            ("{ version = \"2\" }", "version=\"2\""),
            ("{ workspace = true, optional = true }", "optional=true"),
            (
                "{ workspace = true, features = [\"f\"] }",
                "features=[\"f\"]",
            ),
        ] {
            let got = spelled(spec);
            assert!(got.contains(expect), "{spec}: {got}");
            assert_ne!(got, plain, "{spec} is spelled like a plain `\"1\"`");
        }
        assert!(spell("x", &parse("{ path = \"../x\" }"), &shared).is_none());
    }

    #[test]
    fn the_root_packages_own_dependencies_are_compared() {
        let root = format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n{ROOT}\n[dependencies]\nitoa = \"1\"\n"
        );
        let base = format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n{ROOT}");
        let dir = workspace((&root, "counter", MEMBER), (&base, "counter", MEMBER));
        assert_eq!(
            report(&dir),
            [
                "Cargo.toml: dependencies itoa version=\"1\" features=[] default-features=true \
              optional=false"
            ]
        );
    }

    #[test]
    fn the_note_is_one_line_and_lists_under_breakdown() {
        let quiet = workspace((ROOT, "counter", MEMBER), (ROOT, "counter", MEMBER));
        assert_eq!(note_lines(quiet.path(), true), Vec::<String>::new());

        let changed = format!("{MEMBER}\n[dependencies.itoa]\nversion = \"1\"\n");
        let dir = workspace((ROOT, "counter", &changed), (ROOT, "counter", MEMBER));
        let short = note_lines(dir.path(), false);
        assert_eq!(short.len(), 1, "{short:#?}");
        assert!(
            short[0].starts_with("  ! nix/deps-base: 1 dependency"),
            "{short:#?}"
        );
        assert!(short[0].contains("`--breakdown` lists them"), "{short:#?}");
        let long = note_lines(dir.path(), true);
        assert_eq!(long.len(), 2, "{long:#?}");
        assert!(!long[0].contains("--breakdown"), "{long:#?}");
        assert!(
            long[1].starts_with("      • crates/counter/Cargo.toml: dependencies itoa "),
            "{long:#?}"
        );

        std::fs::write(dir.path().join(SNAPSHOT).join("Cargo.toml"), "[workspace").expect("bad");
        let broken = note_lines(dir.path(), false);
        assert!(
            broken[0].contains("not compared with the workspace"),
            "{broken:#?}"
        );
    }
}
