//! The config inspector's evaluator against the real `nix repl` and a tiny flake with no
//! inputs: the framing, the value kinds, errors, hostile names and the memory cap's plumbing.
//!
//! Skipped, with a message, when `nix` or `git` is not on `PATH`, as in the `ci-pure` sandbox,
//! which has no Nix daemon to evaluate against.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::files::What;
use auspex_domain::inspect::{Answer, Segment, Value};
use auspex_effects::CancellationToken;
use auspex_effects::inspect::{Job, Params, session};
use common::{find_on_path, tempdir};
use tokio::sync::{mpsc, oneshot};

const FLAKE: &str = r#"{
  outputs = _: {
    nixosConfigurations."odd.name".config = {
      text = "two\nlines \"quoted\" \${x} é";
      number = 42;
      flag = true;
      nothing = null;
      list = [ 1 2 3 ];
      fn = x: x;
      where = ./flake.nix;
      drv = derivation { name = "hello"; system = "x86_64-linux"; builder = "/bin/sh"; };
      boom = throw "boom";
      loop = let x = x; in x;
      password = "hunter2";
      token = derivation { name = "HUNTER-drv"; system = "x86_64-linux"; builder = "/bin/sh"; };
      long = builtins.concatStringsSep "" (builtins.genList (_: "é") 5000);
      "a.b" = 1;
      "\${abort \"pwned\"}" = 2;
      "q\"uote\\\n:q" = 3;
      neighbour = let dbPassword = "NEIGHBOUR-SECRET"; r = { inherit dbPassword; }; in r.missing;
      typed = builtins.length "HUNTER-typed";
      multi = throw "first line\nHUNTER-second\nerror: HUNTER-third";
      nested = builtins.addErrorContext "while doing \"HUNTER-ctx\"" (throw "inner \"HUNTER-q\" failed");
      many = builtins.listToAttrs (builtins.genList (i: { name = "n${toString i}"; value = i; }) 2001);
    };
  };
}
"#;

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=auspex", "-c", "user.email=auspex@invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(ok.status.success(), "git {args:?}: {ok:?}");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one repl, asked about every kind of value"
)]
async fn the_fixture_with_a_real_nix_repl() {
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
    fs::write(repo.path().join("flake.nix"), FLAKE).unwrap();
    git(repo.path(), &["init", "-q"]);
    git(repo.path(), &["add", "flake.nix"]);
    git(repo.path(), &["commit", "-q", "-m", "fixture"]);

    let (jobs, incoming) = mpsc::unbounded_channel();
    let params = Params {
        program: nix,
        git: "git".into(),
        timeout: Duration::from_secs(600),
        max_memory_mib: 2048,
    };
    let task = tokio::spawn(session(params, incoming, CancellationToken::new()));
    let flake = repo.path().to_str().unwrap().to_owned();
    let ask = async |path: &[&str], reveal: bool| -> Answer {
        let (reply, answer) = oneshot::channel();
        jobs.send(Job {
            flake: flake.clone(),
            machine: "odd.name".to_owned(),
            class: MachineClass::Nixos,
            path: path
                .iter()
                .map(|a| Segment::Attr((*a).to_owned()))
                .collect(),
            reveal,
            what: What::Node,
            at: None,
            cancel: CancellationToken::new(),
            reply,
        })
        .unwrap();
        answer.await.unwrap().unwrap()
    };

    let root = ask(&[], true).await;
    assert!(
        root.source
            .as_deref()
            .is_some_and(|s| s.starts_with("rev ")),
        "{:?} {:?}",
        root.source,
        root.node.as_ref().err()
    );
    let Ok(Value::Set { total, names }) = root.node else {
        panic!("the root is not a set: {:?}", root.node.err());
    };
    assert_eq!(total, names.len());
    // Every name, hostile ones included, leads back to its own value.
    for (name, want) in [
        ("a.b", "1"),
        ("${abort \"pwned\"}", "2"),
        ("q\"uote\\\n:q", "3"),
    ] {
        assert!(names.iter().any(|n| n == name), "{name:?} in {names:?}");
        assert_eq!(
            ask(&[name], true).await.node,
            Ok(Value::Scalar(want.to_owned())),
            "{name:?}"
        );
    }
    assert_eq!(
        ask(&["text"], true).await.node,
        Ok(Value::Str {
            bytes: "two\nlines \"quoted\" ${x} é".len(),
            text: "two\nlines \"quoted\" ${x} é".to_owned()
        })
    );
    for (name, want) in [("number", "42"), ("flag", "true"), ("nothing", "null")] {
        assert_eq!(
            ask(&[name], true).await.node,
            Ok(Value::Scalar(want.to_owned()))
        );
    }
    assert_eq!(
        ask(&["list"], true).await.node,
        Ok(Value::List { total: 3 })
    );
    assert_eq!(ask(&["fn"], true).await.node, Ok(Value::Function));
    assert_eq!(
        ask(&["drv"], true).await.node,
        Ok(Value::Derivation("hello".to_owned()))
    );
    let Ok(Value::Path(path)) = ask(&["where"], true).await.node else {
        panic!("not a path");
    };
    assert!(path.ends_with("flake.nix"), "{path}");
    let boom = ask(&["boom"], true).await.node.unwrap_err();
    assert!(boom.contains("error: boom"), "{boom}");
    let looped = ask(&["loop"], true).await.node.unwrap_err();
    assert!(looped.contains("infinite recursion"), "{looped}");
    assert_eq!(ask(&["password"], false).await.node, Ok(Value::Withheld));
    assert_eq!(ask(&["token"], false).await.node, Ok(Value::Withheld));
    assert_eq!(
        ask(&["token"], true).await.node,
        Ok(Value::Derivation("HUNTER-drv".to_owned()))
    );
    // Nix prints values and source lines in errors: none of it gets through.
    for (name, said) in [
        ("neighbour", "attribute 'missing' missing"),
        ("typed", "expected a list but found a string: …"),
        ("multi", "the message is hidden"),
        ("nested", "inner \"…\""),
    ] {
        let why = ask(&[name], true).await.node.unwrap_err();
        assert!(why.contains(said), "{name}: {why}");
        assert!(
            !why.contains("HUNTER") && !why.contains("NEIGHBOUR") && !why.contains('|'),
            "{name}: {why}"
        );
    }
    let Ok(Value::Set { total, names }) = ask(&["many"], true).await.node else {
        panic!("not a set");
    };
    assert_eq!((total, names.len()), (2001, 2000));
    // Cut in the middle of a character: still an answer.
    let Ok(Value::Str { bytes, text }) = ask(&["long"], true).await.node else {
        panic!("not a string");
    };
    assert_eq!(bytes, 10_000);
    assert!(text.len() <= 2002, "{}", text.len());

    drop(jobs);
    task.await.unwrap();
}
