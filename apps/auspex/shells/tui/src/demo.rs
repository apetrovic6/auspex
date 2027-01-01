//! `--demo`: a scripted fleet answering the core's effects, with no I/O at all.
//!
//! No process, no network, no cache directory, no control directory: every answer below is
//! built from constants and handed to the same domain parsers the real adapters use, so the
//! rows read exactly as a real scan's would. The plan's three cases are here, a slow host
//! (`luna`, which answers last), a dead host (`mars`, ssh times out) and a failed unit
//! (`cerberus`), plus enough ordinary machines to scroll, a long name to truncate, an eval
//! error, a host-key failure, a reboot pending, a darwin host, and two hostname targets that
//! resolve to one address. Alertmanager has an alert for `terra`, otherwise healthy, and one
//! for the dead `mars`.
//!
//! Answers wait a scripted delay first, so the TUI shows spinners settling one by one. The
//! delays are tokio timers: with time paused (the snapshot tests) they elapse at once and
//! in a fixed order, and nothing drawn depends on the clock.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use auspex_core::effects::{
    AccessRequest, AlertsAnswer, BehindRequest, CacheRequest, ClosureAnswer,
    DeployedClosureRequest, EvalRequest, FilesRequest, GenerationsAnswer, GenerationsRequest,
    InputsAnswer, InputsRead, InventoryAnswer, JournalAnswer, JournalRequest,
    PendingClosureRequest, PreflightAnswer, ProbeRequest, PrometheusAnswer, PrometheusRequest,
    ResolveRequest, TimelineAnswer, UnitJournalAnswer, UnitJournalRequest, VarsAnswer, VarsRequest,
};
use auspex_core::{
    AlertmanagerConfig, Config, DiffConfig, FilesConfig, FreezeConfig, PrometheusConfig,
};
use auspex_domain::access::{AccessConfig, OPTIONS, parse_config};
use auspex_domain::alerts::{Alert, FiredAlert};
use auspex_domain::behind::{BehindAnswer, BehindUnknown, CommitsBehind};
use auspex_domain::closure::ClosurePaths;
use auspex_domain::eval::{EvalFailure, EvalOutcome, EvalSuccess};
use auspex_domain::files::FilesAnswer;
use auspex_domain::fleet::parse_inventory;
use auspex_domain::history::{Ended, Entry, Generations, Kind, SystemGeneration, Timeline};
use auspex_domain::inputs::parse_lock;
use auspex_domain::journal::{Journal, parse_journal};
use auspex_domain::journals::{Entry as JournalEntry, Found};
use auspex_domain::observe::{
    DiskUsage, Load, Memory, ProbeExit, ProbeOutcome, PromSample, StorePath, parse_probe,
};
use auspex_domain::preflight::{Edits, TreeState, Upstream};
use auspex_domain::status::NarCache;
use auspex_domain::vars::{CheckParser, VarsReport, join, parse_listing};
use auspex_effects::access::AccessAnswer;
use auspex_effects::clan::{ClanRun, RunEnd};
use auspex_effects::nix::EvalItem;
use auspex_effects::reboot::{Asked, RebootEnd};
use auspex_effects::rollback::RollbackEnd;
use auspex_effects::{CancellationToken, Cancelled};
use tokio::sync::mpsc::UnboundedSender;

use crate::output::Stream;

/// The commit the demo's fleet repository stands on.
pub const DEMO_HEAD: &str = "5e1f0c9a47b3d2860fa1c3e9b7d4a5086c2e1f39";

/// The system the demo pretends to run on: `b` refuses the darwin host (`genetor`).
pub const LOCAL_SYSTEM: &str = "x86_64-linux";

/// The demo's flake, shown as the fleet's location.
pub const FLAKE: &str = "demo:omnissiah";

/// When the demo's inputs are read: 2026-11-02.
const DEMO_NOW: i64 = 1_793_613_600;

/// The demo fleet's `flake.lock`: an old input, a pinned one, one that follows another.
const DEMO_LOCK: &str = r#"{"version": 7, "root": "root", "nodes": {
  "root": {"inputs": {"nixpkgs": "nixpkgs", "clan-core": "clan-core",
    "home-manager": "home-manager", "disko": "disko", "private": "private",
    "nixpkgs-stable": ["clan-core", "nixpkgs"]}},
  "nixpkgs": {"locked": {"type": "github", "owner": "NixOS", "repo": "nixpkgs",
      "rev": "5f0c3b9a7e1d4c2b8a6f0e9d1c3b5a7f9e2d4c6b", "lastModified": 1791000000},
    "original": {"type": "github", "owner": "NixOS", "repo": "nixpkgs",
      "ref": "nixos-unstable"}},
  "clan-core": {"inputs": {"nixpkgs": "nixpkgs_2", "data-mesher": "data-mesher"},
    "locked": {"type": "git", "url": "https://git.clan.lol/clan/clan-core",
      "rev": "dbae2101f0a3c4b5d6e7f8091a2b3c4d5e6f7081", "lastModified": 1790200000},
    "original": {"type": "git", "url": "https://git.clan.lol/clan/clan-core"}},
  "home-manager": {"locked": {"type": "github", "owner": "nix-community",
      "repo": "home-manager", "rev": "9a4d1c7e2b5f8a0c3d6e9f1b4a7c0d3e6f9a2b5c",
      "lastModified": 1793500000},
    "original": {"type": "github", "owner": "nix-community", "repo": "home-manager"}},
  "disko": {"locked": {"type": "github", "owner": "nix-community", "repo": "disko",
      "rev": "1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d", "lastModified": 1757000000},
    "original": {"type": "github", "owner": "nix-community", "repo": "disko",
      "rev": "1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d"}},
  "private": {"locked": {"type": "path", "path": "/etc/private"}},
  "nixpkgs_2": {}, "data-mesher": {}
}}"#;

/// The demo machine marked public, so its update asks for its name to be typed.
pub const PUBLIC_MACHINE: &str = "cypramundi";

/// The core configuration the demo starts with: Prometheus and a binary cache configured,
/// so every badge can appear.
#[must_use]
pub fn config() -> Config {
    Config {
        flake: FLAKE.to_owned(),
        target_overrides: BTreeMap::from([(
            "cypramundi".to_owned(),
            "root@198.51.100.4:2222".to_owned(),
        )]),
        prometheus: Some(PrometheusConfig {
            instances: BTreeMap::new(),
            max_age_seconds: 60,
        }),
        alertmanager: Some(AlertmanagerConfig::default()),
        forge: None,
        runners: None,
        binary_cache: true,
        diff: Some(DiffConfig {
            timeout_seconds: 120,
        }),
        allow_act: true,
        local_system: LOCAL_SYSTEM.to_owned(),
        // The demo has one machine whose update asks for its name typed.
        access_check: true,
        public_machines: std::collections::BTreeSet::from([PUBLIC_MACHINE.to_owned()]),
        preflight_timeout_seconds: 5,
        watch_seconds: 120,
        files: Some(FilesConfig { evaluate: true }),
        freeze: FreezeConfig::default(),
        rolling: auspex_core::RollingConfig::default(),
    }
}

#[derive(Clone, Copy)]
enum Probe {
    /// Running what the evaluation gives.
    InSync,
    /// Running an older system.
    Behind,
    /// In sync, booted kernel differs.
    Reboot,
    /// In sync, one failed unit.
    FailedUnit(&'static str),
    /// Reachable, nothing installed.
    NotInstalled,
    /// ssh exits 255 with this line.
    Unreachable(&'static str),
}

#[derive(Clone, Copy)]
struct Script {
    name: &'static str,
    probe: Probe,
    probe_ms: u64,
    /// `None`: evaluates; `Some`: nix's error.
    eval_error: Option<&'static str>,
    eval_ms: u64,
    /// The pending toplevel is in the binary cache.
    cached: bool,
    /// Read from the eval cache (logged).
    from_cache: bool,
    /// Has a Prometheus sample.
    prometheus: bool,
}

/// The commit the demo's NixOS machines say they were deployed from.
const REVISION: &str = "6a2f1c0e9d8b7a6f5e4d3c2b1a0f9e8d7c6b5a40";

const fn m(name: &'static str, probe: Probe, probe_ms: u64, eval_ms: u64) -> Script {
    Script {
        name,
        probe,
        probe_ms,
        eval_error: None,
        eval_ms,
        cached: false,
        from_cache: true,
        prometheus: true,
    }
}

/// The fleet, by name. Delays are distinct so the order of answers is fixed.
const FLEET: &[Script] = &[
    m("alfrost", Probe::InSync, 310, 0),
    m("callisto", Probe::InSync, 320, 0),
    m(
        "cerberus",
        Probe::FailedUnit("forgejo-runner.service"),
        330,
        0,
    ),
    Script {
        from_cache: false,
        ..m("cypramundi", Probe::Behind, 340, 1500)
    },
    Script {
        from_cache: false,
        ..m("deimos", Probe::NotInstalled, 350, 1600)
    },
    m("europa", Probe::InSync, 360, 0),
    m("ganymede", Probe::Reboot, 370, 0),
    m("genetor", Probe::InSync, 380, 0),
    m("io", Probe::InSync, 390, 0),
    Script {
        cached: true,
        from_cache: false,
        ..m("luna", Probe::Behind, 4000, 1700)
    },
    Script {
        prometheus: false,
        ..m(
            "mars",
            Probe::Unreachable("ssh: connect to host 192.168.1.20 port 22: Connection timed out"),
            1200,
            0,
        )
    },
    m(
        "mechanicus-forge-world-archive-node-01",
        Probe::InSync,
        400,
        0,
    ),
    m("phobos", Probe::InSync, 410, 0),
    Script {
        cached: true,
        ..m("sol", Probe::Behind, 420, 0)
    },
    m("terra", Probe::InSync, 430, 0),
    m("titan", Probe::InSync, 440, 0),
    Script {
        prometheus: false,
        ..m(
            "triton",
            Probe::Unreachable("Host key verification failed."),
            450,
            0,
        )
    },
    Script {
        eval_error: Some("error: attribute 'hardware-configuration' missing"),
        from_cache: false,
        ..m("vulcan", Probe::InSync, 460, 1800)
    },
];

/// One side of the demo's option diff, as `nix eval` would print it.
fn access_config(port: u16, name_server: &str) -> Result<AccessConfig, String> {
    let mut all: serde_json::Map<String, serde_json::Value> = OPTIONS
        .iter()
        .map(|(n, _)| ((*n).to_owned(), serde_json::json!({ "absent": true })))
        .collect();
    for (name, value) in [
        ("services.openssh.enable", serde_json::json!(true)),
        ("services.openssh.ports", serde_json::json!([port])),
        ("networking.firewall.enable", serde_json::json!(true)),
        (
            "networking.firewall.allowedTCPPorts",
            serde_json::json!([port]),
        ),
        ("networking.nameservers", serde_json::json!([name_server])),
    ] {
        all.insert(name.to_owned(), serde_json::json!({ "v": value }));
    }
    parse_config(&serde_json::Value::Object(all).to_string())
}

const DEMO_DRY_RUN: &[&str] = &[
    "would stop the following units: docker.service, docker.socket, logrotate.timer",
    "would NOT stop the following changed units: getty@tty1.service",
    "would activate the configuration...",
    "updating users...",
    "would restart systemd",
    "would reload the following units: dbus.service, firewall.service",
    "would restart the following units: nix-daemon.service, sshd.service, tailscaled.service",
    "would start the following units: docker.socket, logrotate.timer",
];

const INVENTORY: &str = r#"{
  "alfrost":    {"deploy": {"targetHost": "root@203.0.113.7"}, "tags": ["base", "server"]},
  "callisto":   {"deploy": {"targetHost": "root@192.168.1.31", "buildHost": "localhost"}, "tags": ["base"]},
  "cerberus":   {"deploy": {"targetHost": "root@192.168.1.2", "buildHost": "localhost"}, "tags": ["base", "server"]},
  "cypramundi": {"deploy": {"targetHost": "root@198.51.100.4"}, "tags": ["base", "server"]},
  "deimos":     {"deploy": {"targetHost": "root@192.168.1.41"}, "tags": ["base"]},
  "europa":     {"deploy": {"targetHost": "root@europa.lab.example"}, "tags": ["base", "dev"]},
  "ganymede":   {"deploy": {"targetHost": "root@192.168.1.33"}, "tags": ["base", "gaming"]},
  "genetor":    {"machineClass": "darwin", "deploy": {"targetHost": "admin@192.168.1.109"}, "tags": ["all", "darwin", "workstation"]},
  "io":         {"deploy": {"targetHost": "root@io.lab.example"}, "tags": ["base", "dev"]},
  "luna":       {"deploy": {"targetHost": "root@192.168.1.11", "buildHost": "localhost"}, "tags": ["k8s", "k8s-server"]},
  "mars":       {"deploy": {"targetHost": "root@192.168.1.20", "buildHost": "localhost"}, "tags": ["all", "nixos", "k8s", "k8s-master"]},
  "mechanicus-forge-world-archive-node-01": {"deploy": {"targetHost": "root@192.168.1.50"}, "tags": ["base"]},
  "phobos":     {"deploy": {"targetHost": "root@192.168.1.42"}, "tags": ["base", "laptop"]},
  "sol":        {"deploy": {"targetHost": "root@192.168.1.12", "buildHost": "localhost"}, "tags": ["k8s", "k8s-server"]},
  "terra":      {"deploy": {"targetHost": "root@192.168.1.10", "buildHost": "localhost"}, "tags": ["k8s", "k8s-base"]},
  "titan":      {"deploy": {"targetHost": "root@192.168.1.34"}, "tags": ["base"]},
  "triton":     {"deploy": {"targetHost": "root@192.168.1.35"}, "tags": ["base"]},
  "vulcan":     {}
}"#;

/// A valid nix32 hash, different per machine and per `generation` of its system.
fn hash(name: &str, generation: u8) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let seed = name.bytes().fold(u32::from(generation) * 7 + 3, |a, b| {
        a.wrapping_mul(31).wrapping_add(u32::from(b))
    });
    (0..32u32)
        .map(|i| {
            let v = seed.wrapping_mul(i + 1).wrapping_add(i * 13) >> 3;
            ALPHABET[(v % 32) as usize] as char
        })
        .collect()
}

fn darwin(name: &str) -> bool {
    name == "genetor"
}

fn system(name: &str, generation: u8) -> String {
    let kind = if darwin(name) {
        "darwin-system"
    } else {
        "nixos-system"
    };
    let release = if generation == 0 {
        "25.11.20261101.6a2f1c0"
    } else {
        "25.11.20261019.b81e2d4"
    };
    format!(
        "/nix/store/{}-{kind}-{name}-{release}",
        hash(name, generation)
    )
}

fn script(name: &str) -> Option<&'static Script> {
    FLEET.iter().find(|s| s.name == name)
}

/// Waits `ms` of tokio time, or until cancelled.
async fn after(ms: u64, cancel: &CancellationToken) -> Result<(), Cancelled> {
    tokio::select! {
        () = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
        () = cancel.cancelled() => Err(Cancelled),
    }
}

fn probe_text(s: &Script) -> ProbeOutcome {
    let current = match s.probe {
        Probe::Behind => system(s.name, 1),
        _ => system(s.name, 0),
    };
    if let Probe::Unreachable(line) = s.probe {
        return parse_probe("", &format!("{line}\n"), ProbeExit::Code(255));
    }
    if darwin(s.name) {
        return parse_probe(
            &format!(
                "auspex_probe=1\nprobe=darwin\ncurrent_system={current}\n\
                 configuration_revision=null\nuptime_seconds=432000\nload=1.21 1.05 0.98\n\
                 root_disk_kb=494384795 211234400 283150395\n\
                 store_disk_kb=494384795 211234400 283150395\nauspex_end=1\n"
            ),
            "",
            ProbeExit::Code(0),
        );
    }
    let current_line = if matches!(s.probe, Probe::NotInstalled) {
        String::new()
    } else {
        current
    };
    let kernel = format!("/nix/store/{}-linux-6.12.41/bzImage", hash(s.name, 9));
    let booted = if matches!(s.probe, Probe::Reboot) {
        format!("/nix/store/{}-linux-6.12.38/bzImage", hash(s.name, 8))
    } else {
        kernel.clone()
    };
    let (state, failed) = match s.probe {
        Probe::FailedUnit(unit) => ("degraded", format!("[{{\"unit\":\"{unit}\"}}]")),
        _ => ("running", "[]".to_owned()),
    };
    let revision = if matches!(s.probe, Probe::NotInstalled) {
        String::new()
    } else {
        let dirty = if s.name == "cypramundi" { "-dirty" } else { "" };
        format!("{REVISION}{dirty}")
    };
    parse_probe(
        &format!(
            "auspex_probe=1\nprobe=nixos\ncurrent_system={current_line}\n\
             booted_kernel={booted}\nbooted_initrd=\ncurrent_kernel={kernel}\ncurrent_initrd=\n\
             configuration_revision={revision}\nsystem_state={state}\nfailed_units={failed}\n\
             uptime_seconds=1209600\nload=0.42 0.37 0.31\n\
             root_disk_kb=245000000 98000000 134500000\n\
             store_disk_kb=245000000 98000000 134500000\nauspex_end=1\n"
        ),
        "",
        ProbeExit::Code(0),
    )
}

fn outcome(s: &Script) -> EvalOutcome {
    let attr = s.name.to_owned();
    if let Some(error) = s.eval_error {
        return EvalOutcome::Error(EvalFailure {
            attr: attr.clone(),
            attr_path: vec![attr],
            error_tail: vec![
                "… while evaluating the attribute 'config.system.build.toplevel'".to_owned(),
                error.to_owned(),
                "at /nix/store/…-source/machines/vulcan/configuration.nix:3:5:".to_owned(),
            ],
        });
    }
    let out = system(s.name, 0);
    EvalOutcome::Success(EvalSuccess {
        attr: attr.clone(),
        attr_path: vec![attr],
        drv_path: StorePath::new(format!("/nix/store/{}-{}.drv", hash(s.name, 5), "toplevel"))
            .expect("the demo's paths are store paths"),
        out_path: StorePath::new(out).expect("the demo's paths are store paths"),
        system: Some(
            if darwin(s.name) {
                "aarch64-darwin"
            } else {
                LOCAL_SYSTEM
            }
            .to_owned(),
        ),
    })
}

/// What the demo's failed unit logged.
const CERBERUS_JOURNAL: &[&str] = &[
    "2026-11-02T03:14:05+0000 cerberus systemd[1]: Started Forgejo Actions runner.",
    "2026-11-02T03:14:06+0000 cerberus forgejo-runner[2210]: level=info msg=\"Starting runner daemon\"",
    "2026-11-02T03:14:07+0000 cerberus forgejo-runner[2210]: level=info msg=\"runner: cerberus, declare successfully\"",
    "2026-11-02T09:51:40+0000 cerberus forgejo-runner[2210]: level=error msg=\"failed to fetch task\" error=\"unavailable: 502 Bad Gateway\"",
    "2026-11-02T09:52:10+0000 cerberus forgejo-runner[2210]: Error: cannot ping the Forgejo instance server",
    "2026-11-02T09:52:10+0000 cerberus systemd[1]: forgejo-runner.service: Main process exited, code=exited, status=1/FAILURE",
    "2026-11-02T09:52:10+0000 cerberus systemd[1]: forgejo-runner.service: Failed with result 'exit-code'.",
];

// ---------------------------------------------------------------------------------------
// The package preview's closures
// ---------------------------------------------------------------------------------------

/// Packages both closures hold, at the same version.
const SHARED: &[&str] = &[
    "bash-5.2p37",
    "coreutils-9.5",
    "util-linux-2.40.2",
    "zlib-1.3.1",
    "xz-5.6.3",
    "gcc-14.2.1.20250322-lib",
    "openresolv-3.13.2",
    "iproute2-6.12.0",
    "dbus-1.14.10",
    "shadow-4.16.0",
    "perl-5.40.0",
    "gnugrep-3.11",
    "findutils-4.10.0",
    "nixos-option",
];

/// Packages whose version changed: deployed, then pending. The first four are the ones the
/// preview always shows first; the rest are major-version bumps, which collapse into a count.
const CHANGED: &[(&str, &str, &str)] = &[
    ("linux", "6.12.38", "6.12.41"),
    ("systemd", "256.10", "257.2"),
    ("glibc", "2.40-66", "2.40-77"),
    ("openssl", "3.4.1", "3.4.2"),
    ("openssh", "9.9p1", "9.9p2"),
    ("curl", "8.11.1", "8.12.0"),
    ("postgresql", "16.6", "17.2"),
    ("nodejs", "20.18.1", "22.12.0"),
    ("firefox", "133.0", "134.0"),
    ("firefox-unwrapped", "133.0", "134.0"),
    (
        "gnome-settings-daemon",
        "47.2-gsettings-schemas",
        "48.0-gsettings-schemas",
    ),
    ("python3", "3.12.8", "3.13.1"),
];

/// Same version, different build: `nix` is rebuilt, which the preview says in its own line.
const REBUILT: &[(&str, &str)] = &[("nix", "2.28.3")];

const ADDED: &[(&str, &str)] = &[
    ("ripgrep", "14.1.1"),
    ("fd", "10.2.0"),
    ("tailscale", "1.80.0"),
];

const REMOVED: &[(&str, &str)] = &[("htop", "3.3.0"), ("nano", "8.3")];

/// `/nix/store/<hash>-<name>`, with a hash made from the name and a salt: a different salt is
/// the same package built differently.
fn store_path(name: &str, salt: u8) -> StorePath {
    StorePath::new(format!("/nix/store/{}-{name}", hash(name, salt)))
        .expect("the demo's paths are store paths")
}

fn closure(machine: &str, pending: bool) -> ClosurePaths {
    let mut paths: Vec<StorePath> = SHARED.iter().map(|n| store_path(n, 0)).collect();
    paths.push(
        StorePath::new(system(machine, u8::from(!pending)))
            .expect("the demo's paths are store paths"),
    );
    for (name, before, after) in CHANGED {
        paths.push(store_path(
            &format!("{name}-{}", if pending { after } else { before }),
            0,
        ));
    }
    for (name, version) in REBUILT {
        paths.push(store_path(&format!("{name}-{version}"), u8::from(pending)));
    }
    let (only_here, unversioned) = if pending {
        (ADDED, "boot.json")
    } else {
        (REMOVED, "kbd-layout")
    };
    for (name, version) in only_here {
        paths.push(store_path(&format!("{name}-{version}"), 0));
    }
    paths.push(store_path(unversioned, 0));
    // A line a machine's login banner could print on stdout: dropped, and counted.
    ClosurePaths {
        paths,
        dropped: usize::from(!pending),
    }
}

/// Which call panics ([`Demo::fault`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The probe of this machine.
    ProbeOf(String),
    /// The call that drains a node: it was registered as cordoned, and the core must be answered
    /// so that it gives it back.
    Drain,
    /// The update call, right after `clan` was started: the machine may be half updated, so the
    /// node must stay cordoned and be named, never given back.
    AfterClanStarted,
    /// Reading the freeze file (an update of all reads it only at the last look before each
    /// update): the update must be refused, not let through.
    FreezeGate,
    /// The reboot call: the script may have been sent, and the row must not read as if nothing
    /// had happened.
    Reboot,
}

/// How many vars fetches run, and the most that ever did at once.
#[derive(Debug, Default)]
pub struct VarsRuns {
    running: AtomicUsize,
    most: AtomicUsize,
}

impl VarsRuns {
    /// The most that ran at once.
    #[must_use]
    pub fn most(&self) -> usize {
        self.most.load(Ordering::SeqCst)
    }
}

/// The script. `Demo::default()` is what `--demo` runs; the fields exist for the shell's
/// own tests, to make the evaluator or Alertmanager misbehave in ways the shell must not hide.
#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent knobs of the script, each set by its own tests"
)]
pub struct Demo {
    /// Run the config inspector's real adapter (with a fake `nix`) instead of the demo's tree.
    pub inspect_with: Option<auspex_effects::inspect::Params>,
    /// Machines the evaluator finishes without a result for.
    pub omit_from_eval: Vec<String>,
    /// The evaluator's stream ends with no `Finished` at all.
    pub end_without_finished: bool,
    /// Alertmanager never answers; set when the request is cancelled.
    pub hang_alerts: Option<Arc<AtomicBool>>,
    /// Counts of commits behind never answer, as with a hung `git`; counts those started.
    pub hang_behind: Option<Arc<AtomicUsize>>,
    /// A preview loses the machine with the dry run out.
    pub lose_preview: bool,
    /// The listings of a machine's files never answer and ignore their cancel.
    pub hang_files: bool,
    /// The vars fetches take a while to stop when cancelled, as a process takes to be reaped;
    /// counts how many ran at once.
    pub slow_vars: Option<Arc<VarsRuns>>,
    /// Run `u` and `b` for real, with these adapters (fake `clan` and `nix` programs), over the
    /// scripted fleet. `None`: actions are scripted too and touch nothing.
    pub real_actions: Option<Box<crate::backend::Real>>,
    /// What the checks before an update find in the shell. `None`: a clean, pushed tree and a
    /// closure of 2.3 GiB. The shell's own tests set it to make each check warn or refuse.
    pub preflight_answer: Option<PreflightAnswer>,
    /// Run the checks before an update for real, with `real_actions`' adapters (a fake `git` and
    /// a fake `nix`), instead of answering them from `preflight_answer`. For the shell's own
    /// tests of what cancelling them does to the processes.
    pub real_preflight: bool,
    /// A call that panics (an adapter that has a bug), for the tests of what the shell does with a
    /// task that panicked: answer its request, and end the run.
    pub fault: Option<Fault>,
}

impl Demo {
    pub(crate) async fn inventory(
        &self,
        cancel: &CancellationToken,
    ) -> Result<InventoryAnswer, Cancelled> {
        after(150, cancel).await?;
        Ok(parse_inventory(INVENTORY).map_err(|e| e.to_string()))
    }

    pub(crate) async fn probe(
        &self,
        op: &ProbeRequest,
        cancel: &CancellationToken,
    ) -> Result<ProbeOutcome, Cancelled> {
        assert!(
            self.fault.as_ref() != Some(&Fault::ProbeOf(op.machine.clone())),
            "fault injected by a test: the probe of {} panics",
            op.machine
        );
        let Some(s) = script(&op.machine) else {
            return Ok(ProbeOutcome::Unreachable {
                reason: "not in the demo script".to_owned(),
            });
        };
        after(s.probe_ms, cancel).await?;
        Ok(probe_text(s))
    }

    pub(crate) async fn evaluate(
        &self,
        op: &EvalRequest,
        cancel: &CancellationToken,
        tx: UnboundedSender<EvalItem>,
    ) -> Result<(), Cancelled> {
        let mut order: Vec<&Script> = op
            .machines
            .iter()
            .filter(|m| !self.omit_from_eval.contains(&m.name))
            .filter_map(|m| script(&m.name))
            .collect();
        order.sort_by_key(|s| (s.eval_ms, s.name));
        let _ = tx.send(EvalItem::Note(
            "demo: a scripted fleet; no machine, cache or network is contacted".to_owned(),
        ));
        let mut now = 0;
        for s in order {
            after(s.eval_ms - now, cancel).await?;
            now = s.eval_ms;
            let _ = tx.send(EvalItem::Machine {
                machine: s.name.to_owned(),
                outcome: outcome(s),
                from_cache: s.from_cache,
            });
        }
        let _ = tx.send(EvalItem::Note(
            "eval results stored in the cache: cypramundi, deimos, luna".to_owned(),
        ));
        if !self.end_without_finished {
            let _ = tx.send(EvalItem::Finished { error: None });
        }
        Ok(())
    }

    pub(crate) async fn prometheus(
        &self,
        op: &PrometheusRequest,
        cancel: &CancellationToken,
    ) -> Result<PrometheusAnswer, Cancelled> {
        after(250, cancel).await?;
        Ok(Ok(op
            .instances
            .iter()
            .filter(|i| script(i).is_some_and(|s| s.prometheus))
            .map(|i| {
                let sample = PromSample {
                    uptime_seconds: Some(1_209_650),
                    root_disk: Some(DiskUsage {
                        total_bytes: 250_880_000_000,
                        used_bytes: 100_352_000_000,
                        available_bytes: 137_728_000_000,
                    }),
                    load: Some(Load {
                        one: 0.4,
                        five: 0.35,
                        fifteen: 0.3,
                    }),
                    memory: Some(Memory {
                        total_bytes: 34_359_738_368,
                        available_bytes: 21_474_836_480,
                    }),
                    age_seconds: 12,
                };
                (i.clone(), sample)
            })
            .collect()))
    }

    /// An alert on an otherwise healthy machine (`terra`), and one on the dead host, where it
    /// is all there is.
    pub(crate) async fn alerts(
        &self,
        cancel: &CancellationToken,
    ) -> Result<AlertsAnswer, Cancelled> {
        if let Some(cancelled) = &self.hang_alerts {
            cancel.cancelled().await;
            cancelled.store(true, Ordering::SeqCst);
            return Err(Cancelled);
        }
        after(260, cancel).await?;
        let fired = [
            (
                "terra:9633",
                "SmartDeviceUnhealthy",
                "warning",
                "SMART reports reallocated sectors",
            ),
            (
                "mars:9100",
                "InstanceDown",
                "critical",
                "no scrape for 5 minutes",
            ),
        ];
        Ok(Ok(fired
            .into_iter()
            .filter_map(|(instance, name, severity, summary)| {
                Some(FiredAlert {
                    instance: instance.to_owned(),
                    alert: Alert::new(name, Some(severity), Some(summary))?,
                })
            })
            .collect()))
    }

    pub(crate) async fn cache_lookup(
        &self,
        op: &CacheRequest,
        cancel: &CancellationToken,
    ) -> Result<NarCache, Cancelled> {
        after(120, cancel).await?;
        Ok(match script(&op.machine) {
            Some(s) if s.cached => NarCache::Cached,
            _ => NarCache::NotCached,
        })
    }

    /// One of each answer the panel can give: up to date for most, a few behind, a diverged
    /// one and one whose commit this checkout does not have.
    pub(crate) async fn commits_behind(
        &self,
        op: &BehindRequest,
        cancel: &CancellationToken,
    ) -> Result<BehindAnswer, Cancelled> {
        if let Some(started) = &self.hang_behind {
            started.fetch_add(1, Ordering::SeqCst);
            cancel.cancelled().await;
            return Err(Cancelled);
        }
        after(100, cancel).await?;
        let counts = |behind, not_in_head| {
            Ok(CommitsBehind {
                behind,
                not_in_head,
                dirty: op.commit.dirty(),
                head: REVISION.to_owned(),
            })
        };
        Ok(match op.machine.as_str() {
            "cypramundi" => counts(12, 0),
            "luna" => counts(3, 0),
            "sol" => counts(1, 2),
            "callisto" => Err(BehindUnknown::NotInCheckout),
            _ => counts(0, 0),
        })
    }

    /// A few of the commits the behind machines lack are theirs.
    pub(crate) async fn commits_touching_files(
        &self,
        op: &FilesRequest,
        cancel: &CancellationToken,
    ) -> Result<FilesAnswer, Cancelled> {
        if self.hang_files {
            // Not even a cancel ends it.
            std::future::pending::<()>().await;
        }
        after(100, cancel).await?;
        Ok(Ok(match op.machine.as_str() {
            "cypramundi" => 4,
            "luna" => 1,
            _ => 0,
        }))
    }

    pub(crate) async fn resolve(
        &self,
        op: &ResolveRequest,
        cancel: &CancellationToken,
    ) -> Result<BTreeMap<String, Vec<IpAddr>>, Cancelled> {
        after(200, cancel).await?;
        // Both lab names answer with one address: the wildcard-DNS trap the lint is for.
        let shared: IpAddr = [192, 168, 1, 30].into();
        Ok(op
            .hosts
            .keys()
            .map(|machine| (machine.clone(), vec![shared]))
            .collect())
    }

    pub(crate) async fn deployed_closure(
        &self,
        op: &DeployedClosureRequest,
        cancel: &CancellationToken,
    ) -> Result<ClosureAnswer, Cancelled> {
        after(300, cancel).await?;
        Ok(match op.machine.as_str() {
            // The slow, failing one: what a hung `nix-store` over ssh looks like.
            "sol" => Err(format!(
                "deployed closure query timed out after {:?}",
                Duration::from_secs(op.timeout_seconds)
            )),
            machine => Ok(closure(machine, false)),
        })
    }

    /// One machine for each state of the vars tab, and nothing run.
    pub(crate) async fn vars(
        &self,
        op: &VarsRequest,
        cancel: &CancellationToken,
    ) -> Result<VarsAnswer, Cancelled> {
        // The tests' fake `clan` and `nix`, as for actions.
        if let Some(real) = &self.real_actions {
            return real.vars(op, cancel).await;
        }
        if let Some(runs) = &self.slow_vars {
            let running = runs.running.fetch_add(1, Ordering::SeqCst) + 1;
            runs.most.fetch_max(running, Ordering::SeqCst);
            let answer = after(300, cancel).await;
            if answer.is_err() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            runs.running.fetch_sub(1, Ordering::SeqCst);
            answer?;
        } else {
            after(300, cancel).await?;
        }
        Ok(Ok(scripted_vars(&op.machine)))
    }

    /// The option diff: sol's update moves ssh's port, luna's changes a name server and the
    /// others change nothing (cypramundi's deployed commit is dirty, which the core says itself).
    pub(crate) async fn access(
        &self,
        op: &AccessRequest,
        cancel: &CancellationToken,
    ) -> Result<AccessAnswer, Cancelled> {
        after(600, cancel).await?;
        let (port, server) = match op.machine.as_str() {
            "sol" => (2222, "9.9.9.9"),
            "luna" => (22, "1.1.1.1"),
            _ => (22, "9.9.9.9"),
        };
        // The tree the comparison was made from is the one the checks see.
        let tree = self.preflight_answer.as_ref().map_or_else(
            || Some(DEMO_HEAD.to_owned()),
            |a| {
                let clean = a.tree.as_ref().ok().filter(|t| t.changed_files == 0);
                clean.and_then(|t| t.head.clone())
            },
        );
        Ok(access_config(22, "9.9.9.9")
            .and_then(|old| Ok((old, access_config(port, server)?, tree))))
    }

    /// A lock file of the demo's own, read by the real parser at a fixed time.
    pub(crate) async fn inputs(
        &self,
        cancel: &CancellationToken,
    ) -> Result<InputsAnswer, Cancelled> {
        after(200, cancel).await?;
        Ok(
            parse_lock(DEMO_LOCK.as_bytes(), &|| false).map(|inputs| InputsRead {
                inputs,
                now: DEMO_NOW,
            }),
        )
    }

    /// Scripted entries for the machine with a failed unit (cerberus).
    pub(crate) async fn journal(
        &self,
        op: &JournalRequest,
        cancel: &CancellationToken,
    ) -> Result<JournalAnswer, Cancelled> {
        after(200, cancel).await?;
        let lines = match op.machine.as_str() {
            "cerberus" => CERBERUS_JOURNAL,
            _ => return Ok(Ok(Journal::Empty)),
        };
        Ok(parse_journal(&lines.join("\n"), "", false))
    }

    /// Scripted answers for `:journal`, whatever the unit: lines on a few machines, one of each
    /// other answer, and the machines the demo's probe could not reach fail as it did.
    pub(crate) async fn unit_journal(
        &self,
        op: &UnitJournalRequest,
        cancel: &CancellationToken,
    ) -> Result<UnitJournalAnswer, Cancelled> {
        after(200, cancel).await?;
        let unit = op.unit.as_str();
        let entry = |time: &str, text: &str| JournalEntry {
            time: format!("2026-11-02T{time}.000000"),
            lines: vec![text.to_owned()],
        };
        let lines = |entries| Found::Entries {
            entries,
            cut: false,
            partial: false,
            unread: 0,
        };
        Ok(match op.machine.as_str() {
            "cerberus" => Ok(lines(vec![
                entry(
                    "09:51:40",
                    &format!("{unit}[2210]: level=error msg=\"502 Bad Gateway\""),
                ),
                entry(
                    "09:52:10",
                    &format!("systemd[1]: {unit}: Failed with result 'exit-code'."),
                ),
            ])),
            "terra" => Ok(lines(vec![
                entry("09:50:02", &format!("systemd[1]: Started {unit}.")),
                entry("09:52:00", &format!("{unit}[981]: ready")),
            ])),
            "luna" => Ok(Found::Quiet),
            "mechanicus-forge-world-archive-node-01" => Ok(lines(vec![entry(
                "09:51:00",
                &format!("{unit}[77]: ready"),
            )])),
            "sol" => Ok(Found::Denied),
            "mars" => {
                Err("ssh: connect to host 192.168.1.20 port 22: Connection timed out".to_owned())
            }
            "triton" => Err("Host key verification failed.".to_owned()),
            _ => Ok(Found::Lacks),
        })
    }

    /// A scripted log: one row of most kinds, on every machine. Nothing is read.
    pub(crate) async fn timeline(
        &self,
        machine: &str,
        cancel: &CancellationToken,
    ) -> Result<TimelineAnswer, Cancelled> {
        after(150, cancel).await?;
        let row = |kind, started, lasted: i64, result| Entry {
            kind,
            started,
            finished: Some(started + lasted),
            result: Some(result),
            who: "demo".to_owned(),
            host: "laptop".to_owned(),
            commit: None,
            dirty: None,
            system: None,
            closure_bytes: None,
        };
        Ok(Ok(Timeline {
            entries: vec![
                Entry {
                    commit: Some(REVISION[..9].to_owned()),
                    dirty: Some(false),
                    system: StorePath::new(system(machine, 1)).ok(),
                    closure_bytes: Some(2_684_354_560),
                    ..row(Kind::Deploy, 1_793_600_000, 252, Ended::Succeeded)
                },
                row(Kind::Reboot, 1_793_500_000, 95, Ended::Succeeded),
                row(Kind::Deploy, 1_793_400_000, 61, Ended::Failed),
                row(Kind::Build, 1_793_300_000, 1800, Ended::TimedOut),
                row(Kind::Freeze, 1_793_200_000, 0, Ended::Succeeded),
                row(Kind::Deploy, 1_793_100_000, 12, Ended::Interrupted),
            ],
            older: false,
        }))
    }

    /// Scripted generations: the newest is the one the scripted deploy made.
    pub(crate) async fn generations(
        &self,
        op: &GenerationsRequest,
        cancel: &CancellationToken,
    ) -> Result<GenerationsAnswer, Cancelled> {
        after(250, cancel).await?;
        let generation = |number, made, version: u8| SystemGeneration {
            number,
            made: Some(made),
            store: StorePath::new(system(&op.machine, version)).ok(),
            version: Some(format!("26.05.2026110{version}.abc1234")),
            revision: None,
            kernel: StorePath::new(format!("{}/kernel", system(&op.machine, version))).ok(),
            initrd: StorePath::new(format!("{}/initrd", system(&op.machine, version))).ok(),
            present: true,
        };
        let current = StorePath::new(system(&op.machine, 1)).ok();
        Ok(Ok(Generations {
            list: vec![
                generation(42, 1_793_600_200, 1),
                generation(41, 1_793_000_000, 0),
            ],
            older: 3,
            profile: Some(42),
            current,
            booted: StorePath::new(system(&op.machine, 0)).ok(),
            now: None,
            clock_ahead: None,
        }))
    }

    pub(crate) async fn pending_closure(
        &self,
        op: &PendingClosureRequest,
        cancel: &CancellationToken,
    ) -> Result<ClosureAnswer, Cancelled> {
        after(500, cancel).await?;
        Ok(Ok(closure(&op.machine, true)))
    }

    pub(crate) async fn preflight(
        &self,
        op: &auspex_core::effects::PreflightRequest,
        cancel: &CancellationToken,
    ) -> Result<PreflightAnswer, Cancelled> {
        if self.real_preflight
            && let Some(real) = &self.real_actions
        {
            return real.preflight(op, cancel).await;
        }
        after(250, cancel).await?;
        Ok(self
            .preflight_answer
            .clone()
            .unwrap_or_else(|| PreflightAnswer {
                tree: Ok(TreeState {
                    changed_files: 0,
                    upstream: Upstream::Tracking {
                        name: "origin/main".to_owned(),
                        ahead: 0,
                        behind: 0,
                    },
                    head: Some(DEMO_HEAD.to_owned()),
                    edits: Edits::None,
                }),
                // The pending closure of the preview, 32 MiB a path: with the machine's own
                // closure known the estimate counts only the paths it does not have.
                closure: Ok(closure(&op.machine, true)
                    .paths
                    .into_iter()
                    .map(|p| (p, 32 << 20))
                    .collect()),
                present: None,
            }))
    }
}

impl Demo {
    /// A scripted rollback, which runs nothing. With real adapters (a test with a fake `ssh`)
    /// they are used instead.
    pub(crate) async fn rollback(
        &self,
        op: &auspex_core::effects::ActionRequest,
        cancel: &CancellationToken,
        say: &(dyn Fn(Stream, &str) + Sync),
    ) -> RollbackEnd {
        if let Some(real) = &self.real_actions {
            return real.rollback(op, cancel, say).await;
        }
        say(
            Stream::Note,
            &format!(
                "demo: nothing is run; the rollback of {} is scripted",
                op.machine
            ),
        );
        if script(&op.machine).is_some_and(|s| matches!(s.probe, Probe::Unreachable(_))) {
            return RollbackEnd::NotStarted(
                "ssh: connect to host 192.168.1.20 port 22: Connection timed out".to_owned(),
            );
        }
        for text in ["activating the configuration...", "done"] {
            if after(400, cancel).await.is_err() {
                return RollbackEnd::Cancelled { sent: true };
            }
            say(Stream::Stdout, text);
        }
        RollbackEnd::Done { lost: false }
    }

    /// A scripted reboot, which runs nothing: the unreachable host is never asked. With real
    /// adapters (a test with a fake `ssh`) they are used instead.
    pub(crate) async fn reboot(
        &self,
        op: &auspex_core::effects::ActionRequest,
        cancel: &CancellationToken,
        say: &(dyn Fn(&str) + Sync),
    ) -> RebootEnd {
        if let Some(real) = &self.real_actions {
            return real.reboot(op, cancel, say).await;
        }
        say(&format!(
            "demo: nothing is run; the reboot of {} is scripted",
            op.machine
        ));
        assert!(
            self.fault != Some(Fault::Reboot),
            "fault injected by a test: the reboot panics"
        );
        if script(&op.machine).is_some_and(|s| matches!(s.probe, Probe::Unreachable(_))) {
            return RebootEnd::NotAsked(
                "ssh: connect to host 192.168.1.20 port 22: Connection timed out".to_owned(),
            );
        }
        if after(400, cancel).await.is_err() {
            return RebootEnd::Cancelled(Asked::No);
        }
        say("the reboot was asked for");
        if after(1200, cancel).await.is_err() {
            return RebootEnd::Cancelled(Asked::Yes);
        }
        RebootEnd::Rebooted
    }

    /// A preview: the lines a dry run would print, touching nothing.
    pub(crate) async fn dry_run(
        &self,
        op: &auspex_core::effects::ActionRequest,
        may_hold: &AtomicBool,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<Result<Vec<String>, String>, Cancelled> {
        sink(
            Stream::Note,
            &format!(
                "demo: nothing is run; the preview of {} is scripted",
                op.machine
            ),
        );
        after(900, cancel).await?;
        if self.lose_preview {
            may_hold.store(true, Ordering::SeqCst);
            return Ok(Err("the connection was lost".to_owned()));
        }
        if script(&op.machine).is_some_and(|s| matches!(s.probe, Probe::Unreachable(_))) {
            return Ok(Err("the machine cannot be reached".to_owned()));
        }
        let lines: Vec<String> = DEMO_DRY_RUN.iter().map(|l| (*l).to_owned()).collect();
        for line in &lines {
            sink(Stream::Stdout, line);
        }
        Ok(Ok(lines))
    }

    /// `Effect::RunAction`: a few scripted lines and a result, touching nothing. An update of
    /// the unreachable host fails at ssh, so the explanation can be seen.
    pub(crate) async fn run_action(
        &self,
        op: &auspex_core::effects::ActionRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
        starting: &(dyn Fn() + Sync),
    ) -> Result<Result<ClanRun, String>, Cancelled> {
        use auspex_core::ActionKind;
        if let Some(real) = &self.real_actions {
            let panic_after = self.fault == Some(Fault::AfterClanStarted);
            // `starting` says `clan` is about to be spawned (the shell commits the node then); the
            // fault is the call dying right after it, with the machine possibly half updated.
            let starting_then_panic = || {
                starting();
                assert!(
                    !panic_after,
                    "fault injected by a test: the call panics after clan started"
                );
            };
            return real
                .run_action(op, cancel, sink, &starting_then_panic)
                .await;
        }
        // [`Self::reboot`] is the reboot's, [`Self::dry_run`] the preview's, [`Self::rollback`]
        // the rollback's.
        if matches!(
            op.kind,
            ActionKind::Reboot | ActionKind::Preview | ActionKind::Rollback
        ) {
            return Ok(Err(format!(
                "refused: a {} is not run this way",
                op.kind.label()
            )));
        }
        if op.kind == ActionKind::Update {
            starting();
        }
        let unreachable =
            script(&op.machine).is_some_and(|s| matches!(s.probe, Probe::Unreachable(_)));
        sink(
            Stream::Note,
            &format!(
                "demo: nothing is run; {} {} is scripted",
                op.kind.label(),
                op.machine
            ),
        );
        let steps: &[(Stream, &str)] = match op.kind {
            ActionKind::Reboot | ActionKind::Preview | ActionKind::Rollback => &[],
            ActionKind::Build => &[
                (Stream::Stderr, "these 3 derivations will be built:"),
                (Stream::Stdout, "building the system configuration..."),
                (
                    Stream::Stdout,
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-demo",
                ),
            ],
            ActionKind::Update if unreachable => &[
                (Stream::Stdout, "building the system configuration..."),
                (
                    Stream::Stderr,
                    "ssh: connect to host 192.168.1.20 port 22: Connection timed out",
                ),
            ],
            ActionKind::Update => &[
                (Stream::Stdout, "building the system configuration..."),
                (Stream::Stdout, "copying closure to the target host..."),
                (Stream::Stderr, "warning: the demo has no real machine"),
                (Stream::Stdout, "activating the new configuration..."),
                (Stream::Stdout, "done"),
            ],
        };
        for (stream, text) in steps {
            after(400, cancel).await?;
            sink(*stream, text);
        }
        let code = if unreachable && op.kind == ActionKind::Update {
            255
        } else {
            0
        };
        Ok(Ok(ClanRun {
            end: RunEnd::Exited {
                code: Some(code),
                signal: None,
            },
            lines_dropped: 0,
            long_lines: 0,
            unread: false,
        }))
    }
}

impl Demo {
    /// `Effect::Kube`: the demo has no cluster. Its one built-in rolling tag is `k8s-master` (mars), whose
    /// default rule does not use it, so `U` and `:update` never ask; a call that arrives anyway
    /// says so. A run with real adapters (a test with
    /// a fake `kubectl`) asks them.
    pub(crate) async fn kube(
        &self,
        op: &auspex_core::effects::KubeRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<auspex_core::effects::KubeAnswer, Cancelled> {
        assert!(
            !(self.fault == Some(Fault::Drain)
                && matches!(op.op, auspex_core::effects::KubeOp::Drain { .. })),
            "fault injected by a test: the drain call panics"
        );
        if let Some(real) = &self.real_actions {
            return real.kube(op, cancel, sink).await;
        }
        after(100, cancel).await?;
        Ok(Err("the demo has no cluster".to_owned()))
    }

    /// `Effect::Await`: a scripted machine is healthy a moment after its (scripted) update. With
    /// real adapters and a node to wait for, the node is waited for with the real `kubectl`.
    pub(crate) async fn await_healthy(
        &self,
        op: &auspex_core::effects::AwaitRequest,
        cancel: &CancellationToken,
        sink: &(dyn Fn(Stream, &str) + Sync),
    ) -> Result<auspex_core::effects::AwaitAnswer, Cancelled> {
        after(300, cancel).await?;
        match &self.real_actions {
            Some(real) if op.node.is_some() => real.await_loop(op, cancel, sink, false).await,
            _ => Ok(Ok(())),
        }
    }
}

impl Demo {
    /// `Effect::Tree`: a clean, pushed tree (or what `preflight_answer` says), as for the checks.
    pub(crate) async fn tree(
        &self,
        op: &auspex_core::effects::TreeRequest,
        cancel: &CancellationToken,
    ) -> Result<Result<TreeState, String>, Cancelled> {
        if self.real_preflight
            && let Some(real) = &self.real_actions
        {
            return real.tree(op, cancel).await;
        }
        after(100, cancel).await?;
        Ok(self.preflight_answer.clone().map_or_else(
            || {
                Ok(TreeState {
                    changed_files: 0,
                    upstream: Upstream::Tracking {
                        name: "origin/main".to_owned(),
                        ahead: 0,
                        behind: 0,
                    },
                    head: Some(DEMO_HEAD.to_owned()),
                    edits: Edits::None,
                })
            },
            |a| a.tree,
        ))
    }
}

/// What the demo's `clan vars check` says for `lines` after its header, joined with `list`.
fn vars_report(machine: &str, code: i32, lines: &[&str], list: Result<&str, &str>) -> VarsReport {
    let mut parser = CheckParser::new(machine);
    parser.line(&format!("Check results for machine '{machine}': "));
    for line in lines {
        parser.line(line);
    }
    join(
        parser.finish(Some(code)),
        list.map_err(str::to_owned).and_then(parse_listing),
    )
}

/// The demo's vars, by machine: mixed (`alfrost`), no vars (`cerberus`), a failed check
/// (`mars`), unknown output (`sol`), a failed list (`terra`) and all ok (the rest).
fn scripted_vars(machine: &str) -> VarsReport {
    const LIST: &str = r#"{
        "openssh": {"share": false, "files": ["ssh.id_ed25519", "ssh.id_ed25519.pub"]},
        "root-password": {"share": true, "files": ["password-hash"]},
        "state-version": {"share": false, "files": ["version"]},
        "wireguard": {"share": false, "files": ["key", "key.pub"]},
        "zerotier": {"share": false, "files": ["identity-secret"]}
    }"#;
    const ALL: &[&str] = &["All vars are present and valid."];
    const MISSING: &[&str] = &["Missing secret vars:", "  - zerotier/identity-secret"];
    match machine {
        "alfrost" => vars_report(
            machine,
            1,
            &[
                "Missing secret vars:",
                "  - zerotier/identity-secret",
                "Unfixed secret vars:",
                "  - root-password/password-hash",
                "Invalid generators (outdated invalidation hash):",
                "  - wireguard",
            ],
            Ok(LIST),
        ),
        "cerberus" => vars_report(machine, 0, ALL, Ok("{}")),
        "mars" => join(
            CheckParser::new(machine).finish(Some(1)),
            parse_listing(LIST),
        ),
        "sol" => vars_report(machine, 0, &[ALL[0], "something new"], Ok(LIST)),
        "terra" => vars_report(
            machine,
            1,
            MISSING,
            Err("cannot list the generators: nix eval exited 1"),
        ),
        _ => vars_report(machine, 0, ALL, Ok(LIST)),
    }
}
