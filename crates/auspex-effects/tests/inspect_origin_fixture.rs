//! Where a value was set, asked of the real `nix repl`, about a flake that uses nixpkgs' module
//! system (its `lib` alone) on modules of its own.
//!
//! The `ci-test` check gives it a `nix` and nixpkgs' `lib` (`AUSPEX_TEST_NIX`,
//! `AUSPEX_TEST_NIXPKGS_LIB`), and then it must run. Elsewhere it is skipped, with a message,
//! when there is no `nix`, `git` or nixpkgs at hand without fetching one.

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
  inputs.extra.url = "path:@extra@";
  outputs = { nixlib, extra, ... }: {
    nixosConfigurations.box = (nixlib.lib.evalModules {
      specialArgs = { who = "special"; };
      modules = [ ./options.nix ./entries.nix ./a.nix ./b.nix ./c.nix extra.module ];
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
    special = mkOption { type = str; };
    argued = mkOption { type = str; };
    named = mkOption { type = str; };
    fromInput = mkOption { type = str; };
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
  ports = lib.mkBefore [ 22 ];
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
  ports = lib.mkDefault (lib.mkBefore [ 1 ]);
}
"#;

/// Options whose priority is settled entry by entry, one with an `apply`, an alias and a
/// group; and modules that need what the evaluation hands them.
const ENTRIES: &str = r#"{ lib, ... }:
let
  inherit (lib) mkOption mkForce mkDefault types;
  str = types.str;
in
{
  imports = [
    (lib.mkRenamedOptionModule [ "old" ] [ "new" ])
    { _file = "/first.nix"; env.EDITOR = mkDefault "nano"; }
    { _file = "/second.nix"; env.EDITOR = "vim"; }
    { _file = "/first.nix"; variables.EDITOR = mkDefault "nano"; }
    { _file = "/second.nix"; variables.EDITOR = "vim"; }
    { _file = "/first.nix"; services.web.serviceConfig.Restart = "always"; }
    { _file = "/second.nix"; services.web.serviceConfig.Restart = mkForce "no"; }
    { _file = "/first.nix"; sysctl."kernel.kptr_restrict" = mkDefault "1"; }
    { _file = "/second.nix"; sysctl."kernel.kptr_restrict" = mkForce "2"; }
    { _file = "/first.nix"; rev = [ { v = "1"; } { v = "2"; } ]; }
    { _file = "/second.nix"; new = "6"; grp.inner = "x"; }
    { _file = "/first.nix"; secretEnum = "HUNTER-ENUM"; }
    { _file = "/first.nix"; forced.k = "plain"; settings.Foo = "plain"; }
    { _file = "/second.nix"; forced = mkForce { k = "forced"; }; settings = mkForce { Foo = "forced"; grp.x = "y"; }; }
    { _file = "/second.nix"; defaulted.k = "set"; plain.k = "set"; maybe.k = "set"; }
    { _file = "/first.nix"; maybe.k = mkDefault "low"; custom.k = "x"; }
    { _file = "/first.nix"; moduled = { config.k = "plain"; }; }
    { _file = "/second.nix"; moduled = mkForce { k = "forced"; }; }
    { config._module.args.handed = "handed"; }
    ({ who, ... }: { special = who; })
    ({ handed, ... }: { argued = handed; })
    { named = lib.mkDefinition { file = "/elsewhere.nix"; value = "x"; }; }
  ];
  options = {
    env = mkOption { type = types.attrsOf str; };
    variables = mkOption {
      type = types.attrsOf (types.oneOf [ (types.listOf str) str ]);
      apply = lib.mapAttrs (_: v: lib.concatStringsSep ":" (lib.toList v));
    };
    services = mkOption {
      type = types.attrsOf (types.submodule {
        options.serviceConfig = mkOption { type = types.attrsOf str; };
      });
    };
    sysctl = mkOption {
      type = types.submodule { freeformType = types.attrsOf str; };
      default = { };
    };
    rev = mkOption {
      type = types.listOf (types.submodule { options.v = mkOption { type = str; }; });
      apply = lib.reverseList;
    };
    new = mkOption { type = str; };
    grp.inner = mkOption { type = str; };
    secretEnum = mkOption { type = types.enum [ "HUNTER-ENUM" ]; };
    forced = mkOption {
      type = types.submodule { freeformType = types.attrsOf str; };
    };
    settings = mkOption {
      type = types.submodule {
        freeformType = types.attrsOf types.anything;
        options.declared = mkOption { type = str; default = "d"; };
        options.grp.x = mkOption { type = str; };
      };
    };
    moduled = mkOption {
      type = types.submodule { freeformType = types.attrsOf str; };
    };
    defaulted = mkOption {
      type = types.submodule { freeformType = types.attrsOf str; };
      default = { k = "dflt"; };
    };
    plain = mkOption { type = types.attrsOf str; default = { k = "dflt"; }; };
    maybe = mkOption { type = types.nullOr (types.attrsOf str); };
    custom = mkOption {
      type = types.attrsOf str // { merge = loc: defs: (types.attrsOf str).merge loc defs; };
    };
    "nl\noverridden: none" = mkOption { type = str; default = "d"; };
  };
}
"#;

const EXTRA_FLAKE: &str = "{ outputs = _: { module = ./m.nix; }; }";
const EXTRA: &str = "{ fromInput = \"from the input\"; }";

fn run(dir: &Path, program: &std::ffi::OsStr, args: &[&str]) -> Option<String> {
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
fn nixpkgs_lib(dir: &Path, nix: &std::ffi::OsStr) -> Option<String> {
    if let Ok(lib) = std::env::var("AUSPEX_TEST_NIXPKGS_LIB") {
        return Some(lib);
    }
    let nixpkgs = std::env::var("AUSPEX_TEST_NIXPKGS").ok().or_else(|| {
        run(
            dir,
            nix,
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

fn lines(origin: &Origin, path: &[Segment]) -> String {
    origin
        .lines(path)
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
    let extra = tempdir();
    let Some(lib) = nixpkgs_lib(repo.path(), &nix) else {
        assert!(!required, "the check gave no nixpkgs lib");
        eprintln!("SKIPPED: no nixpkgs at hand without fetching one");
        return;
    };
    fs::write(extra.path().join("flake.nix"), EXTRA_FLAKE).unwrap();
    fs::write(extra.path().join("m.nix"), EXTRA).unwrap();
    let files = [
        (
            "flake.nix",
            FLAKE
                .replace("@lib@", &lib)
                .replace("@extra@", extra.path().to_str().unwrap()),
        ),
        ("entries.nix", ENTRIES.to_owned()),
        ("options.nix", OPTIONS.to_owned()),
        ("a.nix", A.to_owned()),
        ("b.nix", B.to_owned()),
        ("c.nix", C.to_owned()),
    ];
    for (name, text) in &files {
        fs::write(repo.path().join(name), text).unwrap();
    }
    run(repo.path(), "git".as_ref(), &["init", "-q"]).unwrap();
    run(repo.path(), "git".as_ref(), &["add", "."]).unwrap();
    // The lock file is made before the commit, so the repl finds it.
    run(
        repo.path(),
        &nix,
        &[
            "--extra-experimental-features",
            "nix-command flakes",
            "flake",
            "lock",
        ],
    )
    .unwrap();
    run(repo.path(), "git".as_ref(), &["add", "."]).unwrap();
    run(
        repo.path(),
        "git".as_ref(),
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
        program: nix.clone(),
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
        let segments = path.clone();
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
                let text = lines(&found, &segments);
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
        ports.contains("./a.nix\n    [ 1 items ]\n  ./b.nix\n    [ 1 items ]\noverridden:\n  ./c.nix  (mkDefault (1000))\n    [ 1 items ]"),
        "{ports}"
    );
    let (_, element) = ask(&["ports", "0"], true).await;
    assert!(
        element.starts_with("ports\nthe node is not an option"),
        "{element}"
    );
    assert!(
        element.contains("overridden (of the whole option"),
        "{element}"
    );
    assert!(!element.contains("overridden: none"), "{element}");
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
            "./b.nix\n    \"/from-b\"\noverridden inside this entry (the entry itself is not checked):\n  ./a.nix  (mkDefault (1000))\n    \"/from-a\""
        ),
        "{shell}"
    );
    let (_, entry) = ask(&["users", "bob"], true).await;
    assert!(
        entry.starts_with("users\nthe node is not an option"),
        "{entry}"
    );
    assert!(entry.contains("overridden: none"), "{entry}");
    // A hostile name is a name.
    let (_, hostile) = ask(&["${abort \"pwned\"}"], true).await;
    assert!(
        hostile.starts_with("\"${abort \\\"pwned\\\"}\"\n"),
        "{hostile}"
    );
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

    // What modules are handed: `specialArgs`, `_module.args`, a definition with a file of its
    // own, and a module of a lock file input.
    for (name, want) in [
        (
            "special",
            "./entries.nix\n    \"special\"\noverridden: none",
        ),
        ("argued", "./entries.nix\n    \"handed\"\noverridden: none"),
        ("named", "/elsewhere.nix\n    \"x\"\noverridden: none"),
        (
            "fromInput",
            "extra: m.nix\n    \"from the input\"\noverridden: none",
        ),
    ] {
        let (_, text) = ask(&[name], true).await;
        assert!(text.contains(want), "{want:?} in:\n{text}");
    }
    // Entries settle their own priority.
    for (path, won, lost) in [
        (
            &["env", "EDITOR"][..],
            "priority: plain (100)\n",
            "/first.nix  (mkDefault (1000))\n    \"nano\"",
        ),
        (
            &["services", "web", "serviceConfig", "Restart"],
            "priority: mkForce (50) inside this entry",
            "/first.nix  (plain (100))\n    \"always\"",
        ),
        (
            &["sysctl", "kernel.kptr_restrict"],
            "priority: mkForce (50)",
            "/first.nix  (mkDefault (1000))\n    \"1\"",
        ),
    ] {
        let (_, text) = ask(path, true).await;
        assert!(text.contains("about the entry"), "{text}");
        assert!(
            text.contains(won) && text.contains(lost),
            "{won:?} {lost:?} in:\n{text}"
        );
        assert!(text.contains("that count:\n  /second.nix"), "{text}");
    }
    // What the whole set was given, and its default, count against an entry.
    let under = "priority: plain (100), under a set given mkForce (50)";
    for (path, lost) in [
        (["forced", "k"], "/first.nix  (plain (100))\n    \"plain\""),
        (
            ["settings", "Foo"],
            "/first.nix  (plain (100))\n    \"plain\"",
        ),
    ] {
        let (_, text) = ask(&path, true).await;
        assert!(text.contains(under) && text.contains(lost), "{text}");
    }
    for name in ["defaulted", "plain"] {
        let (_, text) = ask(&[name, "k"], true).await;
        assert!(
            text.contains("option's default (1500))\n    \"dflt\""),
            "{text}"
        );
        assert!(!text.contains("overridden: none"), "{text}");
    }
    let (_, maybe) = ask(&["maybe", "k"], true).await;
    assert!(maybe.contains("about the entry k"), "{maybe}");
    assert!(maybe.contains("/first.nix  (mkDefault (1000))"), "{maybe}");
    // A group a freeform type declares, and a type with a `merge` of its own.
    for path in [["settings", "grp"], ["custom", "k"], ["moduled", "k"]] {
        let (_, text) = ask(&path, true).await;
        assert!(text.contains("priority (of the whole option)"), "{text}");
        assert!(!text.contains("overridden: none"), "{text}");
    }
    let (_, bob) = ask(&["users", "bob"], true).await;
    assert!(bob.contains("about the entry bob below it:"), "{bob}");
    // An `apply`: nothing is gone into by name or index, and nothing sure is said below it.
    let (_, variable) = ask(&["variables", "EDITOR"], true).await;
    assert!(
        variable.contains("changes its value (`apply`)"),
        "{variable}"
    );
    assert!(
        variable.contains("priority (of the whole option)"),
        "{variable}"
    );
    assert!(!variable.contains("overridden: none"), "{variable}");
    let (_, reversed) = ask(&["rev", "0", "v"], true).await;
    assert!(reversed.starts_with("rev\n"), "{reversed}");
    assert!(
        reversed.contains("changes its value (`apply`)"),
        "{reversed}"
    );
    let (_, old) = ask(&["old"], true).await;
    assert!(old.ends_with("an alias of new: look there"), "{old}");
    let (_, group) = ask(&["grp"], true).await;
    assert!(group.contains("a group of options"), "{group}");
    let (_, kind) = ask(&["secretEnum"], false).await;
    assert!(!kind.contains("HUNTER"), "{kind}");
    let (_, forged) = ask(&["nl\noverridden: none"], true).await;
    assert!(
        forged.starts_with("\"nl\\noverridden: none\"\n"),
        "{forged}"
    );

    drop(jobs);
    task.await.unwrap();
}
