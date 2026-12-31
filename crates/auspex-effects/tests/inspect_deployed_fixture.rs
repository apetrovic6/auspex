//! `D` with a real `nix repl`: a fleet in two commits, driven by the domain's own run.
//!
//! Skipped where there is no nix or no nixpkgs lib at hand, as the comparison's fixture is.

mod common;

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use auspex_domain::behind::DeployedCommit;
use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::Segment;
use auspex_domain::inspect::compare::Verdict::{Differs, Equal, Hidden, NotKnown, Reference};
use auspex_domain::inspect::compare::{Compare, CompareView, Verdict};
use auspex_domain::inspect::files::What;
use auspex_effects::inspect::{Job, Params, session};
use common::{find_on_path, tempdir, tools};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const FLAKE: &str = r#"{
  inputs.dep = { url = "git+file://@dep@"; flake = false; };
  inputs.gone = { url = "http://127.0.0.1:9/gone.tar.gz"; flake = false; };
  outputs = { self, dep, gone }: {
    nixosConfigurations.box = (import @lib@).evalModules {
      modules = [ ./options.nix ./box.nix ];
      specialArgs = { inherit dep gone self; };
    };
  };
}
"#;

const OPTIONS: &str = r#"{ lib, ... }:
let any = lib.mkOption { type = lib.types.raw; }; in
{
  options = lib.genAttrs [ "count" "same" "changed" "own" "ownMoved" "input" "fromGone" "unset" "fn" "password" ] (_: any);
}
"#;

fn run(dir: &Path, program: impl AsRef<OsStr>, args: &[&str]) -> String {
    let program = program.as_ref();
    let out = Command::new(program)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{} {args:?}: {}",
        program.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn commit(dir: &Path, what: &str) -> String {
    run(dir, "git", &["add", "."]);
    let who = ["-c", "user.name=a", "-c", "user.email=a@invalid"];
    run(
        dir,
        "git",
        &[who[0], who[1], who[2], who[3], "commit", "-qm", what],
    );
    run(dir, "git", &["rev-parse", "HEAD"])
}

fn nixpkgs_lib(nix: &OsStr) -> Option<String> {
    let lib = std::env::var("AUSPEX_TEST_NIXPKGS_LIB").ok().or_else(|| {
        let out = Command::new(nix)
            .args([
                "--extra-experimental-features",
                "nix-command flakes",
                "eval",
                "--offline",
                "--impure",
                "--raw",
                "--expr",
                "toString <nixpkgs>",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        Some(format!("{}/lib", String::from_utf8(out.stdout).ok()?))
    });
    lib.filter(|l| Path::new(l).join("flake.nix").is_file())
}

/// One run of `D` for `path`, an evaluator a question as the shell has it. `between` runs after
/// the deployed side's answer.
async fn d(
    nix: &OsStr,
    flake: &Path,
    commit: &str,
    path: &str,
    reveal: bool,
    between: impl Fn(),
) -> (Vec<Verdict>, CompareView) {
    let mut run = Compare::deployed(
        path.split('.')
            .map(|a| Segment::Attr(a.to_owned()))
            .collect(),
        "box".to_owned(),
        MachineClass::Nixos,
        Ok(DeployedCommit::parse(commit).unwrap()),
    );
    let mut revealed = false;
    loop {
        let Some(ask) = run.next_request() else {
            if reveal && !revealed {
                revealed = true;
                run.toggle_reveal();
                continue;
            }
            break;
        };
        let (jobs, incoming) = mpsc::unbounded_channel();
        let params = Params {
            program: nix.to_owned(),
            git: "git".into(),
            timeout: Duration::from_secs(600),
            max_memory_mib: 2048,
        };
        let task = tokio::spawn(session(params, incoming, CancellationToken::new()));
        let (reply, answer) = oneshot::channel();
        let deployed_side = !ask.look && ask.at.is_some();
        jobs.send(Job {
            flake: flake.to_str().unwrap().to_owned(),
            machine: ask.machine,
            class: ask.class,
            path: ask.path,
            reveal: ask.reveal,
            what: if ask.look {
                What::Source
            } else {
                What::Compare
            },
            at: ask.at,
            cancel: CancellationToken::new(),
            reply,
        })
        .unwrap();
        drop(jobs);
        let answer = answer.await.unwrap().unwrap();
        task.await.unwrap();
        run.answered(answer.node, answer.loaded.as_ref());
        if deployed_side {
            between();
        }
    }
    let view = run.view();
    (view.rows.iter().map(|r| r.verdict).collect(), view)
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one fleet in two commits, asked about every case"
)]
async fn deployed_against_pending_with_a_real_nix_repl() {
    let Some((nix, required)) = common::real_nix() else {
        eprintln!("SKIPPED: nix is not on PATH");
        return;
    };
    if find_on_path("git").is_none() {
        assert!(!required, "git is not on PATH");
        eprintln!("SKIPPED: git is not on PATH");
        return;
    }
    let Some(lib) = nixpkgs_lib(&nix) else {
        assert!(!required, "the check gave no nixpkgs lib");
        eprintln!("SKIPPED: no nixpkgs at hand without fetching one");
        return;
    };
    let dep = tempdir();
    run(dep.path(), "git", &["init", "-q"]);
    std::fs::write(dep.path().join("v"), "one").unwrap();
    commit(dep.path(), "one");

    let repo = tempdir();
    let at = repo.path();
    run(at, "git", &["init", "-q"]);
    let flake = FLAKE
        .replace("@lib@", &lib)
        .replace("@dep@", dep.path().to_str().unwrap());
    // The first commit's lock names an input that is nowhere: nothing has fetched it.
    let locked = |rev: &str, hash: &str| {
        format!(
            r#"{{"nodes":{{"dep":{{"flake":false,"locked":{{"narHash":"{hash}","rev":"{rev}","type":"git","url":"file://{dep}"}},"original":{{"type":"git","url":"file://{dep}"}}}},"gone":{{"flake":false,"locked":{{"narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=","type":"tarball","url":"http://127.0.0.1:9/gone.tar.gz"}},"original":{{"type":"tarball","url":"http://127.0.0.1:9/gone.tar.gz"}}}},"root":{{"inputs":{{"dep":"dep","gone":"gone"}}}}}},"root":"root","version":7}}"#,
            dep = dep.path().display()
        )
    };
    let prefetch = || {
        let rev = run(dep.path(), "git", &["rev-parse", "HEAD"]);
        let expr = format!(
            "(builtins.fetchTree {{ type = \"git\"; url = \"file://{}\"; rev = \"{rev}\"; }}).narHash",
            dep.path().display()
        );
        let hash = run(
            at,
            &nix,
            &[
                "--extra-experimental-features",
                "nix-command flakes",
                "eval",
                "--offline",
                "--impure",
                "--raw",
                "--expr",
                &expr,
            ],
        );
        locked(&rev, &hash)
    };
    let write = |name: &str, text: &str| std::fs::write(at.join(name), text).unwrap();
    let conf = |changed: &str, extra: &str| {
        format!(
            "{{ dep, gone, self, ... }}: {{\n count = self.revCount or 0;\n same = [ 1 2 ];\n changed = {changed};\n \
             own = \"${{toString ./data}}\";\n ownMoved = \"${{toString ./data}}{changed}\";\n \
             input = builtins.readFile (dep + \"/v\");\n fn = x: x;\n password = \"HUNTER{changed}\";\n \
             {extra}\n}}\n"
        )
    };
    write("flake.nix", &flake);
    write("options.nix", OPTIONS);
    write("data", "old");
    write(
        "box.nix",
        &conf("1", "fromGone = builtins.readFile (gone + \"/v\");"),
    );
    write("flake.lock", &prefetch());
    let old = commit(at, "old");

    std::fs::write(dep.path().join("v"), "two").unwrap();
    commit(dep.path(), "two");
    write(
        "options.nix",
        &OPTIONS.replace("\"password\"", "\"password\" \"added\""),
    );
    write("data", "new");
    write(
        "box.nix",
        &conf("2", "fromGone = \"here\";\n added = 1;\n unset = 3;"),
    );
    write("flake.lock", &prefetch());
    let new = commit(at, "new");

    // The clean tree the machine runs: the same `revCount` on both sides.
    let (got, view) = d(&nix, at, &new, "count", false, || {}).await;
    assert_eq!(got, [Reference, Equal], "{:?}", view.rows);
    assert_eq!(view.rows[1].value, "2");

    let nothing = || {};
    for (path, expected) in [
        ("same", [Reference, Equal]),
        ("changed", [Reference, Differs]),
        ("own", [Reference, NotKnown]),
        ("ownMoved", [Reference, Differs]),
        ("input", [Reference, Differs]),
        ("password", [Hidden, Hidden]),
        ("fn", [NotKnown, NotKnown]),
    ] {
        let (got, view) = d(&nix, at, &old, path, false, nothing).await;
        assert_eq!(got, expected, "{path}: {:?}", view.detail);
        assert!(view.title.contains(&old[..8]), "{}", view.title);
    }
    let (got, view) = d(&nix, at, &old, "password", true, nothing).await;
    assert_eq!(got, [Reference, Differs]);
    assert!(view.rows[1].value.contains("HUNTER2"));
    let (got, view) = d(&nix, at, &old, "input", false, nothing).await;
    assert_eq!(
        (
            got,
            view.rows[0].value.as_str(),
            view.rows[1].value.as_str()
        ),
        (vec![Reference, Differs], "\"one\"", "\"two\""),
        "each side has its own lock file"
    );
    let (got, view) = d(&nix, at, &old, "added", false, nothing).await;
    assert_eq!(got, [Verdict::NoOption, NotKnown], "{:?}", view.detail);
    let (got, view) = d(&nix, at, &old, "unset", false, nothing).await;
    assert_eq!(got, [Verdict::NotSet, Differs], "{:?}", view.detail);
    let (got, view) = d(&nix, at, &old, "fromGone", false, nothing).await;
    assert_eq!(got, [NotKnown, NotKnown]);
    assert_eq!(
        view.rows[0].value,
        "it needs a download, and auspex does not fetch"
    );
    assert_eq!(view.rows[1].value, "\"here\"", "the other side stays");

    // A dirty tree is the pending side as it is.
    write("box.nix", &conf("7", "fromGone = \"here\";\n added = 1;"));
    let (got, view) = d(&nix, at, &old, "changed", false, nothing).await;
    assert_eq!(
        (got, view.rows[1].value.as_str()),
        (vec![Reference, Differs], "7")
    );
    // A dirty tree has no `revCount`; the commit keeps its own.
    let (got, view) = d(&nix, at, &old, "count", false, || {}).await;
    assert_eq!(
        (
            got,
            view.rows[0].value.as_str(),
            view.rows[1].value.as_str()
        ),
        (vec![Reference, Differs], "1", "0")
    );
    // One that changes during the run says nothing.
    let edit = || write("data", "edited while the run went on");
    let (got, view) = d(&nix, at, &old, "same", false, edit).await;
    assert_eq!(got, [NotKnown, NotKnown], "{:?}", view.note);
    // A checkout that does not load: its side says why, the deployed value stays.
    write("box.nix", "{ ");
    let (got, view) = d(&nix, at, &old, "same", false, nothing).await;
    assert_eq!(got, [Reference, NotKnown], "{:?}", view.rows);
    assert!(view.rows[0].value.contains('1'));
    write("flake.nix", "{ ");
    let (got, view) = d(&nix, at, &old, "same", false, nothing).await;
    assert_eq!(got, [Reference, NotKnown], "{:?}", view.detail);
    run(
        at,
        "git",
        &["checkout", "-q", "flake.nix", "box.nix", "data"],
    );

    // A shallow clone: its own commit can be read, the one before is not there.
    let clone = tempdir();
    let url = format!("file://{}", at.display());
    run(
        clone.path(),
        "git",
        &["clone", "-q", "--depth", "1", &url, "c"],
    );
    let shallow = clone.path().join("c");
    let head = run(&shallow, "git", &["rev-parse", "HEAD"]);
    let (got, view) = d(&nix, &shallow, &head, "same", false, nothing).await;
    assert_eq!(got, [Reference, Equal], "{:?}", view.detail);
    let (got, view) = d(&nix, &shallow, &old, "same", false, nothing).await;
    assert_eq!(got.len(), 0);
    assert_eq!(
        view.detail,
        [format!(
            "the deployed commit {} is not in the local fleet checkout",
            &old[..8]
        )]
    );
}

/// The reviewer's case: nix would lock the missing input as it is today and call it deployed.
#[tokio::test]
async fn a_commit_that_does_not_lock_its_inputs_is_refused_with_a_real_nix_repl() {
    let Some((nix, required)) = common::real_nix() else {
        eprintln!("SKIPPED: nix is not on PATH");
        return;
    };
    if find_on_path("git").is_none() {
        assert!(!required, "git is not on PATH");
        eprintln!("SKIPPED: git is not on PATH");
        return;
    }
    let Some(lib) = nixpkgs_lib(&nix) else {
        assert!(!required, "the check gave no nixpkgs lib");
        eprintln!("SKIPPED: no nixpkgs at hand without fetching one");
        return;
    };
    let dep = tempdir();
    run(dep.path(), "git", &["init", "-q"]);
    std::fs::write(dep.path().join("v"), "one").unwrap();
    commit(dep.path(), "one");
    let flake = |inputs: &str| {
        format!(
            "{{ {inputs} outputs = a: {{ nixosConfigurations.box = (import {lib}).evalModules {{ \
             modules = [ {{ options.same = (import {lib}).mkOption {{ }}; \
             config.same = if a ? dep then builtins.readFile (a.dep + \"/v\") else \"none\"; }} ]; }}; }}; }}"
        )
    };
    let input = |name: &str| {
        format!(
            "inputs.{name} = {{ url = \"git+file://{}\"; flake = false; }};",
            dep.path().display()
        )
    };
    let repo = tempdir();
    let at = repo.path();
    run(at, "git", &["init", "-q"]);

    // No inputs and no lock file: nothing to lock.
    std::fs::write(at.join("flake.nix"), flake("")).unwrap();
    let bare = commit(at, "no inputs");
    let (got, view) = d(&nix, at, &bare, "same", false, || {}).await;
    assert_eq!(got, [Reference, Equal], "{:?}", view.detail);

    // An input and no lock file; then a lock file that lacks another one.
    std::fs::write(at.join("flake.nix"), flake(&input("dep"))).unwrap();
    let unlocked = commit(at, "no lock");
    run(
        at,
        &nix,
        &[
            "--extra-experimental-features",
            "nix-command flakes",
            "flake",
            "lock",
            "--offline",
        ],
    );
    std::fs::write(at.join("flake.nix"), flake(&(input("dep") + &input("two")))).unwrap();
    let lacking = commit(at, "lock lacks one");
    std::fs::write(dep.path().join("v"), "two").unwrap();
    commit(dep.path(), "two");

    for deployed in [&unlocked, &lacking] {
        let (got, view) = d(&nix, at, deployed, "same", false, || {}).await;
        assert_eq!(got.len(), 0, "{:?}", view.rows);
        assert_eq!(
            view.detail,
            ["the deployed commit's lock file is not up to date with its flake.nix"]
        );
    }

    // An input with uncommitted changes cannot be locked, so nix only warns and succeeds: also
    // where the user's nix.conf turns the warning off.
    std::fs::write(dep.path().join("v"), "dirty").unwrap();
    let Some(t) = tools(&[]) else { return };
    let quiet = tempdir();
    let program = find_on_path(nix.to_str().unwrap()).unwrap();
    let quiet_nix = t.script(
        quiet.path(),
        "nix",
        &format!(
            "exec '{}' --option warn-dirty false \"$@\"",
            program.display()
        ),
    );
    let (got, view) = d(quiet_nix.as_os_str(), at, &unlocked, "same", false, || {}).await;
    assert_eq!(got.len(), 0, "{:?}", view.rows);
    assert_eq!(
        view.detail,
        ["the deployed commit does not lock all its inputs"]
    );
}
