//! The option diff's adapter: a fake `nix` and `git` for what they are asked and how they can
//! fail, and one run of the real ones over a tiny flake. No network and no real fleet.

#![cfg(unix)]

mod common;

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use auspex_domain::access::{Login, OPTIONS, State, compare, view_lines};
use auspex_domain::behind::DeployedCommit;
use auspex_effects::access::{AccessAnswer, AccessParams, access};
use auspex_effects::nix::FlakeRef;
use auspex_effects::{CancellationToken, Cancelled};
use common::{PATIENT, Tools, find_on_path, still_alive_after_wait, tempdir, tools, wait_for_pids};

const ID: &str = "0123456789abcdef0123456789abcdef01234567";

/// Every option absent but the one every NixOS has.
fn nothing() -> String {
    let entries: Vec<String> = OPTIONS
        .iter()
        .map(|(n, _)| {
            let value = if *n == "services.openssh.enable" {
                "\"v\":true"
            } else {
                "\"absent\":true"
            };
            format!("\"{n}\":{{{value}}}")
        })
        .collect();
    format!("{{{}}}", entries.join(","))
}

struct Fakes {
    dir: tempfile::TempDir,
    git: PathBuf,
    nix: PathBuf,
    flake: FlakeRef,
}

/// A `git` that has [`ID`], and a `nix` running `body` after logging its argv.
fn fakes(t: &Tools, git_body: &str, nix_body: &str) -> Fakes {
    let dir = tempdir();
    fs::create_dir(dir.path().join("fleet")).unwrap();
    fs::create_dir(dir.path().join("fleet/.git")).unwrap();
    fs::write(dir.path().join("answer"), nothing()).unwrap();
    let git = t.script(
        dir.path(),
        "git",
        &format!("echo \"$@\" >> '@dir@/git-argv'\n{git_body}"),
    );
    let nix = t.script(
        dir.path(),
        "nix",
        // The lock question succeeds unless a test writes what it does into `metadata`.
        &format!(
            "printf '%s\\n' \"$@\" >> '@dir@/nix-argv'\n\
             case \"$*\" in *'flake metadata'*) \
             [ -e '@dir@/metadata' ] && . '@dir@/metadata'; exit 0 ;; esac\n{nix_body}"
        ),
    );
    let flake = FlakeRef::new(dir.path().join("fleet").to_str().unwrap()).unwrap();
    assert!(flake.is_git(), "{flake:?}");
    Fakes {
        dir,
        git,
        nix,
        flake,
    }
}

/// Has [`ID`], which is also `HEAD`, with a clean tree.
const HAS_IT: &str = "case \"$*\" in *status*) printf '## main\\0' ;; *config*) ;; \
     *is-shallow*) echo false ;; *) echo 0123456789abcdef0123456789abcdef01234567 ;; esac";

async fn ask_with(
    f: &Fakes,
    machine: &str,
    commit: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<AccessAnswer, Cancelled> {
    let params = AccessParams {
        nix: f.nix.as_os_str(),
        git: f.git.as_os_str(),
        timeout,
        max_memory_mib: 4096,
    };
    let commit = DeployedCommit::parse(commit).unwrap();
    access(&params, &f.flake, machine, &commit, cancel).await
}

async fn ask(f: &Fakes, commit: &str) -> AccessAnswer {
    ask_with(f, "box", commit, PATIENT, &CancellationToken::new())
        .await
        .unwrap()
}

#[tokio::test]
async fn one_offline_eval_per_side_at_the_commit_and_as_the_fleet_is() {
    let Some(t) = tools(&["cat"]) else { return };
    let f = fakes(&t, HAS_IT, "@cat@ '@dir@/answer'");
    ask(&f, ID).await.unwrap();
    let argv = fs::read_to_string(f.dir.path().join("nix-argv")).unwrap();
    let installables: Vec<&str> = argv
        .lines()
        .filter(|l| l.contains('#') && l.starts_with("git+"))
        .collect();
    assert_eq!(installables.len(), 2, "{argv}");
    assert!(installables[0].contains(&format!("rev={ID}#nixosConfigurations.\"box\"")));
    assert!(!installables[1].contains("rev="), "{installables:?}");
    for (flag, times) in [
        // The two evaluations and the lock question before them.
        ("--offline", 3),
        ("--json", 2),
        // The deployed side takes the lock file as it is; the pending one writes none.
        ("--no-update-lock-file", 2),
        ("--no-write-lock-file", 1),
    ] {
        assert_eq!(argv.lines().filter(|l| *l == flag).count(), times, "{flag}");
    }
    let git = fs::read_to_string(f.dir.path().join("git-argv")).unwrap();
    // The commit, then the tree before and after the two evaluations.
    assert_eq!(git.lines().count(), 8, "{git}");
    assert!(git.contains("rev-parse --verify"), "{git}");
    assert!(!git.contains("fetch"), "{git}");
}

#[tokio::test]
async fn what_cannot_be_compared_says_why_and_evaluates_nothing() {
    let Some(t) = tools(&["cat"]) else { return };
    let f = fakes(&t, "exit 1", "exit 0");
    let why = ask(&f, ID).await.unwrap_err();
    assert!(
        why.contains("01234567 is not in the local fleet checkout"),
        "{why}"
    );
    let why = ask(&f, &format!("{ID}-dirty")).await.unwrap_err();
    assert!(why.contains("uncommitted changes"), "{why}");
    let why = ask_with(&f, "a\"b", ID, PATIENT, &CancellationToken::new())
        .await
        .unwrap()
        .unwrap_err();
    assert!(why.contains("cannot be named"), "{why}");
    let remote = Fakes {
        flake: FlakeRef::new("github:example/fleet").unwrap(),
        ..f
    };
    let why = ask(&remote, ID).await.unwrap_err();
    assert!(why.contains("not a local git repository"), "{why}");
    assert!(!remote.dir.path().join("nix-argv").exists());
}

/// The `hg` that `nix` finds is auspex's, for as long as `nix` runs.
#[tokio::test]
async fn nix_finds_the_hg_that_does_nothing() {
    let Some(t) = tools(&["cat"]) else { return };
    let f = fakes(
        &t,
        HAS_IT,
        "hg clone ssh://invalid.invalid/x 2>> '@dir@/hg-said'\n@cat@ '@dir@/answer'",
    );
    ask(&f, ID).await.unwrap();
    let said = fs::read_to_string(f.dir.path().join("hg-said")).unwrap();
    assert_eq!(said.matches("auspex runs no hg here").count(), 2, "{said}");
}

#[tokio::test]
async fn a_failing_or_garbled_eval_says_which_side() {
    let Some(t) = tools(&["cat"]) else { return };
    let f = fakes(&t, HAS_IT, "echo 'error: boom' >&2; exit 1");
    let why = ask(&f, ID).await.unwrap_err();
    assert!(
        why.contains("evaluating the deployed configuration"),
        "{why}"
    );
    assert!(why.contains("boom"), "{why}");

    // Only the pending side fails.
    let f = fakes(
        &t,
        HAS_IT,
        "case \"$*\" in *rev=*) @cat@ '@dir@/answer';; *) echo '{}';; esac",
    );
    let why = ask(&f, ID).await.unwrap_err();
    assert!(why.contains("did not answer with the options"), "{why}");
}

#[tokio::test]
async fn a_hostile_reason_is_one_bounded_line() {
    let Some(t) = tools(&["cat"]) else { return };
    let f = fakes(
        &t,
        HAS_IT,
        "printf 'error: \\033[2J%05000d\\n' 0 >&2; exit 1",
    );
    let why = ask(&f, ID).await.unwrap_err();
    assert!(why.chars().count() <= 300, "{}", why.len());
    assert!(!why.contains(['\u{1b}', '\n']), "{why:?}");
}

#[tokio::test]
async fn a_hanging_eval_times_out_and_is_killed() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let f = fakes(&t, HAS_IT, "echo $$ > '@dir@/pid'; exec @sleep@ 150");
    let answer = ask_with(
        &f,
        "box",
        ID,
        common::scaled(Duration::from_secs(2)),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let why = answer.unwrap_err();
    assert!(why.contains("timed out"), "{why}");
    let pids = wait_for_pids(&f.dir.path().join("pid"), 1);
    assert_eq!(still_alive_after_wait(&pids), [] as [i32; 0]);
}

#[tokio::test]
async fn cancelling_kills_the_eval() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let f = fakes(&t, HAS_IT, "echo $$ > '@dir@/pid'; exec @sleep@ 150");
    let cancel = CancellationToken::new();
    let pid = f.dir.path().join("pid");
    let (answer, pids) = tokio::join!(ask_with(&f, "box", ID, PATIENT, &cancel), async {
        let pid = pid.clone();
        let pids = tokio::task::spawn_blocking(move || wait_for_pids(&pid, 1))
            .await
            .unwrap();
        cancel.cancel();
        pids
    });
    assert_eq!(answer.unwrap_err(), Cancelled);
    assert_eq!(still_alive_after_wait(&pids), [] as [i32; 0]);
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=auspex", "-c", "user.email=auspex@invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

const SECRET: &str = "PRIVATE-MATERIAL-MUST-NOT-APPEAR";

/// A hand-written "configuration" with no nixpkgs: `config` and the `options` that exist.
/// Secrets sit beside every selected field.
fn flake(ssh_port: u16, inline: &[String]) -> String {
    let inline: Vec<String> = inline.iter().map(|k| format!("{k:?}")).collect();
    let inline = inline.join(" ");
    format!(
        r#"{{
  outputs = _: {{
    nixosConfigurations.box = rec {{
      config = {{
        services.openssh = {{
          enable = true; ports = [ {ssh_port} ]; openFirewall = true; listenAddresses = [ ];
          settings = {{ PasswordAuthentication = false; Banner = "{SECRET}"; }};
          hostKeys = [ "{SECRET}" ];
        }};
        services.tailscale = {{ enable = throw "no"; authKeyFile = "{SECRET}"; }};
        networking.firewall = {{
          enable = true; allowedTCPPorts = [ {ssh_port} ]; extraCommands = "{SECRET}";
          allowedTCPPortRanges = [ ]; trustedInterfaces = [ ];
        }};
        networking.wireguard.interfaces.wg0 = {{
          ips = [ "10.0.0.2/24" ]; privateKey = "{SECRET}"; privateKeyFile = "{SECRET}";
          peers = [ {{ publicKey = "pub"; presharedKey = "{SECRET}"; allowedIPs = [ ]; }} ];
        }};
        systemd.network.netdevs.wg1 = {{
          netdevConfig = {{ Name = "wg1"; Kind = "wireguard"; }};
          wireguardConfig.PrivateKey = "{SECRET}";
        }};
        users.users.root = {{
          hashedPassword = "{SECRET}"; password = "{SECRET}";
          openssh.authorizedKeys = {{
            keys = [ {inline} ];
            keyFiles = [ ./keys/me/root.pub ];
          }};
        }};
        users.users.nobody = {{ }};
      }};
      options = {{
        services.openssh = {{ enable = 1; ports = 1; openFirewall = 1; listenAddresses = 1; settings = 1; }};
        services.tailscale.enable = 1;
        networking.firewall = {{ enable = 1; allowedTCPPorts = 1; extraCommands = 1; allowedTCPPortRanges = 1; trustedInterfaces = 1; }};
        networking.wireguard.interfaces = 1;
        systemd.network.netdevs = 1;
        users.users = 1;
      }};
    }};
  }};
}}
"#
    )
}

#[tokio::test]
async fn real_nix_selects_by_name_and_reads_the_deployed_commit() {
    for tool in ["nix", "git"] {
        if find_on_path(tool).is_none() {
            eprintln!("SKIPPED: {tool} is not on PATH (as inside the ci-pure sandbox)");
            return;
        }
    }
    let repo = tempdir();
    let write = |name: &str, text: &str| fs::write(repo.path().join(name), text).unwrap();
    let commit = || {
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "c"]);
        git(repo.path(), &["rev-parse", "HEAD"])
    };
    git(repo.path(), &["init", "-q", "-b", "main"]);
    fs::create_dir_all(repo.path().join("keys/me")).unwrap();
    // As many shapes as `keyId` in nix and `key_entry` in Rust have to agree on.
    let keys = [
        "ssh-ed25519 AAAA me at  home".to_owned(),
        format!(
            "from=\"10.0.0.1\",command=\"echo  two\" ssh-rsa {} r",
            "A".repeat(1400)
        ),
        "sk-ssh-ed25519@openssh.com BBBBBA== token".to_owned(),
    ];
    write("flake.nix", &flake(22, &keys));
    write("keys/me/root.pub", &format!("{SECRET} one\n"));
    let inline = commit();
    // The same keys, moved into the file.
    write("flake.nix", &flake(22, &[]));
    let file = format!(
        "{SECRET} one\n# mine\n\n  {}  \n{}\n{}\n",
        keys[0], keys[1], keys[2]
    );
    write("keys/me/root.pub", &file);
    let filed = commit();

    let params = AccessParams {
        nix: "nix".as_ref(),
        git: "git".as_ref(),
        timeout: Duration::from_secs(600),
        max_memory_mib: 4096,
    };
    let flake_ref = FlakeRef::new(repo.path().to_str().unwrap()).unwrap();
    let since = async |deployed: &str| {
        let (old, new, tree) = access(
            &params,
            &flake_ref,
            "box",
            &DeployedCommit::parse(deployed).unwrap(),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        let login = Login {
            user: "root",
            port: 22,
        };
        let diff = compare(&old, &new, login);
        assert_eq!(diff.unreadable, ["services.tailscale.enable"], "{diff:?}");
        assert_eq!(tree.as_deref().map(str::len), Some(40), "a clean tree");
        let all = format!("{old:?} {new:?} {:?}", view_lines(State::Compared(&diff)));
        assert!(!all.contains(SECRET), "{all}");
        diff
    };
    let moved = since(&inline).await;
    assert_eq!(moved.changes, [], "{moved:?}");
    // Another commit is another store path of the key file, with the same text in it.
    write("README", "text\n");
    commit();
    let readme = since(&filed).await;
    assert_eq!(readme.changes, [], "{readme:?}");

    write("flake.nix", &flake(2222, &[]));
    write(
        "keys/me/root.pub",
        &format!("{SECRET} one\n{}\n{}\n", keys[0], keys[1]),
    );
    commit();
    let diff = since(&filed).await;
    assert_eq!(diff.lockouts, ["ssh ports 22 → 2222"], "{diff:?}");
    assert_eq!(diff.warnings, ["1 of root's 4 authorised keys removed"]);
}

#[tokio::test]
async fn nix_runs_with_no_way_to_the_network_and_under_the_memory_limit() {
    let Some(t) = tools(&["cat"]) else { return };
    let f = fakes(
        &t,
        HAS_IT,
        "export -p > '@dir@/env'; ulimit -v > '@dir@/limit'; @cat@ '@dir@/answer'",
    );
    ask(&f, ID).await.unwrap();
    // `sh` may quote either way.
    let env = fs::read_to_string(f.dir.path().join("env"))
        .unwrap()
        .replace('"', "'");
    assert!(env.contains("GIT_ALLOW_PROTOCOL='file'"), "{env}");
    for name in ["http_proxy", "https_proxy", "ftp_proxy", "all_proxy"] {
        for name in [name.to_owned(), name.to_ascii_uppercase()] {
            assert!(
                env.contains(&format!("{name}='http://127.0.0.1:1'")),
                "{name}: {env}"
            );
        }
    }
    assert!(!env.to_ascii_lowercase().contains("no_proxy"), "{env}");
    if cfg!(target_os = "linux") {
        let limit = fs::read_to_string(f.dir.path().join("limit")).unwrap();
        assert_eq!(limit.trim(), (4096 * 1024).to_string());
    }
    let argv = fs::read_to_string(f.dir.path().join("nix-argv")).unwrap();
    assert!(argv.contains("--max-jobs\n0\n--builders\n\n"), "{argv}");
}

/// `nix` quotes the source around an error, and values inside its message.
#[tokio::test]
async fn a_reason_is_the_message_with_no_value_in_it() {
    let Some(t) = tools(&["cat"]) else { return };
    let said = async |message: &str| {
        let body = format!(
            "@cat@ >&2 <<'EOF'\nerror:\n       … while evaluating\n            \
             1| key = \"SOURCE-SECRET\";\n       error: {message}\n            \
             2| SOURCE-SECRET\nEOF\nexit 1"
        );
        let why = ask(&fakes(&t, HAS_IT, &body), ID).await.unwrap_err();
        assert!(!why.contains("SECRET"), "{message}: {why}");
        assert!(!why.contains('\n'), "{why}");
        why
    };
    // Quoted every way, unpaired, and bare after the words nix writes before a value.
    for message in [
        "expected a set but found a string: \"VALUE-SECRET\"",
        "string 'VALUE-SECRET' is not an integer",
        "cannot use `VALUE-SECRET' here",
        "bad input \"VALUE-SECRET",
        "a \"quoted \"VALUE-SECRET\" value\"",
        "cannot coerce a set: { key = VALUE-SECRET; }",
    ] {
        said(message).await;
    }
    let why = said("attribute 'openssh' missing").await;
    assert!(why.ends_with(": attribute 'openssh' missing"), "{why}");
}

#[tokio::test]
async fn an_input_that_would_be_fetched_is_said_to_be_gone() {
    let Some(t) = tools(&[]) else { return };
    let f = fakes(
        &t,
        HAS_IT,
        "echo \"error: unable to download 'http://example.invalid/y'\" >&2; exit 1",
    );
    let why = ask(&f, ID).await.unwrap_err();
    assert!(
        why.contains("an input of the deployed configuration is no longer in the store"),
        "{why}"
    );
}

#[tokio::test]
async fn an_answer_names_its_tree_only_when_that_was_clean_and_did_not_move() {
    let Some(t) = tools(&["cat"]) else { return };
    let tree = async |git: &str| {
        let f = fakes(&t, git, "@cat@ '@dir@/answer'");
        ask(&f, ID).await.unwrap().2
    };
    assert_eq!(tree(HAS_IT).await.as_deref(), Some(ID));
    let dirty = format!(
        "case \"$*\" in *status*) printf '## main\\0 M flake.nix\\0' ;; *config*) ;; \
         *is-shallow*) echo false ;; *) echo {ID} ;; esac"
    );
    assert_eq!(tree(&dirty).await, None);
    // `HEAD` is another commit the second time it is read.
    let moving = format!(
        "case \"$*\" in *status*) printf '## main\\0' ;; *config*) ;; \
         *is-shallow*) echo false ;; *'rev-parse --verify HEAD'*) \
         if [ -e '@dir@/seen' ]; then echo 89abcdef0123456789abcdef0123456789abcdef; else echo {ID}; : > '@dir@/seen'; fi ;; \
         *) echo {ID} ;; esac"
    );
    assert_eq!(tree(&moving).await, None);
}

#[tokio::test]
async fn gits_answer_has_to_be_the_commit_asked_about() {
    let Some(t) = tools(&[]) else { return };
    let f = fakes(
        &t,
        "echo ffffffffffffffffffffffffffffffffffffffff",
        "exit 0",
    );
    let why = ask(&f, ID).await.unwrap_err();
    assert!(why.contains("not in the local fleet checkout"), "{why}");
    assert!(!f.dir.path().join("nix-argv").exists());
}

#[tokio::test]
async fn both_sides_run_under_one_time_budget() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let side = common::scaled(Duration::from_secs(4)).as_secs_f64();
    let f = fakes(&t, HAS_IT, &format!("@sleep@ {side}; @cat@ '@dir@/answer'"));
    let why = ask_with(
        &f,
        "box",
        ID,
        common::scaled(Duration::from_secs(6)),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(why.contains("pending configuration timed out"), "{why}");
}

/// The git calls before the evaluations share their budget.
#[tokio::test]
async fn the_git_calls_count_against_the_same_budget() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let budget = common::scaled(Duration::from_secs(4));
    let lookup = (budget * 3 / 4).as_secs_f64();
    // The lookup uses most of it, and the look after it never returns.
    let slow = format!(
        "case \"$*\" in *rev-parse*--verify*) @sleep@ {lookup} ;; *status*) @sleep@ 150 ;; esac; \
         {HAS_IT}"
    );
    let f = fakes(&t, &slow, "@cat@ '@dir@/answer'");
    let started = std::time::Instant::now();
    let why = ask_with(&f, "box", ID, budget, &CancellationToken::new())
        .await
        .unwrap()
        .unwrap_err();
    assert!(why.contains("timed out"), "{why}");
    // Each with the whole budget would take one and three quarters of it.
    let spent = started.elapsed();
    assert!(
        spent < budget + auspex_effects::access::LAST_LOOK + common::slack(),
        "{spent:?}"
    );
}

/// Both sides are read: a late look costs the word on the tree, not the comparison.
#[tokio::test]
async fn a_last_look_that_fails_keeps_the_comparison_and_says_so() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    for last in ["@sleep@ 150", "exit 1"] {
        let git = format!(
            "case \"$*\" in *status*) [ -e '@dir@/looked' ] && {{ {last}; }}; \
             : > '@dir@/looked' ;; esac; {HAS_IT}"
        );
        let f = fakes(&t, &git, "@cat@ '@dir@/answer'");
        let (old, new, tree) = ask_with(
            &f,
            "box",
            ID,
            common::scaled(Duration::from_secs(3)),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!old.tree_unsure && new.tree_unsure, "{last}");
        assert_eq!(tree.as_deref(), Some(ID), "{last}");
    }
    let f = fakes(&t, HAS_IT, "@cat@ '@dir@/answer'");
    assert!(!ask(&f, ID).await.unwrap().1.tree_unsure);
}

/// The last look has its own few seconds, whatever the evaluations left.
#[tokio::test]
async fn the_last_look_has_time_of_its_own() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let budget = common::scaled(Duration::from_secs(4));
    let side = (budget * 2 / 5).as_secs_f64();
    let git = format!(
        "case \"$*\" in *status*) [ -e '@dir@/looked' ] && @sleep@ 2; : > '@dir@/looked' ;; esac; \
         {HAS_IT}"
    );
    let f = fakes(&t, &git, &format!("@sleep@ {side}; @cat@ '@dir@/answer'"));
    let (_, new, _) = ask_with(&f, "box", ID, budget, &CancellationToken::new())
        .await
        .unwrap()
        .unwrap();
    assert!(!new.tree_unsure);
}

/// A configuration the option names do not fit is not a configuration with no change.
#[tokio::test]
async fn a_side_without_the_ssh_option_cannot_be_compared() {
    let Some(t) = tools(&["cat"]) else { return };
    let f = fakes(&t, HAS_IT, "@cat@ '@dir@/answer'");
    let none = nothing().replace("\"v\":true", "\"absent\":true");
    fs::write(f.dir.path().join("answer"), none).unwrap();
    let why = ask(&f, ID).await.unwrap_err();
    assert!(why.contains("defines no services.openssh.enable"), "{why}");
}

/// The real `nix`, a flake input that is in no store, and a server on the loopback that counts
/// who calls: nobody may.
#[tokio::test]
async fn real_nix_makes_no_request_for_an_input_that_is_not_in_the_store() {
    for tool in ["nix", "git"] {
        if find_on_path(tool).is_none() {
            eprintln!("SKIPPED: {tool} is not on PATH (as inside the ci-pure sandbox)");
            return;
        }
    }
    let Ok(server) = TcpListener::bind("127.0.0.1:0") else {
        eprintln!("SKIPPED: no loopback here");
        return;
    };
    let port = server.local_addr().unwrap().port();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    std::thread::spawn(move || {
        for stream in server.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    let url = |path: &str| format!("http://127.0.0.1:{port}/{path}");
    let git_input = url("x.git");
    let tarball = url("y.tar.gz");
    let inputs = [
        (
            format!("git+{git_input}"),
            format!(
                r#""type":"git","url":"{git_input}","ref":"refs/heads/main","rev":"{ID}","revCount":1"#
            ),
            format!(r#""type":"git","url":"{git_input}""#),
        ),
        (
            tarball.clone(),
            format!(r#""type":"tarball","url":"{tarball}""#),
            format!(r#""type":"tarball","url":"{tarball}""#),
        ),
    ];
    for (input, locked, original) in inputs {
        let repo = tempdir();
        git(repo.path(), &["init", "-q", "-b", "main"]);
        let flake = format!(
            r#"{{
  inputs.dep = {{ url = "{input}"; flake = false; }};
  outputs = {{ self, dep }}: {{
    nixosConfigurations.box = {{
      config.services.openssh.enable = builtins.pathExists "${{dep}}/x";
      options.services.openssh.enable = 1;
    }};
  }};
}}
"#
        );
        let lock = format!(
            r#"{{"nodes":{{"dep":{{"flake":false,"locked":{{"lastModified":1,"narHash":"sha256-{port:0>43}=",{locked}}},"original":{{{original}}}}},"root":{{"inputs":{{"dep":"dep"}}}}}},"root":"root","version":7}}"#
        );
        fs::write(repo.path().join("flake.nix"), flake).unwrap();
        fs::write(repo.path().join("flake.lock"), lock).unwrap();
        git(repo.path(), &["add", "flake.nix", "flake.lock"]);
        git(repo.path(), &["commit", "-q", "-m", "deployed"]);
        let deployed = git(repo.path(), &["rev-parse", "HEAD"]);
        let params = AccessParams {
            nix: "nix".as_ref(),
            git: "git".as_ref(),
            timeout: Duration::from_secs(600),
            max_memory_mib: 4096,
        };
        let why = access(
            &params,
            &FlakeRef::new(repo.path().to_str().unwrap()).unwrap(),
            "box",
            &DeployedCommit::parse(&deployed).unwrap(),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{input}: {why}");
        assert!(why.contains("no longer in the store"), "{input}: {why}");
    }
}

const WARNING: &str = "echo \"warning: not writing lock file of flake 'git+file:///x' because it \
    has an unlocked input ('git+file:///dep')\" >&2";

/// The lock question refuses, also where nix only warns and succeeds, and nothing is evaluated.
#[tokio::test]
async fn a_deployed_commit_that_does_not_lock_its_inputs_cannot_be_compared() {
    let Some(t) = tools(&["cat"]) else { return };
    let stale = "echo \"error: flake 'git+file:///x' requires lock file changes but they're not \
        allowed due to '--no-update-lock-file'\" >&2; exit 1";
    // Only the end of stderr is kept: a warning before that much is not seen.
    let flood = format!(
        "{WARNING}; i=0; while [ $i -lt 1500 ]; do \
         echo 'trace: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; i=$((i+1)); done"
    );
    for (metadata, words) in [
        (WARNING, "the deployed commit does not lock all its inputs"),
        (
            stale,
            "the deployed commit's lock file is not up to date with its flake.nix",
        ),
        (
            flood.as_str(),
            "nix printed too much to tell what the deployed commit locks",
        ),
    ] {
        let f = fakes(&t, HAS_IT, "@cat@ '@dir@/answer'");
        fs::write(f.dir.path().join("metadata"), metadata).unwrap();
        assert_eq!(ask(&f, ID).await.unwrap_err(), words);
        let argv = fs::read_to_string(f.dir.path().join("nix-argv")).unwrap();
        assert!(!argv.lines().any(|l| l == "eval"), "{argv}");
        assert!(argv.contains("warn-dirty\ntrue\n"), "{argv}");
    }
}

/// A `nix` with flakes on, as a user's `nix.conf` has them, and with `warn-dirty` off, which
/// hides the warning the lock question looks for unless auspex turns it on again.
fn quiet_nix(t: &Tools, dir: &Path, nix: &std::ffi::OsStr) -> PathBuf {
    let program = find_on_path(nix.to_str().unwrap()).unwrap();
    t.script(
        dir,
        "nix",
        &format!(
            "exec '{}' --extra-experimental-features 'nix-command flakes' \
             --option warn-dirty false \"$@\"",
            program.display()
        ),
    )
}

/// The real `nix`: an input of this computer that moved on would be read as it is today.
#[tokio::test]
async fn real_nix_refuses_a_deployed_commit_that_does_not_lock_its_inputs() {
    let Some((nix, required)) = common::real_nix() else {
        eprintln!("SKIPPED: nix is not on PATH");
        return;
    };
    if find_on_path("git").is_none() {
        assert!(!required, "git is not on PATH");
        eprintln!("SKIPPED: git is not on PATH");
        return;
    }
    // The comparison relies on the user's nix.conf for flakes; the check's nix has none.
    let Some(t) = tools(&[]) else { return };
    let dep = tempdir();
    git(dep.path(), &["init", "-q", "-b", "main"]);
    let commit = |dir: &Path| {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "c"]);
        git(dir, &["rev-parse", "HEAD"])
    };
    fs::write(dep.path().join("v"), "22").unwrap();
    commit(dep.path());
    let repo = tempdir();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    let text = flake(22, &[]).replace(
        "  outputs = _: {",
        &format!(
            "  inputs.dep = {{ url = \"git+file://{}\"; flake = false; }};\n  outputs = _: {{",
            dep.path().display()
        ),
    );
    fs::write(repo.path().join("flake.nix"), text).unwrap();
    fs::create_dir_all(repo.path().join("keys/me")).unwrap();
    fs::write(repo.path().join("keys/me/root.pub"), "").unwrap();
    let deployed = commit(repo.path());
    fs::write(dep.path().join("v"), "2222").unwrap();
    commit(dep.path());

    let bin = tempdir();
    let flakes = quiet_nix(&t, bin.path(), &nix);
    let params = AccessParams {
        nix: flakes.as_os_str(),
        git: "git".as_ref(),
        timeout: Duration::from_secs(600),
        max_memory_mib: 4096,
    };
    let why = access(
        &params,
        &FlakeRef::new(repo.path().to_str().unwrap()).unwrap(),
        "box",
        &DeployedCommit::parse(&deployed).unwrap(),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(
        why,
        "the deployed commit's lock file is not up to date with its flake.nix"
    );
    assert_eq!(
        git(repo.path(), &["status", "--porcelain"]),
        "",
        "nothing written"
    );

    // An input with uncommitted changes cannot be locked: nix only warns and succeeds.
    fs::write(dep.path().join("v"), "dirty").unwrap();
    let why = access(
        &params,
        &FlakeRef::new(repo.path().to_str().unwrap()).unwrap(),
        "box",
        &DeployedCommit::parse(&deployed).unwrap(),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(why, "the deployed commit does not lock all its inputs");
}

/// A shallow checkout is read as one; a `git` that cannot say refuses, with its reason.
#[tokio::test]
async fn whether_the_checkout_is_shallow_is_asked_of_git() {
    let Some(t) = tools(&["cat"]) else { return };
    let git =
        |answer: &str| format!("case \"$*\" in *is-shallow*) {answer}; exit ;; esac; {HAS_IT}");
    for (answer, shallow) in [("echo true", true), ("echo false", false)] {
        let f = fakes(&t, &git(answer), "@cat@ '@dir@/answer'");
        ask(&f, ID).await.unwrap();
        let argv = fs::read_to_string(f.dir.path().join("nix-argv")).unwrap();
        let deployed = argv.lines().find(|l| l.contains("rev=")).unwrap();
        assert_eq!(deployed.contains("shallow=1"), shallow, "{deployed}");
    }
    for answer in ["echo perhaps", "echo 'fatal: odd' >&2; exit 128"] {
        let f = fakes(&t, &git(answer), "@cat@ '@dir@/answer'");
        let why = ask(&f, ID).await.unwrap_err();
        assert!(why.contains("whether the checkout is shallow"), "{why}");
        assert!(!f.dir.path().join("nix-argv").exists(), "{why}");
    }
}
