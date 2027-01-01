//! The inputs view's read over real files: what is read, and what is refused. Files of the
//! test's own making, in its own directory.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;

use auspex_domain::inputs::Inputs;
use auspex_effects::{CancellationToken, Cancelled, inputs};

const LOCK: &str = r#"{"version": 7, "root": "root", "nodes": {
    "root": {"inputs": {"a": "a"}},
    "a": {"locked": {"type": "path", "path": "/a", "lastModified": 5}}
}}"#;

async fn read(flake: &str) -> Result<Inputs, String> {
    inputs::read(flake, Duration::from_secs(60), &CancellationToken::new())
        .await
        .unwrap()
}

async fn why(dir: &Path) -> String {
    read(dir.to_str().unwrap()).await.unwrap_err()
}

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[tokio::test]
async fn a_lock_is_read_from_a_path_and_a_path_reference() {
    let d = dir();
    fs::write(d.path().join("flake.lock"), LOCK).unwrap();
    let path = d.path().to_str().unwrap();
    assert_eq!(read(path).await.unwrap().direct, 1);
    assert_eq!(read(&format!("path:{path}")).await.unwrap().direct, 1);
}

#[tokio::test]
async fn a_flake_in_a_repository_reads_its_own_directory() {
    let d = dir();
    fs::create_dir(d.path().join(".git")).unwrap();
    fs::create_dir(d.path().join("sub")).unwrap();
    fs::write(d.path().join("sub/flake.lock"), LOCK).unwrap();
    let sub = d.path().join("sub");
    assert_eq!(read(sub.to_str().unwrap()).await.unwrap().direct, 1);
    assert!(why(d.path()).await.contains("no flake.lock"));
}

#[tokio::test]
async fn no_lock_and_no_directory_are_said() {
    let d = dir();
    assert!(why(d.path()).await.contains("no flake.lock"));
    let gone = why(&d.path().join("gone")).await;
    assert!(gone.contains("cannot open the flake directory"), "{gone}");
}

#[tokio::test]
async fn a_symlink_a_directory_a_fifo_and_a_huge_file_are_refused() {
    let d = dir();
    let lock = d.path().join("flake.lock");
    fs::write(d.path().join("real"), LOCK).unwrap();
    symlink("real", &lock).unwrap();
    assert!(why(d.path()).await.contains("is a symlink"));
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert!(why(d.path()).await.contains("not a regular file"));
    fs::remove_dir(&lock).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&lock)
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo");
    assert!(why(d.path()).await.contains("not a regular file"));
    fs::remove_file(&lock).unwrap();
    let big = fs::File::create(&lock).unwrap();
    big.set_len(16 * 1024 * 1024 + 1).unwrap();
    assert!(why(d.path()).await.contains("larger than"));
}

#[tokio::test]
async fn a_remote_or_queried_reference_is_not_followed_and_not_repeated() {
    for flake in [
        "github:owner/repo",
        "git+https://user:secret@forge/x?token=secret",
        "https://secret@host/x.tar.gz",
        "path:/nowhere?dir=secret",
        "-secret",
        "x#secret",
    ] {
        let said = read(flake).await.unwrap_err();
        assert!(said.contains("flake"), "{said}");
        assert!(!said.contains("secret"), "{said}");
    }
}

#[tokio::test]
async fn a_cancelled_read_gives_no_answer() {
    let token = CancellationToken::new();
    token.cancel();
    let got = inputs::read("/nowhere", Duration::from_secs(60), &token).await;
    assert_eq!(got, Err(Cancelled));
}
