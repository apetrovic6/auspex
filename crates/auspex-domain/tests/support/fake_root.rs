//! A machine for the rollback script, in a temporary directory: a system profile with two
//! generations, `current-system`, the store paths' `switch-to-configuration`, and a `PATH` of
//! its own holding only fake `id`, `nix-env`, `systemctl`, `systemd-run` and `journalctl` and
//! the few real tools the script needs.
//!
//! The fakes are as hard on the script as the real ones: `systemctl` answers per unit name; a
//! `switch-to-configuration` takes the real one's flock, runs the pre-switch checks first, writes
//! the boot loader (`state/boot`, the system that boots) and **dies on a write to a closed
//! stderr**, as the program's `eprintln!` does. **The script's `PATH` is that directory alone**, so nothing of this
//! computer's can be reached. Shared by the tests of three crates, by path.

#![allow(dead_code, reason = "each test file uses a different subset")]

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use auspex_domain::observe::StorePath;
use auspex_domain::rollback::{Chosen, Layout};

pub const OLD: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxy1-nixos-system-old";
pub const NOW: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxy2-nixos-system-now";

pub struct FakeRoot {
    pub root: PathBuf,
    sh: PathBuf,
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Every shell the script has to run under, as `(name, argv)`. Inside a Nix build a missing one
/// fails the test; outside it is skipped, and said.
pub fn shells() -> Vec<(&'static str, Vec<PathBuf>)> {
    let mut found = Vec::new();
    for (name, program, applet) in [
        ("sh", "sh", None),
        ("dash", "dash", None),
        ("bash", "bash", None),
        ("busybox", "busybox", Some("sh")),
    ] {
        if let Some(path) = on_path(program) {
            let mut argv = vec![path];
            argv.extend(applet.map(PathBuf::from));
            found.push((name, argv));
        } else {
            assert!(
                std::env::var_os("NIX_BUILD_TOP").is_none(),
                "{program} is not on PATH inside the Nix build"
            );
            eprintln!("SKIPPED under {name}: not on PATH");
        }
    }
    found
}

fn write_script(path: &Path, sh: &Path, body: &str) {
    // Written by another process: see `Tools::script` in the effects' tests (ETXTBSY).
    let source = path.with_extension("src");
    fs::write(&source, format!("#!{}\n{body}\n", sh.display())).unwrap();
    let status = std::process::Command::new(sh)
        .arg("-c")
        .arg("cat \"$1\" > \"$2\"")
        .arg("sh")
        .arg(&source)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl FakeRoot {
    /// Generation 57 is [`OLD`], 58 is [`NOW`] and current. `None` when this computer has no
    /// `sh` or the tools.
    pub fn new(dir: &Path) -> Option<Self> {
        let sh = on_path("sh")?;
        let root = dir.to_path_buf();
        for d in ["profiles", "run/systemd/system", "bin", "state"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let fake = Self { root, sh };
        for d in ["run/nixos", "state/units"] {
            fs::create_dir_all(fake.root.join(d)).unwrap();
        }
        for tool in [
            "readlink", "mkdir", "rm", "ln", "cat", "sleep", "true", "flock",
        ] {
            let Some(path) = on_path(tool) else {
                assert!(
                    std::env::var_os("NIX_BUILD_TOP").is_none(),
                    "{tool} is not on PATH inside the Nix build"
                );
                eprintln!("SKIPPED: {tool} is not on PATH");
                return None;
            };
            symlink(path, fake.bin().join(tool)).unwrap();
        }
        let at = fake.root.display().to_string();
        fake.tool("id", &format!("cat '{at}/state/uid'"));
        fake.tool(
            "nix-env",
            &format!(
                "printf 'nix-env %s\\n' \"$*\" >> '{at}/state/log'\n\
                 [ -f '{at}/state/nixenv_fails' ] && {{ echo 'error: no such generation' >&2; exit 1; }}\n\
                 if [ -f '{at}/state/nixenv_probes_lock' ]; then\n\
                 flock -n '{at}/run/nixos/switch-to-configuration.lock' true || echo 'lock held' >> '{at}/state/log'; fi\n\
                 ln -sfn \"system-$4-link\" \"$2\""
            ),
        );
        // `is-active NAME` and `list-units … PATTERN…`, over one file per unit holding its state.
        fake.tool(
            "systemctl",
            &format!(
                "[ -f '{at}/state/systemctl_fails' ] && exit 1\n\
                 cmd= states= pats=\n\
                 set -f\n\
                 for a in \"$@\"; do case $a in\n\
                 list-units|is-active) cmd=$a ;; --state=*) states=${{a#--state=}} ;; -*) ;;\n\
                 *) pats=\"$pats $a\" ;; esac; done\n\
                 set +f\n\
                 for f in '{at}'/state/units/*; do\n\
                 [ -f \"$f\" ] || continue\n\
                 name=${{f##*/}}; read -r st < \"$f\"\n\
                 set -f\n\
                 for p in $pats; do case $name in $p)\n\
                 if [ \"$cmd\" = is-active ]; then echo \"$st\"; else\n\
                 case \",$states,\" in *\",$st,\"*) echo \"$name loaded $st running\" ;; esac; fi ;;\n\
                 esac; done\n\
                 set +f\n\
                 done\n\
                 exit 0"
            ),
        );
        // With `--pipe` the unit writes to the caller's own stderr; without, to the journal.
        fake.tool(
            "systemd-run",
            &format!(
                "printf 'systemd-run %s\\n' \"$*\" >> '{at}/state/log'\n\
                 pipe= unit=\n\
                 while :; do case $1 in -E) shift 2 ;; --pipe) pipe=1; shift ;;\n\
                 --unit=*) unit=${{1#--unit=}}; shift ;; -*) shift ;; *) break ;; esac; done\n\
                 u='{at}/state/units/'$unit.service\n\
                 if [ -f \"$u\" ] || [ -f '{at}/state/run_refused' ]; then\n\
                 echo \"Failed to start transient service unit: $unit was already loaded\" >&2; exit 1; fi\n\
                 echo active > \"$u\"\n\
                 if [ -n \"$pipe\" ]; then \"$@\"; s=$?; else \"$@\" >> '{at}/state/journal' 2>&1; s=$?; fi\n\
                 rm -f \"$u\"\n\
                 exit $s"
            ),
        );
        // `-f`: what the journal holds is printed when the follower is stopped.
        fake.tool(
            "journalctl",
            &format!(
                "trap \"cat '{at}/state/journal' 2>/dev/null; exit 0\" TERM\n\
                 while :; do sleep 0.05; done"
            ),
        );
        fake.set("uid", "0\n");
        fake.set("status", "0\n");
        for (n, store) in [(57, OLD), (58, NOW)] {
            fake.generation(n, store);
        }
        symlink("system-58-link", fake.profiles().join("system")).unwrap();
        symlink(NOW, fake.root.join("run/current-system")).unwrap();
        Some(fake)
    }

    fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    pub fn profiles(&self) -> PathBuf {
        self.root.join("profiles")
    }

    fn tool(&self, name: &str, body: &str) {
        write_script(&self.bin().join(name), &self.sh, body);
    }

    /// A unit in `state` (`active`, `activating`, `deactivating`, `failed`, …).
    pub fn unit(&self, name: &str, state: &str) {
        fs::write(
            self.root.join("state/units").join(name),
            format!("{state}\n"),
        )
        .unwrap();
    }

    /// The file `switch-to-configuration` locks.
    pub fn switch_lock(&self) -> PathBuf {
        self.root.join("run/nixos/switch-to-configuration.lock")
    }

    /// The system the boot loader starts.
    pub fn boot(&self) -> String {
        fs::read_to_string(self.root.join("state/boot"))
            .unwrap_or_else(|_| NOW.to_owned())
            .trim_end()
            .to_owned()
    }

    /// Writes one of the knobs under `state/`.
    pub fn set(&self, name: &str, value: &str) {
        fs::write(self.root.join("state").join(name), value).unwrap();
    }

    /// A generation link, and the system it names with a `switch-to-configuration` that makes
    /// itself current and ends with `state/status`.
    pub fn generation(&self, number: u64, store: &str) {
        symlink(store, self.profiles().join(format!("system-{number}-link"))).unwrap();
        let bin = PathBuf::from(format!("{}{store}/bin", self.root.display()));
        if bin.exists() {
            return;
        }
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.parent().unwrap().join("nixos-version"), "25.11\n").unwrap();
        let at = self.root.display().to_string();
        write_script(
            &bin.join("switch-to-configuration"),
            &self.sh,
            &format!(
                "say() {{ echo \"$1\" >&2 || exit 101; }}\n\
                 trap : PIPE\n\
                 exec 8>>'{at}/run/nixos/switch-to-configuration.lock'\n\
                 flock -n 8 || {{ say 'Could not acquire lock'; exit 1; }}\n\
                 if [ -f '{at}/state/inhibited' ] && [ \"$1\" != boot ] && [ \"$NIXOS_NO_CHECK\" != 1 ]; then\n\
                 say 'Pre-switch checks failed'; exit 1; fi\n\
                 if [ \"$1\" = check ]; then\n\
                 [ -f '{at}/state/during_check' ] && . '{at}/state/during_check'\n\
                 exit 0; fi\n\
                 printf 'switch %s bootloader=%s\\n' \"$1\" \"$NIXOS_INSTALL_BOOTLOADER\" >> '{at}/state/log'\n\
                 [ -f '{at}/state/boot_full' ] && {{ say 'Failed to install bootloader'; exit 1; }}\n\
                 echo '{store}' > '{at}/state/boot'\n\
                 [ \"$1\" = boot ] && exit 0\n\
                 say 'stopping the following units: a.service'\n\
                 while [ -f '{at}/state/slow' ]; do sleep 0.05; done\n\
                 say 'activating the configuration...'\n\
                 ln -sfn '{store}' '{at}/run/current-system'\n\
                 say 'restarting sysinit-reactivation.target'\n\
                 echo done >> '{at}/state/log'\n\
                 exit \"$(cat '{at}/state/status')\""
            ),
        );
    }

    pub fn layout(&self) -> Layout {
        let at = self.root.display().to_string();
        Layout {
            profiles: format!("{at}/profiles"),
            run: format!("{at}/run"),
            root: at.clone(),
            path: format!("{at}/bin"),
        }
    }

    /// Generation 57, confirmed while 58 ran and was what the profile pointed at.
    pub fn chosen() -> Chosen {
        Chosen {
            number: 57,
            store: StorePath::new(OLD).unwrap(),
            shown: StorePath::new(NOW).unwrap(),
            profile: 58,
            profile_store: StorePath::new(NOW).unwrap(),
        }
    }

    /// The generation the profile link names.
    pub fn profile(&self) -> String {
        fs::read_link(self.profiles().join("system"))
            .unwrap()
            .display()
            .to_string()
    }

    pub fn current(&self) -> String {
        fs::read_link(self.root.join("run/current-system"))
            .unwrap()
            .display()
            .to_string()
    }

    /// What the fake tools were asked to do, one line each.
    pub fn log(&self) -> String {
        fs::read_to_string(self.root.join("state/log")).unwrap_or_default()
    }

    /// Whether somebody holds the switch's lock.
    pub fn locked(&self) -> bool {
        !std::process::Command::new(self.bin().join("flock"))
            .arg("-n")
            .arg(self.switch_lock())
            .arg(self.bin().join("true"))
            .status()
            .unwrap()
            .success()
    }

    /// Nothing was changed, and no lock was left.
    pub fn untouched(&self) {
        assert_eq!(self.profile(), "system-58-link");
        assert_eq!(self.current(), NOW);
        assert_eq!(self.log(), "", "nothing was run");
        assert_eq!(self.boot(), NOW);
    }
}
