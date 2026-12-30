//! The rollback script, run by real shells over a fake root, and how its words are read.

#![cfg(unix)]

#[path = "support/fake_root.rs"]
mod fake_root;

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use auspex_domain::observe::StorePath;
use auspex_domain::rollback::{
    Chosen, Layout, Mark, Refusal, parse_mark, parse_state, rollback_script, state_script,
};
use fake_root::{FakeRoot, NOW, OLD, shells};

fn fresh(case: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("rollback-{case}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `script` as ssh would: on the stdin of `<shell> -s`.
fn run(shell: &[PathBuf], script: &str) -> (i32, String, String) {
    let mut child = Command::new(&shell[0])
        .args(&shell[1..])
        .arg("-s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn marks(stdout: &str) -> Vec<Mark> {
    stdout.lines().filter_map(parse_mark).collect()
}

/// Takes the switch's lock the way a switch does, until the child is killed.
fn hold_lock(root: &FakeRoot) -> std::process::Child {
    let bin = root.root.join("bin");
    let mut child = Command::new(bin.join("flock"))
        .arg(root.switch_lock())
        .arg(bin.join("sleep"))
        .args(["60"])
        .spawn()
        .unwrap();
    while !root.locked() {
        assert!(child.try_wait().unwrap().is_none(), "the holder ended");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    child
}

/// Runs one case under every shell, each on a root of its own.
fn each_shell(case: &str, body: impl Fn(&str, &[PathBuf], &FakeRoot)) {
    for (name, shell) in shells() {
        let Some(root) = FakeRoot::new(&fresh(&format!("{case}-{name}"))) else {
            return;
        };
        body(name, &shell, &root);
    }
}

#[test]
fn it_sets_the_profile_then_switches_as_nixos_rebuild_does() {
    each_shell("happy", |name, shell, root| {
        let script = rollback_script(&root.layout(), &FakeRoot::chosen());
        let (code, out, err) = run(shell, &script);
        assert_eq!(code, 0, "{name}: {out}{err}");
        assert_eq!(
            marks(&out),
            [Mark::Start, Mark::Switching, Mark::Switched(0)],
            "{name}: {out}{err}"
        );
        assert_eq!(root.profile(), "system-57-link", "{name}");
        assert_eq!(root.current(), OLD, "{name}");
        let log = root.log();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "nix-env -p {}/system --switch-generation 57",
                root.profiles().display()
            ),
            "{name}"
        );
        assert_eq!(
            lines[1],
            format!(
                "systemd-run -E LOCALE_ARCHIVE -E NIXOS_INSTALL_BOOTLOADER -E NIXOS_NO_CHECK \
                 --collect --no-ask-password --wait --quiet --same-dir --service-type=exec \
                 --unit=nixos-rebuild-switch-to-configuration /bin/sh {at}/run/auspex-rollback.sh \
                 {OLD} {at}{OLD}/bin/switch-to-configuration {at}/run/auspex-rollback.result",
                at = root.root.display()
            ),
            "{name}"
        );
        assert_eq!(lines[2], "switch switch bootloader=0", "{name}");
        // The switch's own words come by the journal.
        assert!(err.is_empty(), "{name}: {err}");
        assert!(
            out.contains("activating the configuration..."),
            "{name}: {out}"
        );
        assert!(!root.locked(), "{name}");
    });
}

#[test]
#[expect(clippy::too_many_lines, reason = "one table of cases")]
fn every_refusal_changes_nothing() {
    type Arrange = fn(&FakeRoot) -> Chosen;
    let cases: [(&str, Refusal, Arrange); 22] = [
        ("not-root", Refusal::NotRoot, |r| {
            r.set("uid", "1000\n");
            FakeRoot::chosen()
        }),
        ("no-systemd", Refusal::NoSystemd, |r| {
            fs::remove_dir(r.root.join("run/systemd/system")).unwrap();
            FakeRoot::chosen()
        }),
        ("no-lock", Refusal::NoLock, |r| {
            fs::create_dir(r.switch_lock()).unwrap();
            FakeRoot::chosen()
        }),
        ("no-units", Refusal::NoUnits, |r| {
            r.set("systemctl_fails", "");
            FakeRoot::chosen()
        }),
        ("busy-active", Refusal::Busy, |r| {
            r.unit("nixos-rebuild-switch-to-configuration.service", "active");
            FakeRoot::chosen()
        }),
        ("busy-activating", Refusal::Busy, |r| {
            r.unit(
                "nixos-rebuild-switch-to-configuration.service",
                "activating",
            );
            FakeRoot::chosen()
        }),
        ("busy-deactivating", Refusal::Busy, |r| {
            r.unit(
                "nixos-rebuild-switch-to-configuration.service",
                "deactivating",
            );
            FakeRoot::chosen()
        }),
        ("busy-clan-switch", Refusal::Busy, |r| {
            r.unit("clan-switch-luna-0a1b2c3d.service", "active");
            FakeRoot::chosen()
        }),
        ("busy-clan-boot", Refusal::Busy, |r| {
            r.unit("clan-boot-luna-0a1b2c3d.service", "activating");
            FakeRoot::chosen()
        }),
        ("gone", Refusal::Gone, |_| Chosen {
            number: 12,
            ..FakeRoot::chosen()
        }),
        ("moved", Refusal::Moved, |_| Chosen {
            number: 58,
            ..FakeRoot::chosen()
        }),
        ("missing", Refusal::Missing, |r| {
            fs::remove_dir_all(format!("{}{OLD}", r.root.display())).unwrap();
            FakeRoot::chosen()
        }),
        ("no-version", Refusal::Missing, |r| {
            fs::remove_file(format!("{}{OLD}/nixos-version", r.root.display())).unwrap();
            FakeRoot::chosen()
        }),
        ("profile-number", Refusal::Profile, |_| Chosen {
            profile: 57,
            ..FakeRoot::chosen()
        }),
        ("profile-path", Refusal::Profile, |_| Chosen {
            profile_store: StorePath::new(OLD).unwrap(),
            ..FakeRoot::chosen()
        }),
        ("changed", Refusal::Changed, |_| Chosen {
            shown: StorePath::new(OLD).unwrap(),
            ..FakeRoot::chosen()
        }),
        ("inhibited", Refusal::Inhibited, |r| {
            r.set("inhibited", "");
            FakeRoot::chosen()
        }),
        // A unit that is over is not a switch under way.
        ("failed-unit-then-root", Refusal::NotRoot, |r| {
            r.unit("clan-switch-luna-0a1b2c3d.service", "failed");
            r.set("uid", "1000\n");
            FakeRoot::chosen()
        }),
        ("another-unit-then-root", Refusal::NotRoot, |r| {
            r.unit("nginx.service", "activating");
            r.set("uid", "1000\n");
            FakeRoot::chosen()
        }),
        ("gone-2", Refusal::Gone, |_| Chosen {
            number: 1,
            ..FakeRoot::chosen()
        }),
        ("inhibited-2", Refusal::Inhibited, |r| {
            r.set("inhibited", "");
            FakeRoot::chosen()
        }),
        ("busy-reloading", Refusal::Busy, |r| {
            r.unit("nixos-rebuild-switch-to-configuration.service", "reloading");
            FakeRoot::chosen()
        }),
    ];
    for (case, want, arrange) in cases {
        each_shell(case, |name, shell, root| {
            let chosen = arrange(root);
            let (code, out, err) = run(shell, &rollback_script(&root.layout(), &chosen));
            assert_eq!(code, 3, "{case} {name}: {out}{err}");
            assert_eq!(
                marks(&out),
                [Mark::Start, Mark::Refused(want)],
                "{case} {name}: {out}{err}"
            );
            root.untouched();
        });
    }
}

#[test]
fn a_held_switch_lock_refuses() {
    each_shell("held", |name, shell, root| {
        let mut holder = hold_lock(root);
        let (_, out, err) = run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
        assert_eq!(
            marks(&out),
            [Mark::Start, Mark::Refused(Refusal::Busy)],
            "{name}: {out}{err}"
        );
        root.untouched();
        let (_, out, _) = run(shell, &state_script(&root.layout()));
        assert!(parse_state(&out).unwrap().switching, "{name}: {out}");
        holder.kill().unwrap();
        holder.wait().unwrap();
    });
}

/// The lock is held from before the checks until `nix-env` is done: nobody else gets a switch
/// in between.
#[test]
fn the_lock_is_held_over_the_profile_change() {
    each_shell("held-over", |name, shell, root| {
        root.set("nixenv_probes_lock", "");
        run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
        assert!(root.log().contains("lock held"), "{name}: {}", root.log());
        assert_eq!(root.current(), OLD, "{name}: the switch got the lock");
    });
}

/// The same system as runs, to put the profile back after a switch that failed.
#[test]
fn a_profile_left_ahead_can_be_put_back() {
    each_shell("put-back", |name, shell, root| {
        fs::remove_file(root.profiles().join("system")).unwrap();
        symlink("system-57-link", root.profiles().join("system")).unwrap();
        let chosen = Chosen {
            number: 58,
            store: StorePath::new(NOW).unwrap(),
            shown: StorePath::new(NOW).unwrap(),
            profile: 57,
            profile_store: StorePath::new(OLD).unwrap(),
        };
        let (_, out, err) = run(shell, &rollback_script(&root.layout(), &chosen));
        assert_eq!(
            marks(&out).last(),
            Some(&Mark::Switched(0)),
            "{name}: {out}{err}"
        );
        assert_eq!(root.profile(), "system-58-link", "{name}");
    });
}

#[test]
fn a_unit_that_cannot_be_started_is_not_a_failed_switch() {
    each_shell("not-run", |name, shell, root| {
        root.set("run_refused", "");
        // What an earlier run left is not this one's answer.
        fs::write(
            root.root.join("run/auspex-rollback.result"),
            format!("{OLD} 0\n"),
        )
        .unwrap();
        let (_, out, err) = run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
        assert_eq!(
            marks(&out).last(),
            Some(&Mark::NotRun(1)),
            "{name}: {out}{err}"
        );
        assert!(err.contains("already loaded"), "{name}: {err}");
        assert_eq!(root.current(), NOW, "{name}");
    });
}

#[test]
fn every_refusal_says_that_nothing_was_changed() {
    for why in [
        Refusal::NotRoot,
        Refusal::NoSystemd,
        Refusal::NoLock,
        Refusal::NoUnits,
        Refusal::NoFlock,
        Refusal::Profile,
        Refusal::Inhibited,
        Refusal::Busy,
        Refusal::Gone,
        Refusal::Moved,
        Refusal::Missing,
        Refusal::Changed,
    ] {
        let words = why.words(57);
        assert!(words.ends_with("; nothing was changed"), "{words}");
    }
}

#[test]
fn a_profile_that_cannot_be_set_is_not_switched() {
    each_shell("profile", |name, shell, root| {
        root.set("nixenv_fails", "");
        let (_, out, err) = run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
        assert_eq!(marks(&out), [Mark::Start, Mark::ProfileFailed], "{name}");
        assert!(err.contains("no such generation"), "{name}: {err}");
        assert_eq!(root.current(), NOW, "{name}");
        assert!(!root.log().contains("switch switch"), "{name}");
        assert!(!root.locked(), "{name}");
        assert_eq!(root.boot(), NOW, "{name}");
    });
}

#[test]
fn a_failed_switch_says_its_status_and_undoes_nothing() {
    each_shell("failed", |name, shell, root| {
        root.set("status", "4\n");
        let (_, out, _) = run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
        assert_eq!(
            marks(&out).last(),
            Some(&Mark::Switched(4)),
            "{name}: {out}"
        );
        assert_eq!(root.profile(), "system-57-link", "{name}");
    });
}

/// The connection breaks while the switch runs: nobody reads the output any more, and the
/// shell is sent the hangup a terminal would.
#[test]
fn a_cut_connection_does_not_stop_the_switch() {
    each_shell("cut", |name, shell, root| {
        root.set("slow", "");
        let mut child = Command::new(&shell[0])
            .args(&shell[1..])
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let script = rollback_script(&root.layout(), &FakeRoot::chosen());
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while parse_mark(line.trim_end()) != Some(Mark::Switching) {
            line.clear();
            assert_ne!(out.read_line(&mut line).unwrap(), 0, "{name}: ended early");
        }
        drop(out);
        drop(child.stderr.take());
        let hup = Command::new(&shell[0])
            .args(&shell[1..])
            .args(["-c", "kill -HUP \"$1\"", "sh"])
            .arg(child.id().to_string())
            .status()
            .unwrap();
        assert!(hup.success());
        fs::remove_file(root.root.join("state/slow")).unwrap();
        child.wait().unwrap();
        assert_eq!(root.current(), OLD, "{name}");
        assert!(root.log().ends_with("done\n"), "{name}: {}", root.log());
        assert!(!root.locked(), "{name}");
    });
}

/// A script that arrived only in part runs nothing.
#[test]
fn a_torn_script_runs_nothing() {
    each_shell("torn", |name, shell, root| {
        let script = rollback_script(&root.layout(), &FakeRoot::chosen());
        let whole = script.trim_end();
        for end in [
            whole.find("nix-env").unwrap() + 120,
            whole.find("say switching").unwrap(),
            whole.len() - 1,
        ] {
            run(shell, &whole[..end]);
            root.untouched();
            assert!(!root.locked(), "{name} cut at {end}");
        }
    });
}

/// Two operators confirmed on what both saw. The first switches; the second finds the machine
/// is not what it was shown, whether it starts during the switch or after it.
#[test]
fn the_second_of_two_operators_changes_nothing() {
    each_shell("two", |name, shell, root| {
        root.generation(
            56,
            "/nix/store/0123456789abcdfghijklmnpqrsvwxy3-nixos-system-older",
        );
        let first = rollback_script(&root.layout(), &FakeRoot::chosen());
        let second = rollback_script(
            &root.layout(),
            &Chosen {
                number: 56,
                store: StorePath::new(
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxy3-nixos-system-older",
                )
                .unwrap(),
                shown: StorePath::new(NOW).unwrap(),
                profile: 58,
                profile_store: StorePath::new(NOW).unwrap(),
            },
        );
        root.set("slow", "");
        let mut one = Command::new(&shell[0])
            .args(&shell[1..])
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        one.stdin
            .take()
            .unwrap()
            .write_all(first.as_bytes())
            .unwrap();
        let mut out = BufReader::new(one.stdout.take().unwrap());
        let mut line = String::new();
        while parse_mark(line.trim_end()) != Some(Mark::Switching) {
            line.clear();
            assert_ne!(out.read_line(&mut line).unwrap(), 0, "{name}: ended early");
        }
        // Until the unit runs, the second is refused for the profile already, not as busy.
        while !root.log().contains("switch switch") {
            assert!(one.try_wait().unwrap().is_none(), "{name}: ended early");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (_, during, _) = run(shell, &second);
        assert_eq!(
            marks(&during).last(),
            Some(&Mark::Refused(Refusal::Busy)),
            "{name}: {during}"
        );
        fs::remove_file(root.root.join("state/slow")).unwrap();
        std::io::copy(&mut out, &mut std::io::sink()).unwrap();
        one.wait().unwrap();
        let (_, after, _) = run(shell, &second);
        assert_eq!(
            marks(&after).last(),
            Some(&Mark::Refused(Refusal::Profile)),
            "{name}: {after}"
        );
        assert_eq!(root.profile(), "system-57-link", "{name}");
    });
}

/// clan sets the profile, then runs its switch in units of its own.
#[test]
fn a_switch_by_clan_is_seen_at_every_step() {
    each_shell("clan", |name, shell, root| {
        let script = rollback_script(&root.layout(), &FakeRoot::chosen());
        root.generation(
            59,
            "/nix/store/0123456789abcdfghijklmnpqrsvwxy4-nixos-system-clan",
        );
        // The profile first: nothing runs yet.
        fs::remove_file(root.profiles().join("system")).unwrap();
        symlink("system-59-link", root.profiles().join("system")).unwrap();
        let (_, out, _) = run(shell, &script);
        assert_eq!(
            marks(&out).last(),
            Some(&Mark::Refused(Refusal::Profile)),
            "{name}: {out}"
        );
        // Then its unit, whatever the dialog is told of the profile.
        root.unit("clan-switch-luna-5e6f.service", "active");
        let (_, out, _) = run(shell, &script);
        assert_eq!(
            marks(&out).last(),
            Some(&Mark::Refused(Refusal::Busy)),
            "{name}: {out}"
        );
        assert_eq!(root.profile(), "system-59-link", "{name}");
        assert_eq!(root.log(), "", "{name}");
    });
}

/// Nobody reads the switch's output any more: the fake switch, like the real one, dies if it
/// writes to a closed stderr, so it must not be given the ssh's.
#[test]
fn the_switch_is_not_given_the_connections_pipe() {
    each_shell("pipe", |name, shell, root| {
        run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
        assert!(!root.log().contains("--pipe"), "{name}: {}", root.log());
    });
}

#[test]
fn the_state_script_reads_what_runs() {
    each_shell("state", |name, shell, root| {
        let (_, out, err) = run(shell, &state_script(&root.layout()));
        let state = parse_state(&out).unwrap_or_else(|| panic!("{name}: {out}{err}"));
        assert_eq!(state.current.as_ref().map(StorePath::as_str), Some(NOW));
        assert_eq!(state.profile, Some(58));
        assert!(!state.switching, "{name}: {out}");
        assert_eq!(state.result, None, "{name}");
        for unit in [
            "nixos-rebuild-switch-to-configuration.service",
            "clan-switch-luna-1.service",
            "clan-boot-luna-1.service",
        ] {
            for is in ["active", "activating", "deactivating", "reloading"] {
                root.unit(unit, is);
                let (_, out, _) = run(shell, &state_script(&root.layout()));
                assert!(parse_state(&out).unwrap().switching, "{name} {unit} {is}");
            }
            // `--collect` leaves no unit behind.
            fs::remove_file(root.root.join("state/units").join(unit)).unwrap();
        }
        root.set("systemctl_fails", "");
        let (_, out, _) = run(shell, &state_script(&root.layout()));
        assert!(parse_state(&out).unwrap().switching, "{name}: not known");
        fs::remove_file(root.root.join("state/systemctl_fails")).unwrap();
        run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
        let (_, out, _) = run(shell, &state_script(&root.layout()));
        let state = parse_state(&out).unwrap();
        assert_eq!(
            state.result,
            Some((StorePath::new(OLD).unwrap(), 0)),
            "{name}: {out}"
        );
        // Cut anywhere, it is no answer.
        let whole = out.trim_end();
        assert_eq!(parse_state(&whole[..whole.len() - 1]), None);
    });
}

#[test]
fn the_products_script_names_the_real_machine() {
    let script = rollback_script(&Layout::product(), &FakeRoot::chosen());
    assert!(script.starts_with("{\ntrap '' HUP PIPE\n"), "{script}");
    assert!(script.ends_with("\n}\n"), "{script}");
    for want in [
        "\nPATH=\"/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:$PATH\"\n",
        "\nprofiles='/nix/var/nix/profiles'\nrun='/run'\nroot=''\nnumber=57\n",
        &format!("\nwant='{OLD}'\nshown='{NOW}'\npnumber=58\npstore='{NOW}'\n"),
    ] {
        assert!(script.contains(want), "{want:?} not in {script}");
    }
    assert!(!script.contains("sudo"));
}

#[test]
fn only_a_whole_marker_line_is_a_marker() {
    for (line, want) in [
        ("auspex_rollback=start", Some(Mark::Start)),
        ("auspex_rollback=switched 1", Some(Mark::Switched(1))),
        ("auspex_rollback=switched x", None),
        ("auspex_rollback=not-run 1", Some(Mark::NotRun(1))),
        ("auspex_rollback=nonsense", None),
        ("activating auspex_rollback=start", None),
    ] {
        assert_eq!(parse_mark(line), want, "{line}");
    }
}

/// Root's own `NIXOS_NO_CHECK` must not reach the check: an old `switch-to-configuration` then
/// goes on to activate, and the check is skipped.
#[test]
fn the_check_is_run_with_no_way_to_skip_it() {
    each_shell("no-check", |name, shell, root| {
        root.set("inhibited", "");
        let mut child = Command::new(&shell[0])
            .args(&shell[1..])
            .arg("-s")
            .env("NIXOS_NO_CHECK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let script = rollback_script(&root.layout(), &FakeRoot::chosen());
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            marks(&String::from_utf8_lossy(&out.stdout)).last(),
            Some(&Mark::Refused(Refusal::Inhibited)),
            "{name}"
        );
        root.untouched();
    });
}

/// The check takes the switch's lock itself, so ours is let go around it: what arrives then is
/// seen by looking again.
#[test]
fn what_arrives_during_the_check_is_seen() {
    for (case, arrives, want) in [
        (
            "profile",
            "ln -sfn system-57-link '@at@/profiles/system'",
            Refusal::Profile,
        ),
        (
            "unit",
            "echo active > '@at@/state/units/clan-switch-luna-1.service'",
            Refusal::Busy,
        ),
    ] {
        each_shell(&format!("during-{case}"), |name, shell, root| {
            root.set(
                "during_check",
                &arrives.replace("@at@", &root.root.display().to_string()),
            );
            let (_, out, err) = run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
            assert_eq!(
                marks(&out),
                [Mark::Start, Mark::Refused(want)],
                "{case} {name}: {out}{err}"
            );
            assert_eq!(root.log(), "", "{case} {name}: nothing was run");
            assert_eq!(root.current(), NOW, "{case} {name}");
        });
    }
}

#[test]
fn a_machine_with_no_flock_is_told_so() {
    each_shell("no-flock", |name, shell, root| {
        fs::remove_file(root.root.join("bin/flock")).unwrap();
        let (_, out, err) = run(shell, &rollback_script(&root.layout(), &FakeRoot::chosen()));
        assert_eq!(
            marks(&out),
            [Mark::Start, Mark::Refused(Refusal::NoFlock)],
            "{name}: {out}{err}"
        );
    });
}
