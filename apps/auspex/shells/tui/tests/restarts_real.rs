//! The restart preview through the real backend, with fake `nix` and `ssh`: that the pieces are
//! wired to each other. Nothing real is run.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use auspex_core::effects::{ActionKind, ActionRequest, RequestId};
use auspex_domain::dryallow::dry_activate;
use auspex_domain::fleet::MachineClass;
use auspex_domain::observe::StorePath;
use auspex_effects::CancellationToken;
use auspex_tui::backend::{Backend, Real};

const SYSTEM: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-sol-26.11";
const CHECKS: &str = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-pre-switch-checks";

fn program(dir: &Path, name: &str, body: &str) -> std::ffi::OsString {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path.into_os_string()
}

#[tokio::test]
async fn the_real_backend_previews_with_the_programs_it_was_given() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    for (path, text) in [
        (
            format!("{SYSTEM}/dry-activate"),
            include_str!("../../../../../crates/auspex-domain/tests/fixtures/dry-activate/sops.sh"),
        ),
        (
            format!("{CHECKS}/bin/pre-switch-checks"),
            include_str!(
                "../../../../../crates/auspex-domain/tests/fixtures/dry-activate/pre-switch-checks.sh"
            ),
        ),
        (
            format!("{SYSTEM}/bin/switch-to-configuration"),
            &format!("export PRE_SWITCH_CHECK='{CHECKS}/bin/pre-switch-checks'\n"),
        ),
    ] {
        let at = root.join(path.trim_start_matches('/'));
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, text).unwrap();
    }
    let system = StorePath::new(SYSTEM).unwrap();
    let sops =
        include_str!("../../../../../crates/auspex-domain/tests/fixtures/dry-activate/sops.sh");
    for program in dry_activate(sops, &system).unwrap() {
        let at = root.join(program.trim_start_matches('/'));
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, "\u{7f}ELF").unwrap();
    }
    let fleet = dir.path().join("fleet");
    fs::create_dir(&fleet).unwrap();
    let nix = program(
        dir.path(),
        "nix",
        &format!("case $1 in\n  build) echo {SYSTEM} ;;\n  eval) echo x86_64-linux ;;\nesac"),
    );
    // The connect check finds a master; a script is read and answered.
    let ssh = program(
        dir.path(),
        "ssh",
        "case \" $* \" in *\" -O check \"*) exit 0 ;; esac\n\
         while IFS= read -r line; do\n  case $line in *dry-activate*) dry=1 ;; esac\ndone\n\
         if [ -n \"$dry\" ]; then\n\
         printf '\\nauspex_dry_run\\nwould activate the configuration...\\n'\nfi",
    );
    let backend = Backend::Real(Box::new(
        Real::for_actions(nix, None)
            .with_preview(ssh, &dir.path().join("c"), root)
            .unwrap(),
    ));
    let op = ActionRequest {
        rollback: None,
        wait_seconds: 0,
        poll_seconds: 0,
        id: RequestId(1),
        kind: ActionKind::Preview,
        machine: "sol".to_owned(),
        class: MachineClass::Nixos,
        system: Some(auspex_effects::clan::current_system()),
        flake: fleet.to_str().unwrap().to_owned(),
        build_host: None,
        target: Some("root@sol.example".to_owned()),
        log: None,
        preview: Some(StorePath::new(SYSTEM).unwrap()),
    };
    let answer = backend
        .dry_run(
            &op,
            &AtomicBool::new(false),
            &CancellationToken::new(),
            &|_, _| {},
        )
        .await
        .unwrap();
    assert_eq!(
        answer,
        Ok(vec!["would activate the configuration...".to_owned()])
    );
}
