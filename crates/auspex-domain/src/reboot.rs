//! What a reboot over ssh sends, and how its answer is read.
//!
//! Both scripts are constants: nothing is interpolated, so no machine name, target or config
//! value can change what a machine is asked to do. The process that runs them is
//! `auspex_effects::reboot`.

/// The prefix of the line that carries a machine's boot id.
pub const BOOT_ID_MARKER: &str = "auspex_boot_id=";

/// Prints the boot id behind [`BOOT_ID_MARKER`], then asks for the reboot.
///
/// `systemctl reboot` as root, else through `sudo -n`, which fails rather than prompt. Each command is tried once, and
/// the script's status is the one that asked.
///
/// The order is the contract. The marker is printed before anything is asked, so a run without it
/// asked for nothing: every step before it ends the script when it fails, the `printf` included
/// (a connection that is already gone must not reboot a machine auspex will call untouched).
pub const REBOOT_SCRIPT: &str = r#"PATH=/run/current-system/sw/bin:$PATH
export PATH
id=$(cat /proc/sys/kernel/random/boot_id) || exit 3
[ -n "$id" ] || exit 3
printf 'auspex_boot_id=%s\n' "$id" || exit 4
if [ "$(id -u)" = 0 ]; then
    systemctl reboot
else
    sudo -n systemctl reboot
fi
"#;

/// Prints the boot id behind [`BOOT_ID_MARKER`] and nothing else: what the wait asks.
pub const BOOT_ID_SCRIPT: &str = r#"PATH=/run/current-system/sw/bin:$PATH
export PATH
id=$(cat /proc/sys/kernel/random/boot_id) || exit 3
printf 'auspex_boot_id=%s\n' "$id"
"#;

/// The boot id in `stdout`: the first **whole** line behind [`BOOT_ID_MARKER`].
///
/// A line without its newline is not read, since a truncated id would differ from the whole one and look like a
/// new boot. What other lines say (a login banner) is ignored.
#[must_use]
pub fn parse_boot_id(stdout: &str) -> Option<&str> {
    stdout
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .filter_map(|line| line.trim_end_matches('\r').strip_prefix(BOOT_ID_MARKER))
        .find(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_marked_line_is_a_boot_id() {
        assert_eq!(
            parse_boot_id("welcome\nauspex_boot_id=abc-1\n"),
            Some("abc-1")
        );
        assert_eq!(parse_boot_id("auspex_boot_id=abc-1\r\n"), Some("abc-1"));
        assert_eq!(parse_boot_id("auspex_boot_id=abc"), None);
        assert_eq!(parse_boot_id("auspex_boot_id=\n"), None);
        assert_eq!(parse_boot_id("boot_id=abc\n"), None);
    }

    /// The reboot script asks once per branch, after the marker, and nothing is interpolated.
    #[test]
    fn the_reboot_script_marks_before_it_asks() {
        let marker = REBOOT_SCRIPT.find(BOOT_ID_MARKER).unwrap();
        let first = REBOOT_SCRIPT.find("systemctl").unwrap();
        assert!(marker < first);
        assert_eq!(REBOOT_SCRIPT.matches("systemctl reboot").count(), 2);
        assert!(REBOOT_SCRIPT.contains("sudo -n systemctl reboot"));
        assert!(!BOOT_ID_SCRIPT.contains("reboot"));
    }
}
