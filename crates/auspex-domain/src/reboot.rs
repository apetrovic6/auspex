//! What a reboot over ssh sends, and how its answer is read.
//!
//! Both scripts are constants: nothing is interpolated, so no machine name, target or config
//! value can change what a machine is asked to do. The process that runs them is
//! `auspex_effects::reboot`.

/// The prefix of the line that carries a machine's boot id.
pub const BOOT_ID_MARKER: &str = "auspex_boot_id=";

/// The script's status when it could not read the boot id, so it asked for nothing.
///
/// Neither `ssh`, a shell, `sudo` nor `systemctl` uses this or [`NO_MARKER_SENT`].
pub const NO_BOOT_ID: i32 = 90;

/// The script's status when it could not write its marker, so it asked for nothing.
pub const NO_MARKER_SENT: i32 = 91;

/// Prints the boot id behind [`BOOT_ID_MARKER`], then asks for the reboot.
///
/// `systemctl reboot` as root, else through `sudo -n`, which fails rather than prompt. Each is
/// tried once, and the script's status is the one that asked.
///
/// Only [`NO_BOOT_ID`] and [`NO_MARKER_SENT`] prove that nothing was asked. A missing marker does
/// not: the `printf` writes to a pipe the remote sshd holds, so it succeeds although the network
/// is already gone, and the script goes on.
///
/// **No test may ever run this, or [`BOOT_ID_SCRIPT`].** `/run/current-system/sw/bin` is first on
/// `PATH`, so on NixOS stubs on a private `PATH` are bypassed and the real `systemctl` and `sudo`
/// run.
pub const REBOOT_SCRIPT: &str = r#"PATH=/run/current-system/sw/bin:$PATH
export PATH
id=$(cat /proc/sys/kernel/random/boot_id) || exit 90
[ -n "$id" ] || exit 90
printf '\nauspex_boot_id=%s\n' "$id" || exit 91
if [ "$(id -u)" = 0 ]; then
    systemctl reboot
else
    sudo -n systemctl reboot
fi
"#;

/// Prints the boot id behind [`BOOT_ID_MARKER`] and nothing else: what is read before the reboot
/// and asked while waiting. Read-only, and **no test may run it** (see [`REBOOT_SCRIPT`]).
pub const BOOT_ID_SCRIPT: &str = r#"PATH=/run/current-system/sw/bin:$PATH
export PATH
id=$(cat /proc/sys/kernel/random/boot_id) || exit 90
printf '\nauspex_boot_id=%s\n' "$id"
"#;

/// The boot id in `stdout`: the **last whole** line behind [`BOOT_ID_MARKER`] that has a UUID.
///
/// A line without its newline is not read. Startup files print before the script does, so the
/// script's own line is the last one.
#[must_use]
pub fn parse_boot_id(stdout: &str) -> Option<&str> {
    stdout
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .filter_map(|line| line.trim_end_matches('\r').strip_prefix(BOOT_ID_MARKER))
        .rfind(|id| is_uuid(id))
}

/// The form of `/proc/sys/kernel/random/boot_id`: 8-4-4-4-12 hex digits.
fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0f8e1c2a-1111-4222-8333-944455556666";
    const OTHER: &str = "ffffffff-0000-4000-8000-000000000000";

    #[test]
    fn the_last_whole_marked_uuid_is_the_boot_id() {
        let line = |id: &str| format!("auspex_boot_id={id}\n");
        let id = |s: &str| parse_boot_id(s).map(str::to_owned);
        assert_eq!(id(&format!("welcome\n{}", line(ID))).as_deref(), Some(ID));
        assert_eq!(id(&format!("auspex_boot_id={ID}\r\n")).as_deref(), Some(ID));
        // A banner that prints a marker of its own comes first.
        assert_eq!(id(&(line(OTHER) + &line(ID))).as_deref(), Some(ID));
        assert_eq!(
            id(&(line(ID) + "auspex_boot_id=junk\n")).as_deref(),
            Some(ID)
        );
        for bad in [
            format!("auspex_boot_id={ID}"),
            format!("welcome auspex_boot_id={ID}\n"),
            format!("boot_id={ID}\n"),
            line(""),
            line("abc-1"),
            line(&ID[..35]),
            line(&ID.replace('-', "0")),
            line(&ID.replace('f', "g")),
        ] {
            assert_eq!(parse_boot_id(&bad), None, "{bad:?}");
        }
    }

    /// The scripts, to the byte: every step before the reboot ends the script when it fails, the
    /// marker is on a line of its own, and nothing is interpolated.
    #[test]
    fn the_scripts_are_exactly_these() {
        assert_eq!(
            REBOOT_SCRIPT,
            "PATH=/run/current-system/sw/bin:$PATH\n\
             export PATH\n\
             id=$(cat /proc/sys/kernel/random/boot_id) || exit 90\n\
             [ -n \"$id\" ] || exit 90\n\
             printf '\\nauspex_boot_id=%s\\n' \"$id\" || exit 91\n\
             if [ \"$(id -u)\" = 0 ]; then\n    systemctl reboot\n\
             else\n    sudo -n systemctl reboot\nfi\n"
        );
        assert_eq!(
            BOOT_ID_SCRIPT,
            "PATH=/run/current-system/sw/bin:$PATH\n\
             export PATH\n\
             id=$(cat /proc/sys/kernel/random/boot_id) || exit 90\n\
             printf '\\nauspex_boot_id=%s\\n' \"$id\"\n"
        );
        assert_eq!((NO_BOOT_ID, NO_MARKER_SENT), (90, 91));
    }
}
