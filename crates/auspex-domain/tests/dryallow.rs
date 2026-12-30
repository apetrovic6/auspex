//! The allow list against the text nixpkgs 26.11, clan's secret modules and sops-nix generate.
//! The files under `fixtures/dry-activate` are what `system.dryActivationScript` evaluates to for
//! each, with the header `writeShellApplication` adds.

use auspex_domain::dryallow::{dry_activate, pre_switch, pre_switch_path};
use auspex_domain::observe::StorePath;

const PLAIN: &str = include_str!("fixtures/dry-activate/plain.sh");
const PASSWORD_STORE: &str = include_str!("fixtures/dry-activate/password-store.sh");
const AGE: &str = include_str!("fixtures/dry-activate/age.sh");
const SOPS: &str = include_str!("fixtures/dry-activate/sops.sh");
const SOPS_ENV: &str = include_str!("fixtures/dry-activate/sops-env.sh");
const UNKNOWN: &str = include_str!("fixtures/dry-activate/unknown.sh");
const CHECKS: &str = include_str!("fixtures/dry-activate/pre-switch-checks.sh");
const CHECKS_CHANNEL: &str = include_str!("fixtures/dry-activate/pre-switch-checks-no-channel.sh");

fn system() -> StorePath {
    StorePath::new("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-sol-26.11").unwrap()
}

fn judge(text: &str) -> Result<(), String> {
    dry_activate(text, &system()).map(|_| ())
}

#[test]
fn plain_nixos_and_sops_nix_are_let_through() {
    for text in [PLAIN, SOPS, SOPS_ENV] {
        assert_eq!(judge(text), Ok(()));
    }
}

#[test]
fn clans_password_store_and_age_installers_are_refused_by_name() {
    for text in [PASSWORD_STORE, AGE] {
        let why = judge(text).unwrap_err();
        assert!(why.contains("'setupUserSecrets'"), "{why}");
        // And the one for the services' secrets alone, without the users' one before it.
        let start = text
            .find("#### Activation script snippet setupUserSecrets:")
            .unwrap();
        let end = text[start..].find("\nfi\n").unwrap() + start + 4;
        let why = judge(&format!("{}{}", &text[..start], &text[end..])).unwrap_err();
        assert!(why.contains("'setupSecrets'"), "{why}");
    }
}

#[test]
fn an_unknown_snippet_is_refused() {
    let why = judge(UNKNOWN).unwrap_err();
    assert!(why.contains("'wipe'"), "{why}");
}

#[test]
fn a_known_heading_with_other_content_is_refused() {
    for (from, to, name) in [
        (
            "install -m 0755 -d /home\n",
            "install -m 0755 -d /home\nrm -rf /x\n",
            "users",
        ),
        ("-update-users-groups.pl ", "-other.pl ", "users"),
        (
            "-sops-install-secrets-0.0.1/bin/",
            "-sops-install-secretsx/bin/",
            "setupSecretsForUsers",
        ),
        (
            "  export PATH=''\n",
            "  export PATH=''\n  touch /x\n",
            "setupSecretsForUsers",
        ),
        (
            "  export PATH=''\n",
            "  export NIXOS_ACTION='switch'\n",
            "setupSecretsForUsers",
        ),
        (
            "  export PATH=''\n",
            "  export PATH=''; touch /x; ''\n",
            "setupSecretsForUsers",
        ),
    ] {
        assert!(SOPS.contains(from), "{from}");
        let why = judge(&SOPS.replacen(from, to, 1)).unwrap_err();
        assert!(why.contains(&format!("'{name}'")), "{from}: {why}");
    }
}

#[test]
fn text_that_does_not_read_is_refused() {
    let outside = format!("{PLAIN}\ntouch /x\n");
    let above = PLAIN.replacen("umask 0022\n", "umask 0022\ntouch /x\n", 1);
    let other = PLAIN.replace("nixos-system-sol", "nixos-system-luna");
    let cut = PLAIN.split("if (( _localstatus").next().unwrap().to_owned();
    for text in [outside, above, other, cut, String::new()] {
        let why = judge(&text).unwrap_err();
        assert!(why.contains("not in a form"), "{why}: {text}");
    }
}

#[test]
fn only_nixpkgs_two_pre_switch_checks_are_let_through() {
    assert_eq!(pre_switch(CHECKS), Ok(()));
    assert_eq!(pre_switch(CHECKS_CHANNEL), Ok(()));
    let mine = CHECKS.replace("switchInhibitors", "mine");
    assert!(pre_switch(&mine).unwrap_err().contains("'mine'"));
    let changed = CHECKS.replacen("    exit\n", "    ;;\n", 1);
    assert!(
        pre_switch(&changed)
            .unwrap_err()
            .contains("'switchInhibitors'")
    );
    let longer = CHECKS_CHANNEL.replacen("\ntrue\n", "\ntrue\ntouch /x\n", 1);
    assert!(
        pre_switch(&longer)
            .unwrap_err()
            .contains("'no-nix-channel'")
    );
    assert!(pre_switch(&format!("{CHECKS}touch /x\n")).is_err());
}

#[test]
fn both_switch_scripts_name_their_checks() {
    let path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-pre-switch-checks";
    let rust = format!("#!/bin/sh\nexport PRE_SWITCH_CHECK='{path}/bin/pre-switch-checks'\n");
    let perl = format!(
        "    chomp(my $pre_switch_checks = <<'EOFCHECKS');\n{path}/bin/pre-switch-checks\nEOFCHECKS\n"
    );
    for switch in [rust, perl] {
        assert_eq!(pre_switch_path(&switch).unwrap().as_str(), path);
    }
    assert_eq!(pre_switch_path("#!/bin/sh\n"), None);
}

/// The names are all the text says of these; the caller reads them.
#[test]
fn the_installer_programs_are_named_for_the_caller() {
    for text in [SOPS, SOPS_ENV] {
        let programs = dry_activate(text, &system()).unwrap();
        assert_ne!(programs, Vec::<String>::new());
        assert!(
            programs
                .iter()
                .all(|p| p.ends_with("/bin/sops-install-secrets")),
            "{programs:?}"
        );
    }
    assert_eq!(dry_activate(PLAIN, &system()), Ok(Vec::new()));
}

#[test]
fn what_nix_cannot_make_and_what_changes_the_run_is_refused() {
    for (text, from, to) in [
        (SOPS_ENV, "export GNUPGHOME=", "export LD_PRELOAD="),
        (
            SOPS,
            "/nix/store/h5806ip00421n3581f016d7pydvfcdfr-sops",
            "/nix/store/H5806ip00421n3581f016d7pydvfcdfr-sops",
        ),
        (
            SOPS,
            "-sops-install-secrets-0.0.1/bin",
            "-sops-install-secrets-0$(reboot)/bin",
        ),
    ] {
        assert!(text.contains(from), "{from}");
        let why = judge(&text.replace(from, to)).unwrap_err();
        assert!(why.contains("does not know it"), "{to}: {why}");
    }
}

/// A check that begins as nixpkgs' does, leaves its own subshell and goes on: what follows
/// runs in a dry run.
#[test]
fn a_check_that_closes_its_own_subshell_is_refused() {
    for way in [
        "    ;;\nesac\n); reboot; (\n",
        "    ;;\nesac\n  ) >&2\nreboot\n(\n",
    ] {
        let changed = CHECKS.replacen("    ;;\nesac\n", way, 1);
        assert_ne!(changed, CHECKS);
        let why = pre_switch(&changed).unwrap_err();
        assert!(why.contains("'switchInhibitors'"), "{why}");
    }
}
