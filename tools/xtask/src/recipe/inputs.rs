//! Exact external bytes consumed by a generator, indexed by its recipe position.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::{PATH, Recipe, Step, Tool};

/// Workspace-relative input and the exact bytes read before generation.
#[derive(Debug)]
pub struct Source {
    pub path: String,
    pub bytes: Vec<u8>,
}

/// Append a successful generator and publish its captured non-template inputs.
///
/// # Errors
/// Refuses competing writers, invalid history or paths, and snapshot/write failures.
/// Failed publication removes this step's snapshots, leaving no orphaned inputs.
pub fn append_with_inputs(
    root: &Path,
    tool: Tool,
    args: Vec<String>,
    sources: &[Source],
) -> Result<()> {
    #[derive(Serialize)]
    struct Entry {
        step: [Step; 1],
    }
    let step = Step {
        tool,
        args,
        inputs: sources.iter().map(|source| source.path.clone()).collect(),
    };
    super::steps::validate(&step)?;
    let entry = toml::to_string(&Entry { step: [step] }).context("serializing recipe entry")?;
    publish(root, &entry, sources).with_context(|| {
        format!(
            "generator succeeded, but recording in {PATH} failed; do not rerun the generator.\n\
         Resolve the error, then append this exact TOML entry once by hand:\n\n{entry}"
        )
    })
}

fn publish(root: &Path, entry: &str, sources: &[Source]) -> Result<()> {
    let _lock = super::lock(root)?;
    let mut text = super::read_text(root)?;
    let recipe = super::parse(&text)?;
    let inputs = root.join(".template/inputs");
    validate(&recipe, &inputs)?;
    let directory = inputs.join(recipe.steps.len().to_string());
    let mut paths = BTreeSet::new();
    for source in sources {
        relative(&source.path)?;
        ensure!(
            paths.insert(&source.path),
            "duplicate recipe input {}",
            source.path
        );
    }
    if !sources.is_empty() {
        ensure!(
            !directory.exists(),
            "refusing to overwrite {}",
            directory.display()
        );
        std::fs::create_dir_all(&inputs).context("creating recipe inputs directory")?;
    }
    let result = (|| {
        if !sources.is_empty() {
            let staging = tempfile::tempdir_in(&inputs).context("staging recipe inputs")?;
            for source in sources {
                let path = staging.path().join(&source.path);
                std::fs::create_dir_all(path.parent().context("input has no parent")?)?;
                super::replace(&path, &source.bytes)?;
            }
            std::fs::rename(staging.path(), &directory).context("publishing recipe inputs")?;
        }
        text.push('\n');
        text.push_str(entry);
        super::replace(&root.join(PATH), text.as_bytes())
    })();
    if result.is_err() && !sources.is_empty() && directory.exists() {
        std::fs::remove_dir_all(&directory).context("removing unpublished recipe inputs")?;
    }
    result
}

fn relative(path: &str) -> Result<()> {
    // No generic workspace writes: only a flat SeaORM entity source location.
    let mut parts = path.split('/');
    let allowed = match (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        (Some("services"), Some(service), Some("src"), Some("entities"), Some(file), None) => {
            !service.is_empty()
                && !matches!(service, "." | "..")
                && !service.contains(['\\', ':'])
                && file
                    .strip_suffix(".rs")
                    .is_some_and(|stem| !stem.is_empty() && !stem.contains(['\\', ':']))
        }
        _ => false,
    };
    ensure!(
        allowed,
        "recipe input is not an allowed entity source: {path:?}"
    );
    Ok(())
}

fn safe_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    ensure!(
        !std::fs::symlink_metadata(root).is_ok_and(|meta| meta.file_type().is_symlink()),
        "symlink in recipe input root {}",
        root.display()
    );
    for part in Path::new(relative).components() {
        path.push(part);
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            ensure!(
                !metadata.file_type().is_symlink(),
                "symlink in recipe input path {}",
                path.display()
            );
        }
    }
    Ok(path)
}

pub(super) fn validate(recipe: &Recipe, directory: &Path) -> Result<()> {
    let mut expected = BTreeSet::new();
    for (index, step) in recipe.steps.iter().enumerate() {
        for input in &step.inputs {
            relative(input)?;
            let path = format!("{index}/{input}");
            ensure!(
                expected.insert(path.clone()),
                "duplicate recipe input {path}"
            );
        }
    }
    let mut actual = BTreeSet::new();
    if directory.exists() {
        collect(directory, directory, &mut actual)?;
    }
    let missing: Vec<_> = expected.difference(&actual).collect();
    let orphaned: Vec<_> = actual.difference(&expected).collect();
    ensure!(
        missing.is_empty() && orphaned.is_empty(),
        "recipe inputs differ: missing {missing:?}; orphaned {orphaned:?}"
    );
    Ok(())
}

fn collect(root: &Path, directory: &Path, files: &mut BTreeSet<String>) -> Result<()> {
    ensure!(
        !std::fs::symlink_metadata(directory)?
            .file_type()
            .is_symlink(),
        "symlink in recipe inputs {}",
        directory.display()
    );
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            ensure!(
                std::fs::read_dir(&path)?.next().is_some(),
                "orphaned empty recipe input directory {}",
                path.display()
            );
            collect(root, &path, files)?;
        } else {
            ensure!(kind.is_file(), "non-file recipe input {}", path.display());
            files.insert(
                path.strip_prefix(root)?
                    .to_str()
                    .context("non-UTF-8 recipe input")?
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// Restore one step's captured inputs before invoking its generator.
///
/// # Errors
/// Refuses unsafe paths/symlinks, missing snapshots, and filesystem write failures.
pub fn restore_inputs(
    recipe_file: &Path,
    destination: &Path,
    index: usize,
    step: &Step,
) -> Result<()> {
    let source = recipe_file.with_file_name("inputs").join(index.to_string());
    for input in &step.inputs {
        relative(input)?;
        let from = safe_path(&source, input)?;
        let to = safe_path(destination, input)?;
        std::fs::create_dir_all(to.parent().context("input has no parent")?)?;
        super::replace(
            &to,
            &std::fs::read(&from).with_context(|| format!("reading {}", from.display()))?,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_the_consumed_bytes_and_invariant_rejects_missing_or_orphaned_inputs() {
        let dir = tempfile::tempdir().expect("directory");
        super::super::create(dir.path(), super::super::tests::answers()).expect("create");
        let source = Source {
            path: "services/demo/src/entities/lakes.rs".into(),
            bytes: b"original entity".to_vec(),
        };
        append_with_inputs(
            dir.path(),
            Tool::Xtask,
            vec!["new-feature".into(), "demo".into(), "lake".into()],
            &[source],
        )
        .expect("record");
        let recipe = super::super::read(dir.path()).expect("valid");
        let output = tempfile::tempdir().expect("output");
        restore_inputs(&dir.path().join(PATH), output.path(), 0, &recipe.steps[0])
            .expect("restore");
        assert_eq!(
            std::fs::read(output.path().join(&recipe.steps[0].inputs[0])).expect("restored"),
            b"original entity"
        );
        let snapshot = dir
            .path()
            .join(".template/inputs/0")
            .join(&recipe.steps[0].inputs[0]);
        std::fs::remove_file(&snapshot).expect("remove");
        assert!(super::super::read(dir.path()).is_err());
        std::fs::write(&snapshot, "original entity").expect("restore snapshot");
        std::fs::write(dir.path().join(".template/inputs/orphan"), "unreferenced").expect("orphan");
        assert!(super::super::read(dir.path()).is_err());
    }

    #[test]
    fn traversal_is_refused_before_any_snapshot_is_written() {
        let dir = tempfile::tempdir().expect("directory");
        super::super::create(dir.path(), super::super::tests::answers()).expect("create");
        for path in [
            "../outside",
            "/absolute",
            ".template/recipe.toml",
            "services/../../outside",
        ] {
            assert!(
                append_with_inputs(
                    dir.path(),
                    Tool::Xtask,
                    vec!["new-feature".into(), "demo".into(), "lake".into()],
                    &[Source {
                        path: path.into(),
                        bytes: Vec::new()
                    }]
                )
                .is_err()
            );
        }
        assert_eq!(
            super::super::read(dir.path()).expect("unchanged").steps,
            Vec::<Step>::new()
        );
        assert!(!dir.path().join(".template/inputs").exists());
    }

    #[test]
    fn code_injection_inputs_are_refused_on_record_read_and_restore() {
        let root = tempfile::tempdir().expect("product");
        super::super::create(root.path(), super::super::tests::answers()).expect("create");
        let base = std::fs::read_to_string(root.path().join(PATH)).expect("recipe");
        let output = tempfile::tempdir().expect("output");
        for path in [
            "tools/xtask/src/main.rs",
            ".cargo/config.toml",
            "build.rs",
            "services/demo/build.rs",
            "services/demo/src/entities/nested/model.rs",
        ] {
            let args = vec!["new-feature".into(), "demo".into(), "lake".into()];
            assert!(
                append_with_inputs(
                    root.path(),
                    Tool::Xtask,
                    args.clone(),
                    &[Source {
                        path: path.into(),
                        bytes: b"fn main() { panic!(\"injected\"); }".to_vec()
                    }]
                )
                .is_err()
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join(PATH)).expect("unchanged"),
                base
            );
            let step = Step {
                tool: Tool::Xtask,
                args,
                inputs: vec![path.into()],
            };
            let snapshot = root.path().join(".template/inputs/0").join(path);
            std::fs::create_dir_all(snapshot.parent().expect("parent")).expect("mkdir");
            std::fs::write(&snapshot, "fn main() { panic!(\"injected\"); }").expect("payload");
            let crafted = format!(
                "{base}\n[[step]]\ntool = \"xtask\"\nargs = [\"new-feature\", \"demo\", \"lake\"]\ninputs = [{path:?}]\n"
            );
            std::fs::write(root.path().join(PATH), crafted).expect("craft recipe");
            assert!(super::super::read(root.path()).is_err());
            assert!(super::super::read_file(&root.path().join(PATH)).is_err());
            assert!(restore_inputs(&root.path().join(PATH), output.path(), 0, &step).is_err());
            assert!(!output.path().join(path).exists());
            std::fs::write(root.path().join(PATH), &base).expect("restore recipe");
            std::fs::remove_dir_all(root.path().join(".template/inputs")).expect("remove payload");
        }
    }
}
