//! The comparison's questions against the real `nix repl`: two machines of a flake built on
//! nixpkgs' module system, and what each answers for every kind of value.
//!
//! Skipped, with a message, when `nix`, `git` or a nixpkgs that needs no fetching is not at
//! hand. The `ci-test` check gives it both and then it fails rather than skip.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::compare::Compared;
use auspex_domain::inspect::files::What;
use auspex_domain::inspect::{Segment, Value};
use auspex_effects::CancellationToken;
use auspex_effects::inspect::{Job, Params, session};
use common::{find_on_path, tempdir};
use tokio::sync::{mpsc, oneshot};

const FLAKE: &str = r"{
  outputs = _:
    let
      lib = import @lib@;
      machine = module: lib.evalModules { modules = [ ./options.nix module ]; };
    in {
      nixosConfigurations.box = machine ./box.nix;
      nixosConfigurations.other = machine ./other.nix;
    };
}
";

const OPTIONS: &str = r#"{ lib, ... }:
let
  inherit (lib) mkOption types;
  any = mkOption { type = types.anything; };
in {
  imports = [
    (lib.mkRenamedOptionModule [ "was" ] [ "number" ])
    (lib.mkRemovedOptionModule [ "removed" ] "")
  ];
  options = {
    assertions = mkOption { type = types.listOf types.unspecified; default = [ ]; };
    warnings = mkOption { type = types.listOf types.str; default = [ ]; };
    empty = mkOption { type = types.attrsOf types.int; };
    number = mkOption { type = types.int; };
    text = mkOption { type = types.str; default = "same"; };
    names = mkOption { type = types.attrsOf types.int; };
    ports = mkOption { type = types.listOf types.int; default = [ ]; };
    drv = any;
    file = mkOption { type = types.path; };
    fn = any;
    holds = any;
    outs = any;
    nestedOuts = any;
    stringy = any;
    infinite = any;
    negative = any;
    nan = any;
    nothing = any;
    pathText = any;
    h.nested = any;
    renamedDrv = any;
    deep = any;
    wide = any;
    unset = mkOption { type = types.str; };
    thrown = any;
    keys = mkOption { type = types.attrsOf types.anything; };
    hidden.password = mkOption { type = types.str; };
    built = any;
    fetched = any;
    cloned = any;
    hgSsh = any;
    hgHttp = any;
    users = mkOption {
      type = types.attrsOf (types.submodule { options.shell = mkOption { type = types.str; }; });
    };
    free = mkOption { type = types.submodule { freeformType = types.attrsOf types.str; }; };
  };
}
"#;

const COMMON: &str = r#"
  drv = derivation { name = "hello"; system = "x86_64-linux"; builder = "/bin/sh"; };
  file = ./options.nix;
  fn = x: x;
  holds = { inside = x: x; };
  infinite = 1.0e308 * 10;
  negative = -1.0e308 * 10;
  nan = let inf = 1.0e308 * 10; in inf - inf;
  nothing = null;
  # An unset option of the same name, read by a value that is set.
  h.nested = (lib.evalModules { modules = [ { options.h.nested = lib.mkOption { }; } ]; }).config.h.nested;
  deep = let loop = n: { inherit n; next = loop (n + 1); }; in loop 0;
  wide = builtins.genList (i: i) 5000;
  thrown = throw "boom-value";
  built = builtins.readFile (derivation { name = "out"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "echo x > $out" ]; });
  fetched = builtins.fetchurl "http://example.invalid/x";
  cloned = (builtins.fetchGit { url = "http://example.invalid/g"; }).outPath;
  hgSsh = (builtins.fetchMercurial "ssh://example.invalid/hg").outPath;
  hgHttp = (builtins.fetchMercurial "http://example.invalid/hg").outPath;
"#;

const BOX: &str = r#"{ lib, ... }: {
@common@
  number = lib.mkForce 1;
  names = { b = 2; a = 1; };
  ports = [ 22 443 ];
  keys = { apiToken = "HUNTER-one"; plain = "p"; };
  hidden.password = "HUNTER-pw";
  users.bob.shell = "/bin/sh";
  free.extra = "here";
  outs = { outPath = "/x"; rev = "a"; };
  nestedOuts = [ { a = { outPath = "/x"; enable = true; }; } ];
  stringy = { __toString = "s"; rev = "a"; };
  pathText = ./options.nix;
  renamedDrv = derivation { name = "hello"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "a" ]; };
}
"#;

const OTHER: &str = r#"{ lib, ... }: {
  imports = [ { options.onlyOther = @lib_option@; } ];
  config = {
@common@
    number = 1;
    names = { a = 1; b = 2; };
    ports = [ 443 22 ];
    keys = { plain = "p"; };
    hidden.password = "HUNTER-pw";
    users = { };
    free = { };
    onlyOther = 1;
    outs = { outPath = "/x"; rev = "b"; };
    nestedOuts = [ { a = { outPath = "/x"; enable = false; }; } ];
    stringy = { __toString = "s"; rev = "b"; };
    pathText = toString ./options.nix;
    renamedDrv = derivation { name = "hello"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "b" ]; };
  };
}
"#;

fn run(dir: &Path, program: &std::ffi::OsStr, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(
            ["-c", "user.name=auspex", "-c", "user.email=auspex@invalid"]
                .iter()
                .filter(|_| program == "git"),
        )
        .args(args)
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one flake, asked about every kind of value"
)]
async fn two_machines_compared_with_a_real_nix_repl() {
    let Some((nix, required)) = common::real_nix() else {
        eprintln!("SKIPPED: nix is not on PATH");
        return;
    };
    if find_on_path("git").is_none() {
        assert!(!required, "git is not on PATH");
        eprintln!("SKIPPED: git is not on PATH");
        return;
    }
    let repo = tempdir();
    let nixpkgs = std::env::var("AUSPEX_TEST_NIXPKGS").ok().or_else(|| {
        run(
            repo.path(),
            &nix,
            &[
                "--extra-experimental-features",
                "nix-command flakes",
                "eval",
                "--offline",
                "--impure",
                "--raw",
                "--expr",
                "toString <nixpkgs>",
            ],
        )
    });
    let lib = std::env::var("AUSPEX_TEST_NIXPKGS_LIB")
        .ok()
        .or_else(|| nixpkgs.map(|n| format!("{n}/lib")))
        .filter(|l| Path::new(l).join("flake.nix").is_file());
    let Some(lib) = lib else {
        assert!(!required, "the check gave no nixpkgs lib");
        eprintln!("SKIPPED: no nixpkgs at hand without fetching one");
        return;
    };
    let option = format!("(import {lib}).mkOption {{ }}");
    let files = [
        ("flake.nix", FLAKE.replace("@lib@", &lib)),
        ("options.nix", OPTIONS.to_owned()),
        ("box.nix", BOX.replace("@common@", COMMON)),
        (
            "other.nix",
            OTHER
                .replace("@common@", COMMON)
                .replace("@lib_option@", &option),
        ),
    ];
    for (name, text) in &files {
        fs::write(repo.path().join(name), text).unwrap();
    }
    run(repo.path(), "git".as_ref(), &["init", "-q"]).unwrap();
    run(repo.path(), "git".as_ref(), &["add", "."]).unwrap();
    run(repo.path(), "git".as_ref(), &["commit", "-qm", "f"]).unwrap();

    let ran = repo.path().join("hg-ran");
    let users = tempdir();
    script(
        &users.path().join("hg"),
        &format!("echo \"$@\" >> '{}'\nexit 1", ran.display()),
    );
    let wrapped = users.path().join("nix");
    script(
        &wrapped,
        &format!(
            "case \"${{PATH%%:*}}\" in\n  */auspex-no-hg-*) PATH=\"${{PATH%%:*}}:{users}:${{PATH#*:}}\" ;;\n  \
             *) PATH=\"{users}:$PATH\" ;;\nesac\nexec '{nix}' \"$@\"",
            users = users.path().display(),
            nix = find_on_path(nix.to_str().unwrap())
                .unwrap_or_else(|| nix.clone().into())
                .display(),
        ),
    );
    let (jobs, incoming) = mpsc::unbounded_channel();
    let params = Params {
        program: wrapped.into_os_string(),
        git: "git".into(),
        timeout: Duration::from_secs(600),
        max_memory_mib: 2048,
    };
    let task = tokio::spawn(session(params, incoming, CancellationToken::new()));
    let flake = repo.path().to_str().unwrap().to_owned();
    let ask = async |machine: &str, path: &str, reveal: bool| -> Result<Compared, String> {
        let (reply, answer) = oneshot::channel();
        jobs.send(Job {
            flake: flake.clone(),
            machine: machine.to_owned(),
            class: MachineClass::Nixos,
            path: path
                .split('.')
                .map(|a| Segment::Attr(a.to_owned()))
                .collect(),
            reveal,
            what: What::Compare,
            at: None,
            cancel: CancellationToken::new(),
            reply,
        })
        .unwrap();
        let answer = answer.await.unwrap().unwrap();
        answer.node.map(|v| match v {
            Value::Compared(found) => *found,
            _ => panic!("not a comparison"),
        })
    };
    let text = |found: Result<Compared, String>| match found {
        Ok(Compared::Value { text, .. }) => text,
        other => panic!("no value: {other:?}"),
    };

    let mut both = Vec::new();
    for machine in ["box", "other"] {
        both.push([
            text(ask(machine, "number", false).await),
            text(ask(machine, "text", false).await),
            text(ask(machine, "names", false).await),
            text(ask(machine, "ports", false).await),
            text(ask(machine, "drv", false).await),
            text(ask(machine, "file", false).await),
        ]);
    }
    let (first, second) = (&both[0], &both[1]);
    assert_eq!(first[0], "1", "mkForce is not part of the value");
    assert_eq!(first[1], "\"same\"");
    assert_eq!(first[2], r#"{"s":[["a",1],["b",2]]}"#);
    assert_eq!(first[3], r#"{"l":[22,443]}"#);
    assert!(first[4].starts_with(r#"{"d":"/nix/store/"#), "{}", first[4]);
    assert!(first[5].contains("options.nix"), "{}", first[5]);
    for i in [0, 1, 2, 4, 5] {
        assert_eq!(first[i], second[i]);
    }
    assert_ne!(first[3], second[3], "a list's order counts");

    let err = |found: Result<Compared, String>| found.unwrap_err();
    assert_eq!(err(ask("box", "fn", false).await), "it is a function");
    assert_eq!(err(ask("box", "holds", false).await), "it holds a function");
    for path in ["outs", "nestedOuts", "stringy", "pathText", "renamedDrv"] {
        let (a, b) = (
            text(ask("box", path, false).await),
            text(ask("other", path, false).await),
        );
        assert_ne!(a, b, "{path}");
    }
    assert!(first[5].starts_with(r#"{"p":"#), "{}", first[5]);
    for path in ["infinite", "negative", "nan"] {
        let why = err(ask("box", path, false).await);
        assert!(why.contains("infinity or NaN"), "{path}: {why}");
    }
    assert_eq!(text(ask("box", "nothing", false).await), "null");
    // Defined, though nix's words are those of an unset option of its name.
    let why = err(ask("box", "h.nested", false).await);
    assert!(why.contains("has no value"), "{why}");
    for path in ["deep", "wide"] {
        let why = err(ask("box", path, false).await);
        assert!(why.contains("too large or too deep"), "{path}: {why}");
    }
    assert_eq!(ask("box", "unset", false).await, Ok(Compared::NotSet));
    // An old name has its target's value; a removed one is nix's error; and a set with no
    // definition and no default is the empty set nix makes of it.
    assert_eq!(text(ask("box", "was", false).await), "1");
    let why = err(ask("box", "removed", false).await);
    assert!(why.contains("removed"), "{why}");
    assert_eq!(text(ask("box", "empty", false).await), r#"{"s":[]}"#);
    let why = err(ask("box", "thrown", false).await);
    assert!(why.contains("boom-value"), "{why}");
    assert_eq!(
        err(ask("box", "built", false).await),
        "it needs a build, and auspex does not build"
    );
    for path in ["fetched", "cloned"] {
        assert_eq!(
            err(ask("box", path, false).await),
            "it needs a download, and auspex does not fetch",
            "{path}"
        );
    }
    assert_eq!(ask("box", "onlyOther", false).await, Ok(Compared::NoOption));
    assert_eq!(ask("box", "hidden", false).await, Ok(Compared::Group));
    assert_eq!(ask("box", "keys", false).await, Ok(Compared::Hidden));
    assert_eq!(
        ask("box", "hidden.password", false).await,
        Ok(Compared::Hidden)
    );
    let shown = ask("box", "hidden.password", true).await;
    assert_eq!(
        shown,
        Ok(Compared::Value {
            text: "\"HUNTER-pw\"".to_owned(),
            rootless: None,
            secret: true
        })
    );
    assert!(text(ask("box", "keys", true).await).contains("HUNTER-one"));
    assert!(text(ask("other", "keys", false).await).contains("\"p\""));
    assert_eq!(
        text(ask("box", "users.bob.shell", false).await),
        "\"/bin/sh\""
    );
    assert_eq!(
        ask("other", "users.bob.shell", false).await,
        Ok(Compared::NotThere)
    );
    assert_eq!(text(ask("box", "free.extra", false).await), "\"here\"");
    assert_eq!(
        ask("other", "free.extra", false).await,
        Ok(Compared::NotThere)
    );
    for path in ["hgSsh", "hgHttp"] {
        let why = err(ask("box", path, false).await);
        assert!(why.contains("hg"), "{path}: {why}");
    }
    assert!(!ran.exists(), "the user's hg was started");

    // A flake that does not load says why.
    let (reply, answer) = oneshot::channel();
    jobs.send(Job {
        flake: "path:/nonexistent-auspex".to_owned(),
        machine: "box".to_owned(),
        class: MachineClass::Nixos,
        path: Vec::new(),
        reveal: false,
        what: What::Compare,
        at: None,
        cancel: CancellationToken::new(),
        reply,
    })
    .unwrap();
    let why = err(answer.await.unwrap().unwrap().node.map(|_| unreachable!()));
    // nix words it differently in a sandbox; either way it is about the path, which is cut out.
    assert!(why.starts_with("error: ") && why.contains('…'), "{why}");

    drop(jobs);
    task.await.unwrap();
}
