//! What an update would stop, restart, reload and start: the new system's
//! `switch-to-configuration dry-activate`, run on the target.
//!
//! Here are the two scripts sent to the machine, the reader of what it prints, and which units
//! are worth a second look. The processes are `auspex_effects::dryrun`.
//!
//! The wording of the lines is that of `switch-to-configuration-ng` in nixpkgs 26.11
//! (`pkgs/by-name/sw/switch-to-configuration-ng/src/main.rs`), which the Perl script of 25.05
//! (`nixos/modules/system/activation/switch-to-configuration.pl`) writes the same way.

use crate::fleet::Target;
use crate::observe::StorePath;
use crate::text::sanitize_line;

/// The one action ever asked of the new system's script.
pub const DRY_ACTIVATE: &str = "dry-activate";

/// How long the dry run may take on the target, in seconds. The limit is enforced **there**:
/// a command over ssh with no terminal outlives the ssh that started it.
pub const REMOTE_LIMIT_SECONDS: u64 = 120;

/// The line before the script's own output: what a login shell printed first is not the answer.
pub const MARKER: &str = "auspex_dry_run";

/// The script's status when the system, or its switch script, is not on the machine.
pub const NOT_THERE: i32 = 92;

/// The script's status when root cannot be had without a password prompt.
pub const NO_ROOT: i32 = 93;

/// `timeout`'s status when the dry run passed [`REMOTE_LIMIT_SECONDS`].
pub const REMOTE_TIMED_OUT: i32 = 124;

/// Asks only whether root can be had, before anything is copied. **No test may run it**: the
/// `PATH` it sets puts the real `sudo` first on NixOS.
pub const ROOT_CHECK_SCRIPT: &str = r#"PATH=/run/current-system/sw/bin:$PATH
export PATH
if [ "$(id -u)" != 0 ]; then
    sudo -n true || exit 93
fi
"#;

/// The dry run of `system`, which is all this interpolates: a validated store path, whose
/// characters cannot end the quotes. **No test may run it.**
#[must_use]
pub fn dry_run_script(system: &StorePath) -> String {
    let system = system.as_str();
    format!(
        r#"PATH=/run/current-system/sw/bin:$PATH
export PATH
s='{system}'
if [ "$(id -u)" = 0 ]; then
    as_root=
else
    sudo -n true || exit {NO_ROOT}
    as_root='sudo -n'
fi
[ -x "$s/bin/switch-to-configuration" ] || exit {NOT_THERE}
printf '\n{MARKER}\n' || exit 91
exec $as_root timeout --kill-after=10 {REMOTE_LIMIT_SECONDS} "$s/bin/switch-to-configuration" {DRY_ACTIVATE} 2>&1
"#
    )
}

/// Which of `paths` the machine does **not** have, one a line: asked in one command, so that
/// the disk check does not count again what a preview (or anything else) already copied there.
/// **No test may run it.**
#[must_use]
pub fn invalid_paths_script<'a>(paths: impl Iterator<Item = &'a StorePath>) -> String {
    let mut script = "PATH=/run/current-system/sw/bin:$PATH\nexport PATH\n\
         xargs nix-store --check-validity --print-invalid <<'AUSPEX_PATHS'\n"
        .to_owned();
    for path in paths {
        script.push_str(path.as_str());
        script.push('\n');
    }
    script.push_str("AUSPEX_PATHS\n");
    script
}

/// The argv (after the program) of the copy to the machine, as `clan machines update` makes it.
///
/// `nix copy --to ssh-ng://[user@]host --no-check-sigs --substitute-on-destination <system>`.
/// The last flag, which clan does not pass, lets the machine fetch from its caches what would
/// otherwise be sent from here. The port and every other ssh option travel in `NIX_SSHOPTS`.
#[must_use]
pub fn copy_argv(target: &Target, system: &StorePath) -> Vec<String> {
    let destination = target.destination();
    let (user, host) = destination
        .rsplit_once('@')
        .map_or((None, destination.as_str()), |(u, h)| (Some(u), h));
    // An IPv6 address is bracketed in a URL.
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let user = user.map(|u| format!("{u}@")).unwrap_or_default();
    vec![
        "copy".to_owned(),
        "--to".to_owned(),
        format!("ssh-ng://{user}{host}"),
        "--no-check-sigs".to_owned(),
        "--substitute-on-destination".to_owned(),
        system.as_str().to_owned(),
    ]
}

/// What happens to a group of units, in the order the groups are shown: what goes away first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// Stopped.
    Stop,
    /// Stopped and started again.
    Restart,
    /// Told to read its configuration again.
    Reload,
    /// Started.
    Start,
    /// Changed, and left as it is.
    NotStopped,
}

impl Change {
    /// The group's heading.
    #[must_use]
    pub const fn heading(self) -> &'static str {
        match self {
            Self::Stop => "would stop",
            Self::Restart => "would restart",
            Self::Reload => "would reload",
            Self::Start => "would start",
            Self::NotStopped => "changed, but would NOT stop",
        }
    }

    /// How the script's line begins.
    const fn prefix(self) -> &'static str {
        match self {
            Self::Stop => "would stop the following units: ",
            Self::Restart => "would restart the following units: ",
            Self::Reload => "would reload the following units: ",
            Self::Start => "would start the following units: ",
            Self::NotStopped => "would NOT stop the following changed units: ",
        }
    }

    const ALL: [Self; 5] = [
        Self::Stop,
        Self::Restart,
        Self::Reload,
        Self::Start,
        Self::NotStopped,
    ];
}

/// Why losing `unit`, even for a moment, matters. Only said; it asks for nothing more.
#[must_use]
pub fn mark(unit: &str) -> Option<&'static str> {
    let name = unit.rsplit_once('.').map_or(unit, |(name, _)| name);
    let base = name.split_once('@').map_or(name, |(base, _)| base);
    Some(match base {
        "sshd" => "your way in",
        "systemd-networkd" | "NetworkManager" | "network-setup" | "dhcpcd" => "the network",
        "wpa_supplicant" | "iwd" => "wireless network",
        "network-addresses" => "an interface's addresses",
        "firewall" | "nftables" => "the firewall",
        "systemd-resolved" => "name resolution",
        "tailscaled" | "wireguard" | "wg-quick" | "openvpn" | "zerotierone" | "nebula"
        | "netbird" => "a VPN",
        "k3s" | "kubelet" | "rke2-server" | "rke2-agent" => "Kubernetes on this machine",
        "docker" => "containers",
        "display-manager" => "ends the desktop session",
        // Units named for what they are: `openvpn-office`, `wireguard-wg0`, `nebula@home`.
        _ if ["wireguard-", "wg-quick-", "openvpn-", "nebula-", "netbird-"]
            .iter()
            .any(|p| base.starts_with(p)) =>
        {
            "a VPN"
        }
        _ if base.starts_with("network-addresses-") => "an interface's addresses",
        _ => return None,
    })
}

/// What the dry run said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DryRun {
    /// The units by what would happen to them, in [`Change`]'s order; no empty group.
    pub groups: Vec<(Change, Vec<String>)>,
    /// systemd itself would be restarted.
    pub systemd: bool,
    /// Every line that is none of the above, sanitised.
    pub other: Vec<String>,
}

/// Lines the script always or harmlessly writes, which say nothing about a unit.
const RAN: &str = "would activate the configuration...";
/// What the script says besides the lists, looked for inside a line too.
const PHRASES: [&str; 3] = [RAN, "would restart systemd", "would stop swap device: "];
const NOTHING_CHECKED: &str = "Not checking switch inhibitors (action = dry-activate)";

/// Reads the output of a dry run that exited 0. `None` when it never said it would activate the
/// configuration: without that line, no list of units is not "no units".
#[must_use]
pub fn parse<S: AsRef<str>>(lines: &[S]) -> Option<DryRun> {
    let mut run = DryRun::default();
    let mut units: [Vec<String>; 5] = Default::default();
    let mut ran = false;
    for line in lines {
        let line = sanitize_line(line.as_ref());
        let line = line.trim_end();
        if line.is_empty() || line == NOTHING_CHECKED {
            continue;
        }
        // A line glued to output with no newline of its own is still found, and what was in
        // front of it kept.
        let at = PHRASES
            .into_iter()
            .chain(Change::ALL.map(Change::prefix))
            .filter_map(|p| line.find(p))
            .min()
            .unwrap_or(0);
        let (before, line) = line.split_at(at);
        if !before.is_empty() {
            run.other.push(before.trim_end().to_owned());
        }
        if line == RAN {
            ran = true;
        } else if line == "would restart systemd" {
            run.systemd = true;
        } else if let Some(device) = line.strip_prefix("would stop swap device: ") {
            units[Change::Stop as usize].push(format!("swap {device}"));
        } else if let Some((change, list)) = Change::ALL
            .iter()
            .find_map(|c| Some((*c, line.strip_prefix(c.prefix())?)))
        {
            units[change as usize].extend(list.split(", ").map(str::to_owned));
        } else {
            run.other.push(line.to_owned());
        }
    }
    run.groups = Change::ALL
        .into_iter()
        .zip(units)
        .filter(|(_, units)| !units.is_empty())
        .collect();
    ran.then_some(run)
}

/// The preview as the view shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// What the line is, for its colour.
    pub kind: LineKind,
    /// The words.
    pub text: String,
}

/// What a [`Line`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// A group's heading.
    Heading,
    /// A unit.
    Unit,
    /// A unit that is marked.
    Marked,
    /// A line of the script's auspex does not know.
    Other,
    /// Auspex's own remark.
    Note,
}

/// What the dry run cannot list, said with every preview.
pub const NOT_LISTED: &str = "not listed: user units; what only a reboot brings in (a new kernel, initrd or kernel \
     parameters); services that restart because a secret changed under sysusers or userborn";

impl DryRun {
    /// The lines of the preview, the stops and restarts first.
    #[must_use]
    pub fn lines(&self) -> Vec<Line> {
        let line = |kind, text: String| Line { kind, text };
        let mut lines = Vec::new();
        if self.systemd {
            lines.push(line(LineKind::Marked, "would restart systemd".to_owned()));
        }
        for (change, units) in &self.groups {
            lines.push(line(
                LineKind::Heading,
                format!("{} ({})", change.heading(), units.len()),
            ));
            // Within a group, the marked ones first: they are not to be scrolled for.
            let (marked, rest): (Vec<_>, Vec<_>) = units.iter().partition(|u| mark(u).is_some());
            lines.extend(marked.into_iter().map(|u| {
                let why = mark(u).unwrap_or_default();
                line(LineKind::Marked, format!("! {u}  ({why})"))
            }));
            lines.extend(
                rest.into_iter()
                    .map(|u| line(LineKind::Unit, format!("  {u}"))),
            );
        }
        if self.groups.is_empty() && !self.systemd {
            lines.push(line(
                LineKind::Note,
                if self.other.is_empty() {
                    "no unit would be stopped, restarted, reloaded or started"
                } else {
                    "no list of units was printed; read what was, below"
                }
                .to_owned(),
            ));
        }
        if !self.other.is_empty() {
            lines.push(line(LineKind::Heading, "also printed".to_owned()));
            lines.extend(
                self.other
                    .iter()
                    .map(|t| line(LineKind::Other, format!("  {t}"))),
            );
        }
        lines.push(line(LineKind::Note, NOT_LISTED.to_owned()));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEM: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-sol-26.11";

    /// The scripts, to the byte: what is run as root on a machine.
    #[test]
    fn the_scripts_are_exactly_these() {
        assert_eq!(DRY_ACTIVATE, "dry-activate");
        assert_eq!(
            ROOT_CHECK_SCRIPT,
            "PATH=/run/current-system/sw/bin:$PATH\nexport PATH\n\
             if [ \"$(id -u)\" != 0 ]; then\n    sudo -n true || exit 93\nfi\n"
        );
        assert_eq!(
            dry_run_script(&StorePath::new(SYSTEM).unwrap()),
            format!(
                "PATH=/run/current-system/sw/bin:$PATH\nexport PATH\ns='{SYSTEM}'\n\
                 if [ \"$(id -u)\" = 0 ]; then\n    as_root=\nelse\n    sudo -n true || exit 93\n    \
                 as_root='sudo -n'\nfi\n\
                 [ -x \"$s/bin/switch-to-configuration\" ] || exit 92\n\
                 printf '\\nauspex_dry_run\\n' || exit 91\n\
                 exec $as_root timeout --kill-after=10 120 \"$s/bin/switch-to-configuration\" \
                 dry-activate 2>&1\n"
            )
        );
        assert_eq!((NOT_THERE, NO_ROOT, REMOTE_TIMED_OUT), (92, 93, 124));
    }

    #[test]
    fn the_copy_names_the_machine_as_a_url() {
        let system = StorePath::new(SYSTEM).unwrap();
        for (target, url) in [
            ("root@sol.example", "ssh-ng://root@sol.example"),
            ("sol.example:2222", "ssh-ng://sol.example"),
            ("root@fd00::1", "ssh-ng://root@[fd00::1]"),
        ] {
            assert_eq!(
                copy_argv(&Target::parse(target).unwrap(), &system),
                [
                    "copy",
                    "--to",
                    url,
                    "--no-check-sigs",
                    "--substitute-on-destination",
                    SYSTEM
                ],
                "{target}"
            );
        }
    }

    #[test]
    fn a_store_path_cannot_leave_its_quotes() {
        for bad in ["'", "$(reboot)", " ", "\n", "`"] {
            assert!(StorePath::new(format!("{SYSTEM}{bad}")).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_lines_become_groups_with_what_goes_away_first() {
        let run = parse(&[
            "Not checking switch inhibitors (action = dry-activate)",
            "would stop the following units: a.service, sshd.service",
            "would NOT stop the following changed units: getty@tty1.service",
            "would stop swap device: /dev/sda2",
            "would activate the configuration...",
            "would restart systemd",
            "would reload the following units: dbus.service",
            "would restart the following units: nginx.service, tailscaled.service",
            "would start the following units: b.timer",
        ])
        .unwrap();
        assert!(run.systemd && run.other.is_empty());
        let got: Vec<String> = run.lines().into_iter().map(|l| l.text).collect();
        assert_eq!(
            got,
            [
                "would restart systemd",
                "would stop (3)",
                "! sshd.service  (your way in)",
                "  a.service",
                "  swap /dev/sda2",
                "would restart (2)",
                "! tailscaled.service  (a VPN)",
                "  nginx.service",
                "would reload (1)",
                "  dbus.service",
                "would start (1)",
                "  b.timer",
                "changed, but would NOT stop (1)",
                "  getty@tty1.service",
                NOT_LISTED,
            ]
        );
    }

    #[test]
    fn no_line_about_units_is_said_as_that_and_only_after_the_script_ran() {
        let nothing = parse(&[RAN]).unwrap();
        assert_eq!(
            nothing.lines()[0].text,
            "no unit would be stopped, restarted, reloaded or started"
        );
        // Silence, or a list cut off before the script got that far, is not an answer.
        assert_eq!(parse::<&str>(&[]), None);
        assert_eq!(parse(&["would stop the following units: a.service"]), None);
    }

    #[test]
    fn a_line_it_does_not_know_is_shown_and_never_reads_as_nothing() {
        let run = parse(&[
            "updating users...",
            RAN,
            "would restart the following user units: x.service",
            "would frobnicate\u{1b}[2J",
        ])
        .unwrap();
        assert_eq!(run.groups, Vec::new());
        assert_eq!(run.other.len(), 3);
        assert!(run.other.iter().all(|l| !l.contains('\u{1b}')));
        let got: Vec<String> = run.lines().into_iter().map(|l| l.text).collect();
        assert_eq!(got[0], "no list of units was printed; read what was, below");
        assert!(got.contains(&"  updating users...".to_owned()));
    }

    #[test]
    fn a_unit_name_with_an_escape_is_sanitised() {
        let run = parse(&[
            RAN,
            "would stop the following units: \u{1b}]0;x\u{7}.service",
        ])
        .unwrap();
        assert!(
            run.groups[0]
                .1
                .iter()
                .all(|u| !u.contains(['\u{1b}', '\u{7}']))
        );
    }

    #[test]
    fn the_units_that_can_cut_the_operator_off_are_marked() {
        for unit in [
            "sshd.service",
            "sshd@1.service",
            "sshd.socket",
            "systemd-networkd.service",
            "NetworkManager.service",
            "firewall.service",
            "nftables.service",
            "tailscaled.service",
            "wireguard-wg0.service",
            "wg-quick-wg0.service",
            "openvpn-office.service",
            "nebula@home.service",
            "k3s.service",
            "kubelet.service",
            "docker.service",
            "docker.socket",
            "display-manager.service",
            "network-addresses-eth0.service",
        ] {
            assert!(mark(unit).is_some(), "{unit}");
        }
        for unit in [
            "nginx.service",
            "systemd-networkd-wait-online.service",
            "docker-prune.timer",
            "sshd-keygen.service",
        ] {
            assert_eq!(mark(unit), None, "{unit}");
        }
    }

    #[test]
    fn the_resolver_is_marked() {
        assert!(mark("systemd-resolved.service").is_some());
    }

    #[test]
    fn a_line_glued_to_other_output_is_still_read() {
        let run = parse(&[
            "would activate the configuration...",
            "updatingwould restart the following units: sshd.service",
        ])
        .unwrap();
        assert_eq!(
            run.groups,
            [(Change::Restart, vec!["sshd.service".to_owned()])]
        );
        assert_eq!(run.other, ["updating"]);
    }

    #[test]
    fn what_is_never_listed_is_said() {
        for words in ["user units", "secret changed under sysusers or userborn"] {
            assert!(NOT_LISTED.contains(words), "{words}");
        }
    }

    #[test]
    fn the_validity_question_is_one_command_over_the_paths() {
        let path = StorePath::new(SYSTEM).unwrap();
        let script = invalid_paths_script([&path].into_iter());
        assert_eq!(
            script
                .matches("nix-store --check-validity --print-invalid")
                .count(),
            1
        );
        assert!(script.ends_with(&format!("<<'AUSPEX_PATHS'\n{SYSTEM}\nAUSPEX_PATHS\n")));
    }
}
