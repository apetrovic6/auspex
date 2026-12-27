//! The rendered service skeletons the api generators' tests drive.
//!
//! Lifted out of `database.rs`'s `mod tests`, where RT-31 wrote them, rather than copied into
//! each generator's tests: `new-feature`, `new-migration` and `new-domain` all need the same
//! rendered skeleton, and a skeleton copied four ways is a fixture that can drift from the
//! template it claims to be a copy of — with the drift showing up as a generator refusing for
//! a reason that has nothing to do with the defect under test.
//!
//! # Why a temporary tree at all
//!
//! `Service::open` resolves a name through `repo::root()`, which is `env!("CARGO_MANIFEST_DIR")`
//! baked in at compile time, so every name resolves inside this repository and no test can point
//! a generator at a tree it owns. Each generator's core takes the `&Service` instead — whose
//! `root`, `dir` and `name` are all public — and that is what makes a refusal testable: the test
//! hands the core a `Service` aimed at a `tempfile::tempdir()`, and compares the whole tree
//! against a snapshot taken before the call.
//!
//! # Why the fixtures chain
//!
//! Each generator's precondition is the previous generator's output: `new-migration` calls
//! `require_database()`, and `new-domain` needs a feature slice. Those preconditions are met by
//! running the generators that produce them, which is only possible because each core takes a
//! `&Service`. The chain is the same one `just check-template` walks, minus the
//! Postgres the probe cannot have.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{Service, database, feature};
use crate::{repo, scaffold};

/// The service skeleton, rendered into a tree this test owns, as `Service`.
///
/// Rendered **with a port**, which is what `just add service` does for every service. The value is
/// `scaffold::allocate_port`'s first service port, because this tree has no other service in it.
/// The no-port constructor used to be what this called, and it left `port = __port__` in the
/// fixture's `config/demo.toml` — not valid TOML, and the only reason nothing noticed is that
/// nothing used to read that file as TOML.
///
/// Writes **only** inside `services/demo`. A tree that needs a root manifest — because
/// `add-database` plans an edit to one (RT-103) — asks for [`scaffolded_service_with_product_root`]
/// instead: this used to write `<root>/Cargo.toml` unconditionally, a side effect outside the
/// service directory that raced the auth and accounts tests' `give_the_workspace`, which writes
/// the same path in a different shape, and only their call order kept the two apart.
pub fn scaffolded_service(root: &Path) -> Service {
    let sentinels = scaffold::Sentinels::with_port("demo", 5000);
    copy_rendered(
        &repo::root().join("templates/service/services/__name__"),
        &root.join("services").join("demo"),
        &sentinels,
    );
    Service {
        root: root.to_path_buf(),
        dir: root.join("services").join("demo"),
        name: "demo".to_owned(),
    }
}

/// [`scaffolded_service`] in a tree shaped like a `--no-service` product: the pruned root
/// manifest written first, because `database::convert` plans an edit to it and refuses a tree
/// without one. The manifest is the product's shape — the template's without the template-only
/// blocks and without the sea-orm entries `dependencies::prune` removed — which is the shape
/// that needs the edit, and what every fixture chained on this exercises.
pub fn scaffolded_service_with_product_root(root: &Path) -> Service {
    std::fs::write(root.join("Cargo.toml"), product_root_manifest())
        .expect("write the product-shaped root manifest");
    scaffolded_service(root)
}

/// The root manifest a `--no-service` product presents to `add-database`: the template's,
/// without the template-only blocks `cli new` strips and without the sea-orm entries
/// `dependencies::prune` removed when no member inherited them (RT-103). `add-database` must
/// write those back, and every fixture chained on [`scaffolded_service_with_product_root`] exercises that path.
///
/// The marker strip is the same line walk as `tools/cli`'s `strip_marked` and the auth tests'
/// `strip_template_only` — including what that refuses: a manifest whose marker text has moved
/// is an error, not a silent no-op, because a fixture that quietly kept the template-only
/// blocks is a shape no product ever presents and every test chained on it would then prove
/// nothing. The round trip that proves the walks agree is `check-archetypes`.
fn product_root_manifest() -> String {
    let text = std::fs::read_to_string(repo::root().join("Cargo.toml"))
        .expect("read the template's Cargo.toml");
    let stripped = strip_template_only(&text)
        .unwrap_or_else(|error| panic!("the template's Cargo.toml: {error}"));
    let mut document: toml_edit::DocumentMut =
        stripped.parse().expect("the template manifest parses");
    let dependencies = document["workspace"]["dependencies"]
        .as_table_mut()
        .expect("the workspace has dependencies");
    for name in database::DATABASE_DEPENDENCIES {
        dependencies.remove(name);
    }
    document.to_string()
}

/// Every `[workspace.dependencies]` key inherited by a `--no-service` product after its first
/// `cli add service`: every crate under `crates/*` except the two `cli new` drops (`oidc`,
/// `accounts`), plus `tools/xtask` and the stateless service skeleton `cli add service` restores
/// from.
///
/// Source of truth: `tools/cli/src/dependencies.rs` (`inherited`, `prune`, `restore`). `xtask`
/// cannot depend on `tools/cli` (which is stripped from products and already depends on `xtask`),
/// so this test-only mirror stands in for it here; `check-archetypes`'s backend-free probe is the
/// round trip that proves the two agree (RT-127).
pub fn no_service_surviving_dependencies() -> BTreeSet<String> {
    let root = repo::root();
    let mut manifests = vec![
        root.join("tools/xtask/Cargo.toml"),
        root.join("templates/service/services/__name__/Cargo.toml"),
    ];
    for entry in std::fs::read_dir(root.join("crates")).expect("read crates/") {
        let entry = entry.expect("a crate entry");
        let name = entry.file_name();
        if name == "oidc" || name == "accounts" {
            continue;
        }
        let manifest = entry.path().join("Cargo.toml");
        if manifest.is_file() {
            manifests.push(manifest);
        }
    }
    let mut names = BTreeSet::new();
    for path in manifests {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
        let document: toml::Value = toml::from_str(&text)
            .unwrap_or_else(|error| panic!("parsing {}: {error}", path.display()));
        collect_inherited(&document, &mut names);
    }
    names
}

fn collect_inherited(document: &toml::Value, names: &mut BTreeSet<String>) {
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(table) = document.get(section).and_then(toml::Value::as_table) {
            for (name, value) in table {
                if value.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                    names.insert(name.clone());
                }
            }
        }
    }
    if let Some(targets) = document.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            collect_inherited(target, names);
        }
    }
}

/// The root `Cargo.toml` a `cli new --drop-example --no-service` product presents after its first
/// `cli add service`: template-only blocks stripped, and `[workspace.dependencies]` pruned to
/// [`no_service_surviving_dependencies`] (RT-127).
pub fn no_service_product_root_manifest() -> String {
    let text = std::fs::read_to_string(repo::root().join("Cargo.toml"))
        .expect("read the template's Cargo.toml");
    let stripped = strip_template_only(&text)
        .unwrap_or_else(|error| panic!("the template's Cargo.toml: {error}"));
    let mut document: toml_edit::DocumentMut =
        stripped.parse().expect("the template manifest parses");
    let surviving = no_service_surviving_dependencies();
    let dependencies = document["workspace"]["dependencies"]
        .as_table_mut()
        .expect("the workspace has dependencies");
    dependencies.retain(|name, _| surviving.contains(name));
    document.to_string()
}

/// The template-only blocks out of a manifest, the line walk `tools/cli`'s `strip_marked`
/// does — and refusing what that refuses. The markers are matched by prefix, because the
/// template's begin line carries a description after the marker text; text renamed, or a
/// pair left unclosed, is reported rather than stripped past.
fn strip_template_only(text: &str) -> Result<String, String> {
    const BEGIN: &str = "# --- template-only";
    const END: &str = "# --- end template-only";
    let mut out = Vec::new();
    let mut inside = false;
    let mut saw_begin = false;
    for line in text.lines() {
        if line.starts_with(BEGIN) {
            inside = true;
            saw_begin = true;
        } else if line.starts_with(END) {
            inside = false;
        } else if !inside {
            out.push(line);
        }
    }
    if !saw_begin {
        return Err(format!(
            "has no `{BEGIN}` marker — the manifest changed shape and this fixture can no \
             longer stand in for a product"
        ));
    }
    if inside {
        return Err(format!(
            "has a `{BEGIN}` marker that is never closed with `{END}`"
        ));
    }
    Ok(out.join("\n") + "\n")
}

/// A service that has been through `add-database`, which is what `new-migration` refuses without.
pub fn service_with_database(root: &Path) -> Service {
    let service = scaffolded_service_with_product_root(root);
    database::convert(&service).expect("the skeleton this repository ships must convert");
    service
}

/// A service that has been through `add-database` and has its entity fixtures installed.
///
/// What `new-feature` needs before it is run: `require_database()` on one side, and the
/// `src/entities/<table>.rs` it reads its field list from on the other.
pub fn service_with_entities(root: &Path, feature_name: &str) -> Service {
    let service = service_with_database(root);
    install_fixture_entities(&service, feature_name);
    service
}

/// A service that has been through `add-database` and `new-feature`, which is what `new-domain`
/// refuses without.
///
/// `feature` is the feature `new-domain` is asked to add a DTO to, and it is generated here
/// rather than hand-copied because the file `new-domain` edits — `<feature>/domain/mod.rs` — is
/// `new-feature`'s output. A hand-written stand-in for it would be a fixture the generator was
/// tested against instead of the file it actually writes into.
pub fn service_with_feature(root: &Path, feature_name: &str) -> Service {
    let service = service_with_entities(root, feature_name);
    feature::scaffold_slice(&service, feature_name, None)
        .expect("a converted service with an entity must take a feature slice");
    service
}

/// Stand in for `just services/<svc>/entities` the way `check-template` does.
///
/// That recipe runs sea-orm-cli against a live schema, so it cannot run in a test either. The
/// committed fixture is copied over `src/entities/` instead — the same two files, for the same
/// table — which keeps `new-feature`'s field list coming from an entity of the right shape
/// rather than from one invented for the test.
///
/// The fixture is named for the table it describes, so the feature whose slice a test generates
/// has to be the one whose plural is that table name (`probe-lake` → `probe_lakes`).
fn install_fixture_entities(service: &Service, feature_name: &str) {
    let table = super::schema::pluralize(&feature_name.replace('-', "_"));
    let from = repo::root().join("tools/xtask/fixtures/entities");
    let to = service.src("entities");
    for entry in std::fs::read_dir(&from).expect("read the entity fixtures") {
        let entry = entry.expect("an entity fixture");
        if entry.path().extension().is_some_and(|ext| ext == "rs") {
            std::fs::copy(entry.path(), to.join(entry.file_name()))
                .expect("copy an entity fixture");
        }
    }
    assert!(
        service.entity(&table).is_some(),
        "the entity fixtures do not carry {table}.rs, so the feature name this test used has \
         no fixture entity: {feature_name}"
    );
}

/// Copy a template tree, substituting the scaffold sentinels in path components as well as
/// in file contents.
///
/// Rendered rather than copied raw because the anchors are written against what
/// `just add service` produces: a `__snake__` left in `helpers.rs` would make a planner refuse
/// for a reason that has nothing to do with the test, and the failure would look like the defect
/// while being nothing of the kind.
pub fn copy_rendered(from: &Path, to: &Path, sentinels: &scaffold::Sentinels) {
    std::fs::create_dir_all(to).expect("create the copy of the skeleton");
    for entry in std::fs::read_dir(from).expect("read the skeleton") {
        let entry = entry.expect("a skeleton entry");
        let target = to.join(sentinels.apply(&entry.file_name().to_string_lossy()));
        if entry.path().is_dir() {
            copy_rendered(&entry.path(), &target, sentinels);
        } else {
            let text = std::fs::read_to_string(entry.path()).expect("read a skeleton file");
            std::fs::write(&target, sentinels.apply(&text)).expect("write the copy");
        }
    }
}

/// Every file under `dir`, as path → contents, for comparing a refused generation against the
/// tree it was handed.
///
/// Keyed by the full path rather than a relative one because the tree is a temporary directory
/// whose name is not known in advance; the paths differ between the snapshot and the comparison
/// only if the tree itself moved, which is not a thing these tests do.
pub fn tree(dir: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut walk = vec![dir.to_path_buf()];
    while let Some(dir) = walk.pop() {
        for entry in std::fs::read_dir(&dir).expect("read the tree") {
            let entry = entry.expect("a tree entry");
            let path = entry.path();
            if path.is_dir() {
                walk.push(path);
            } else {
                files.insert(
                    path.to_string_lossy().into_owned(),
                    std::fs::read_to_string(&path).expect("read a file in the tree"),
                );
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::strip_template_only;

    #[test]
    fn the_strip_refuses_a_manifest_whose_markers_moved() {
        // The defect this guards: if the marker text ever changes, the old walk stripped
        // nothing and handed back the template manifest whole — a shape no `--no-service`
        // product presents — and every fixture chained on it would have exercised the
        // wrong tree while still passing.
        let error = strip_template_only("# a manifest that renamed its markers\n[workspace]\n")
            .expect_err("a missing begin marker is an error");
        assert!(error.contains("# --- template-only"), "{error}");
    }

    #[test]
    fn the_strip_refuses_an_unclosed_marker() {
        let error = strip_template_only("keep\n# --- template-only: a description ---\ndrop\n")
            .expect_err("an unclosed marker is an error");
        assert!(error.contains("# --- end template-only"), "{error}");
    }

    #[test]
    fn the_strip_removes_every_pair_and_nothing_else() {
        let text = "keep\n\
                    # --- template-only: stripped from a product by `cli new` ---\n\
                    drop\n\
                    # --- end template-only ---\n\
                    middle\n\
                    # --- template-only: a second pair ---\n\
                    drop again\n\
                    # --- end template-only ---\n\
                    end\n";
        assert_eq!(strip_template_only(text).unwrap(), "keep\nmiddle\nend\n");
    }
}
