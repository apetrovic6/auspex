//! Where a value was set, asked of the real `nix repl`, about a flake that uses nixpkgs' module
//! system (its `lib` alone) on modules of its own.
//!
//! Skipped, with a message, when `nix` or `git` is not on `PATH`, or no nixpkgs is at hand
//! without fetching one (`AUSPEX_TEST_NIXPKGS`, or `<nixpkgs>`), as in the `ci-pure` sandbox.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::origin::Origin;
use auspex_domain::inspect::{Segment, Value};
use auspex_effects::CancellationToken;
use auspex_effects::inspect::{Job, Params, session};
use common::{find_on_path, tempdir};
use tokio::sync::{mpsc, oneshot};

const FLAKE: &str = r#"{
  inputs.nixlib.url = "path:@lib@";
  outputs = { nixlib, ... }: {
    nixosConfigurations.box = (nixlib.lib.evalModules {
      modules = [ ./options.nix ./a.nix ./b.nix ./c.nix ];
    }) // { inherit (nixlib) lib; };
  };
}
"#;

const OPTIONS: &str = r#"{ lib, ... }:
let
  inherit (lib) mkOption types;
  str = types.str;
in
{
  options = {
    flag = mkOption { type = types.bool; default = true; };
    host = mkOption { type = str; default = "d"; description = "The name."; };
    ports = mkOption { type = types.listOf types.int; };
    unset = mkOption { type = str; };
    computed = mkOption { type = str; defaultText = lib.literalExpression "config.host + 1"; };
    secretToken = mkOption { type = str; };
    bad = mkOption { type = str; description = "Throws."; };
    "${"$"}{abort \"pwned\"}" = mkOption { type = types.int; };
    users = mkOption {
      type = types.attrsOf (types.submodule {
        options = {
          shell = mkOption { type = str; default = "/bin/sh"; };
          password = mkOption { type = str; };
        };
      });
    };
  };
}
"#;

const A: &str = r#"{ lib, ... }:
{
  host = lib.mkForce "forced";
  ports = [ 22 ];
  secretToken = lib.mkDefault "HUNTER-low";
  users.bob.shell = lib.mkDefault "/from-a";
  users.bob.password = lib.mkDefault "HUNTER-loser";
}
"#;

const B: &str = r#"{
  host = "plain";
  ports = [ 443 ];
  secretToken = "HUNTER-top";
  "${"$"}{abort \"pwned\"}" = 5;
  users.bob.shell = "/from-b";
  users.bob.password = "HUNTER-winner";
}
"#;

const C: &str = r#"{ config, lib, ... }:
{
  host = lib.mkIf config.flag (lib.mkDefault "dflt");
  bad = throw "boom-definition";
}
"#;

fn run(dir: &Path, program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// nixpkgs' `lib`, without fetching anything.
fn nixpkgs_lib(dir: &Path) -> Option<String> {
    let nixpkgs = std::env::var("AUSPEX_TEST_NIXPKGS").ok().or_else(|| {
        run(
            dir,
            "nix",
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
    })?;
    let lib = format!("{nixpkgs}/lib");
    Path::new(&lib).join("flake.nix").is_file().then_some(lib)
}

fn lines(origin: &Origin, segments: usize) -> String {
    origin
        .lines(segments)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one repl, asked about every kind of option"
)]
async fn where_values_were_set_with_a_real_nix_repl() {
    for tool in ["nix", "git"] {
        if find_on_path(tool).is_none() {
            eprintln!("SKIPPED: {tool} is not on PATH (as inside the ci-pure sandbox)");
            return;
        }
    }
    let repo = tempdir();
    let Some(lib) = nixpkgs_lib(repo.path()) else {
        eprintln!("SKIPPED: no nixpkgs at hand without fetching one");
        return;
    };
    let files = [
        ("flake.nix", FLAKE.replace("@lib@", &lib)),
        ("options.nix", OPTIONS.to_owned()),
        ("a.nix", A.to_owned()),
        ("b.nix", B.to_owned()),
        ("c.nix", C.to_owned()),
    ];
    for (name, text) in &files {
        fs::write(repo.path().join(name), text).unwrap();
    }
    run(repo.path(), "git", &["init", "-q"]).unwrap();
    run(repo.path(), "git", &["add", "."]).unwrap();
    // The lock file is made before the commit, so the repl finds it.
    run(
        repo.path(),
        "nix",
        &[
            "--extra-experimental-features",
            "nix-command flakes",
            "flake",
            "lock",
        ],
    )
    .unwrap();
    run(repo.path(), "git", &["add", "."]).unwrap();
    run(
        repo.path(),
        "git",
        &[
            "-c",
            "user.name=auspex",
            "-c",
            "user.email=auspex@invalid",
            "commit",
            "-q",
            "-m",
            "fixture",
        ],
    )
    .unwrap();

    let (jobs, incoming) = mpsc::unbounded_channel();
    let params = Params {
        program: "nix".into(),
        timeout: Duration::from_secs(600),
        max_memory_mib: 2048,
    };
    let task = tokio::spawn(session(params, incoming, CancellationToken::new()));
    let flake = repo.path().to_str().unwrap().to_owned();
    let ask = async |path: &[&str], reveal: bool| -> (Box<Origin>, String) {
        let (reply, answer) = oneshot::channel();
        let path: Vec<Segment> = path
            .iter()
            .map(|a| {
                a.parse()
                    .map_or_else(|_| Segment::Attr((*a).to_owned()), Segment::Index)
            })
            .collect();
        let segments = path.len();
        jobs.send(Job {
            flake: flake.clone(),
            machine: "box".to_owned(),
            class: MachineClass::Nixos,
            path,
            reveal,
            origin: true,
            cancel: CancellationToken::new(),
            reply,
        })
        .unwrap();
        match answer.await.unwrap().unwrap().node {
            Ok(Value::Origin(found)) => {
                let text = lines(&found, segments);
                (found, text)
            }
            other => panic!("no origin: {:?}", other.err()),
        }
    };

    // mkForce over plain over mkDefault, a false-or-true mkIf, and the option's own default.
    let (_, host) = ask(&["host"], true).await;
    for want in [
        "priority: mkForce (50)",
        "type: string",
        "default: \"d\"",
        "definitions that count:\n  ./a.nix\n    \"forced\"\noverridden:",
        "  ./b.nix  (plain (100))\n    \"plain\"",
        "  ./c.nix  (mkDefault (1000))\n    \"dflt\"",
        "declared in:\n  ./options.nix:9",
        "description:\n  The name.",
    ] {
        assert!(host.contains(want), "{want:?} in:\n{host}");
    }
    // Two merged list definitions, and an element of the list.
    let (_, ports) = ask(&["ports"], true).await;
    assert!(
        ports.contains("./b.nix\n    [ 1 items ]\n  ./a.nix\n    [ 1 items ]\noverridden: none"),
        "{ports}"
    );
    let (_, element) = ask(&["ports", "0"], true).await;
    assert!(
        element.starts_with("ports\nthe node is not an option"),
        "{element}"
    );
    let (_, unset) = ask(&["unset"], true).await;
    assert!(unset.contains("not defined anywhere"), "{unset}");
    assert!(unset.contains("default: none"), "{unset}");
    let (_, computed) = ask(&["computed"], true).await;
    assert!(
        computed.contains("default: computed (config.host + 1)"),
        "{computed}"
    );
    // Inside a submodule, and the entry itself.
    let (_, shell) = ask(&["users", "bob", "shell"], true).await;
    assert!(
        shell.starts_with("users.bob.shell\ntype: string"),
        "{shell}"
    );
    assert!(shell.contains("default: \"/bin/sh\""), "{shell}");
    assert!(
        shell.contains(
            "./b.nix\n    \"/from-b\"\noverridden:\n  ./a.nix  (mkDefault (1000))\n    \"/from-a\""
        ),
        "{shell}"
    );
    let (_, entry) = ask(&["users", "bob"], true).await;
    assert!(
        entry.starts_with("users\nthe node is not an option"),
        "{entry}"
    );
    // A hostile name is a name.
    let (_, hostile) = ask(&["${abort \"pwned\"}"], true).await;
    assert!(hostile.starts_with("${abort \"pwned\"}\n"), "{hostile}");
    assert!(hostile.contains("./b.nix\n    5"), "{hostile}");
    // Secrets, the losing ones too, are not asked for until revealed.
    for path in [&["secretToken"][..], &["users", "bob", "password"]] {
        let (found, text) = ask(path, false).await;
        assert!(found.winner_values.is_none() && found.loser_values.is_none());
        assert!(!text.contains("HUNTER"), "{text}");
        assert!(
            text.contains("./a.nix  (mkDefault (1000))\n    hidden"),
            "{text}"
        );
        let (_, shown) = ask(path, true).await;
        assert!(shown.contains("\"HUNTER-l"), "{shown}");
    }
    // One field throws and the others stay.
    let (_, bad) = ask(&["bad"], true).await;
    assert!(bad.contains("boom-definition"), "{bad}");
    assert!(bad.contains("type: string"), "{bad}");
    assert!(bad.contains("description:\n  Throws."), "{bad}");
    assert!(!bad.contains("overridden: none"), "{bad}");

    drop(jobs);
    task.await.unwrap();
}
