//! The option diff's adapter: a fake `nix` and `git` for what they are asked and how they can
//! fail, and one run of the real ones over a tiny flake. No network and no real fleet.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use auspex_domain::access::{Login, OPTIONS, State, compare, view_lines};
use auspex_domain::behind::DeployedCommit;
use auspex_effects::access::{AccessAnswer, AccessParams, access};
use auspex_effects::nix::FlakeRef;
use auspex_effects::{CancellationToken, Cancelled};
use common::{PATIENT, Tools, find_on_path, still_alive_after_wait, tempdir, tools, wait_for_pids};

const ID: &str = "0123456789abcdef0123456789abcdef01234567";

/// Every option absent.
fn nothing() -> String {
    let entries: Vec<String> = OPTIONS
        .iter()
        .map(|(n, _)| format!("\"{n}\":{{\"absent\":true}}"))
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
        &format!("printf '%s\\n' \"$@\" >> '@dir@/nix-argv'\n{nix_body}"),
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

const HAS_IT: &str = "echo 0123456789abcdef0123456789abcdef01234567";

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
    for flag in ["--offline", "--no-write-lock-file", "--json"] {
        assert_eq!(argv.lines().filter(|l| *l == flag).count(), 2, "{flag}");
    }
    let git = fs::read_to_string(f.dir.path().join("git-argv")).unwrap();
    assert_eq!(git.lines().count(), 1, "{git}");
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
fn flake(ssh_port: u16) -> String {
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
            keys = [ "ssh-ed25519 AAAA me" "{SECRET}" ];
            keyFiles = [ (throw "a key file must not be read") ];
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
    git(repo.path(), &["init", "-q", "-b", "main"]);
    fs::write(repo.path().join("flake.nix"), flake(22)).unwrap();
    git(repo.path(), &["add", "flake.nix"]);
    git(repo.path(), &["commit", "-q", "-m", "deployed"]);
    let deployed = git(repo.path(), &["rev-parse", "HEAD"]);
    fs::write(repo.path().join("flake.nix"), flake(2222)).unwrap();
    git(repo.path(), &["commit", "-q", "-am", "pending"]);

    let params = AccessParams {
        nix: "nix".as_ref(),
        git: "git".as_ref(),
        timeout: Duration::from_secs(600),
    };
    let (old, new) = access(
        &params,
        &FlakeRef::new(repo.path().to_str().unwrap()).unwrap(),
        "box",
        &DeployedCommit::parse(&deployed).unwrap(),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    let diff = compare(
        &old,
        &new,
        Login {
            user: "root",
            port: 22,
        },
    );
    assert_eq!(diff.unreadable, ["services.tailscale.enable"], "{diff:?}");
    assert_eq!(diff.lockouts, ["ssh ports 22 → 2222"], "{diff:?}");
    let everything = format!("{old:?} {new:?} {:?}", view_lines(State::Compared(&diff)));
    assert!(!everything.contains(SECRET), "{everything}");
    assert!(
        everything.contains("unrecognised key entry"),
        "{everything}"
    );
}
