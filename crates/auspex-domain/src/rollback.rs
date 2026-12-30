//! Making an older generation of the system profile current: what is sent to the machine, and
//! how what it answers is read.
//!
//! The switch is `nixos-rebuild --rollback`'s, to a chosen number: `nix-env -p <profile>
//! --switch-generation N`, then `switch-to-configuration switch` under `systemd-run`, in a unit
//! of nixos-rebuild's name. The unit has **no `--pipe`**: its output goes to the journal, which
//! the script follows. With a pipe the switch writes to the ssh session, and dies half way
//! through when that is gone. (`nixos-rebuild-ng` drops `--pipe` on systemd 261 and later; here
//! it is dropped on every version.)
//!
//! **Nothing changes unless what was confirmed still holds.** On the machine, before anything:
//! no switch is running (nixos-rebuild's unit, clan's `clan-switch-*` and `clan-boot-*`), the
//! lock every `switch-to-configuration` takes can be had, the number still names the confirmed
//! store path, that system is there, the profile and `current-system` are what the dialog showed,
//! and the system's own pre-switch checks pass. The lock is held over the checks and `nix-env`.
//! **The switch takes it itself, so it is released just before**: a switch that another program
//! starts in that moment runs, and ours then fails with "Could not acquire lock" with the profile
//! already moved. A program that has set the profile and not yet started its unit is seen only
//! by the profile it moved.
//!
//! SIGHUP and SIGPIPE are ignored, and the whole script is one `{ … }` block, so a connection that
//! breaks neither stops it between the profile and the switch nor runs half of a script.

use crate::history::{PROFILES, RUN};
use crate::observe::StorePath;
use crate::text::single_quote;

/// The unit `nixos-rebuild` runs `switch-to-configuration` as.
pub const SWITCH_UNIT: &str = "nixos-rebuild-switch-to-configuration";

/// The file every `switch-to-configuration` locks, under `/run`.
pub const LOCK_NAME: &str = "nixos/switch-to-configuration.lock";

/// Where the unit leaves the status the switch ended with, under `/run`.
pub const RESULT_NAME: &str = "auspex-rollback.result";

/// What the script's marker lines start with.
const MARK: &str = "auspex_rollback=";

/// The script's `PATH` on a real machine: `$PATH` is the machine's own, expanded there.
const PRODUCT_PATH: &str = "/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:$PATH";

/// Where the script looks. What the product passes is [`Layout::product`]; a test runs the same
/// script over a temporary root. No field may hold a `'` or a `"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Where the system profile and its generation links are.
    pub profiles: String,
    /// Where `current-system` is.
    pub run: String,
    /// What a store path is prefixed with to be found: empty on a machine.
    pub root: String,
    /// The `PATH` the script sets.
    pub path: String,
}

impl Layout {
    /// A machine's own directories.
    #[must_use]
    pub fn product() -> Self {
        Self {
            profiles: PROFILES.to_owned(),
            run: RUN.to_owned(),
            root: String::new(),
            path: PRODUCT_PATH.to_owned(),
        }
    }
}

/// What was confirmed: the generation to make current, and what the machine was running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    /// The number in `system-N-link`.
    pub number: u64,
    /// The store path that link names.
    pub store: StorePath,
    /// What `/run/current-system` named when the question was asked.
    pub shown: StorePath,
    /// The generation the profile pointed at then.
    pub profile: u64,
    /// The system that generation is; not `shown` after a switch that failed.
    pub profile_store: StorePath,
}

/// The script sent on stdin to `/bin/sh -s` to make `chosen` current.
#[must_use]
pub fn rollback_script(layout: &Layout, chosen: &Chosen) -> String {
    let Layout {
        profiles,
        run,
        root,
        path,
    } = layout;
    let Chosen {
        number,
        store,
        shown,
        profile,
        profile_store,
    } = chosen;
    format!(
        "{{\n\
         trap '' HUP PIPE\n\
         PATH=\"{path}\"\n\
         export PATH\n\
         profiles={profiles}\n\
         run={run}\n\
         root={root}\n\
         number={number}\n\
         want={want}\n\
         shown={shown}\n\
         pnumber={profile}\n\
         pstore={profile_store}\n\
         unit={SWITCH_UNIT}\n\
         lockfile=\"$run/{LOCK_NAME}\"\n\
         result=\"$run/{RESULT_NAME}\"\n{BODY}}}\n",
        profiles = single_quote(profiles),
        run = single_quote(run),
        root = single_quote(root),
        want = single_quote(store.as_str()),
        shown = single_quote(shown.as_str()),
        profile_store = single_quote(profile_store.as_str()),
    )
}

/// clan's switch units, as `systemctl` patterns.
const SWITCH_UNITS: &str = "'clan-switch-*' 'clan-boot-*'";

const BODY: &str = r#"say() { printf '\nauspex_rollback=%s\n' "$1"; }
refuse() { say "$1"; exit 3; }
take() {
  command -v flock >/dev/null 2>&1 || refuse no-flock
  true >>"$lockfile" 2>/dev/null || refuse no-lock
  exec 9>>"$lockfile"
  flock -n 9 </dev/null || refuse busy
}
look() {
  units=$(systemctl list-units --all --plain --no-legend \
    --state=active,activating,deactivating,reloading \
    "$unit.service" 'clan-switch-*' 'clan-boot-*' 2>/dev/null </dev/null) || refuse no-units
  [ -z "$units" ] || refuse busy
  link="$profiles/system-$number-link"
  [ -L "$link" ] || refuse gone
  [ "$(readlink "$link")" = "$want" ] || refuse moved
  [ -x "$root$want/bin/switch-to-configuration" ] && [ -e "$root$want/nixos-version" ] || refuse missing
  [ "$(readlink "$profiles/system")" = "system-$pnumber-link" ] || refuse profile
  [ "$(readlink "$profiles/system-$pnumber-link")" = "$pstore" ] || refuse profile
  [ "$(readlink "$run/current-system")" = "$shown" ] || refuse changed
}
say start
[ "$(id -u)" = 0 ] || refuse not-root
[ -d "$run/systemd/system" ] || refuse no-systemd
mkdir -p "$run/nixos" 2>/dev/null </dev/null || refuse no-lock
take
look
exec 9>&-
NIXOS_NO_CHECK= "$root$want/bin/switch-to-configuration" check </dev/null || refuse inhibited
take
look
rm -f "$result" </dev/null || refuse no-lock
wrapper="$run/auspex-rollback.sh"
cat >"$wrapper" <<'AUSPEX_WRAPPER' || refuse no-lock
"$2" switch
status=$?
printf '%s %s\n' "$1" "$status" >"$3"
exit "$status"
AUSPEX_WRAPPER
nix-env -p "$profiles/system" --switch-generation "$number" </dev/null 9>&- || { say profile-failed; exit 4; }
say switching
exec 9>&-
NIXOS_INSTALL_BOOTLOADER=0
export NIXOS_INSTALL_BOOTLOADER
journalctl -f -n 0 -o cat -u "$unit.service" </dev/null &
follow=$!
systemd-run -E LOCALE_ARCHIVE -E NIXOS_INSTALL_BOOTLOADER -E NIXOS_NO_CHECK --collect \
  --no-ask-password --wait --quiet --same-dir --service-type=exec --unit="$unit" \
  /bin/sh "$wrapper" "$want" "$root$want/bin/switch-to-configuration" "$result" </dev/null
ran=$?
sleep 1
kill "$follow" 2>/dev/null
wait "$follow" 2>/dev/null
if [ -r "$result" ]; then
  read -r _ status <"$result"
  say "switched $status"
else
  say "not-run $ran"
fi
exit 0
"#;

/// The script that says what the machine runs, where its profile points, whether a switch is
/// under way and how the last one this program started ended. It changes nothing.
///
/// The lock is only tried when no switch unit runs, so that looking cannot make one of those
/// fail; a switch run by hand could still meet it for that instant.
#[must_use]
pub fn state_script(layout: &Layout) -> String {
    let Layout {
        profiles,
        run,
        root: _,
        path,
    } = layout;
    format!(
        "{{\n\
         PATH=\"{path}\"\n\
         export PATH\n\
         lockfile={lockfile}\n\
         if u=$(systemctl list-units --all --plain --no-legend \
         --state=active,activating,deactivating,reloading \
         '{SWITCH_UNIT}.service' {SWITCH_UNITS} 2>/dev/null); then\n\
         if [ -z \"$u\" ]; then units=idle; else units=busy; fi\n\
         else units=unknown; fi\n\
         lock=free\n\
         if [ \"$units\" = idle ] && [ -e \"$lockfile\" ]; then\n\
         flock -n \"$lockfile\" true 2>/dev/null || lock=held\n\
         fi\n\
         printf '\\nauspex_state=1\\n'\n\
         printf 'current=%s\\n' \"$(readlink {current})\"\n\
         printf 'profile=%s\\n' \"$(readlink {profile})\"\n\
         printf 'unit=%s\\n' \"$units\"\n\
         printf 'lock=%s\\n' \"$lock\"\n\
         printf 'result=%s\\n' \"$(cat {result} 2>/dev/null)\"\n\
         printf 'auspex_end=1\\n'\n\
         }}\n",
        lockfile = single_quote(&format!("{run}/{LOCK_NAME}")),
        current = single_quote(&format!("{run}/current-system")),
        profile = single_quote(&format!("{profiles}/system")),
        result = single_quote(&format!("{run}/{RESULT_NAME}")),
    )
}

/// Why the script changed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The login is not root.
    NotRoot,
    /// systemd is not running there, so the switch could not be kept apart from the ssh.
    NoSystemd,
    /// The switch's lock file could not be opened or written beside.
    NoLock,
    /// systemd could not be asked what runs.
    NoUnits,
    /// There is no `flock` to hold the switch's lock with.
    NoFlock,
    /// A switch or a rollback is under way.
    Busy,
    /// There is no link with that number any more.
    Gone,
    /// The number names another path now.
    Moved,
    /// The path's `switch-to-configuration` or `nixos-version` is not there.
    Missing,
    /// The profile points elsewhere than the dialog showed.
    Profile,
    /// The machine runs something else than the dialog showed.
    Changed,
    /// The system's pre-switch checks refuse a live switch.
    Inhibited,
}

impl Refusal {
    /// The words for the operator; every one says nothing was changed.
    #[must_use]
    pub fn words(self, number: u64) -> String {
        let why = match self {
            Self::NotRoot => {
                "the ssh login is not root, which a rollback needs (no sudo is used)".to_owned()
            }
            Self::NoSystemd => "systemd is not running on it".to_owned(),
            Self::NoLock => format!("/run/{LOCK_NAME} cannot be opened or locked on it"),
            Self::NoUnits => "systemd could not be asked whether a switch is running".to_owned(),
            Self::NoFlock => "it has no `flock` to hold the switch's lock with".to_owned(),
            Self::Busy => "a switch is under way on it (a deploy or another rollback)".to_owned(),
            Self::Gone => format!("generation {number} is not on the machine any more"),
            Self::Moved => {
                format!("generation {number} now names another system than the one confirmed")
            }
            Self::Missing => format!(
                "the system of generation {number} is gone from the store, or is not a NixOS \
                 system"
            ),
            Self::Profile => "its system profile no longer points where the dialog showed (a \
                              deploy or a rollback happened meanwhile)"
                .to_owned(),
            Self::Changed => {
                "it no longer runs what the dialog showed (someone deployed or rolled back \
                 meanwhile)"
                    .to_owned()
            }
            Self::Inhibited => format!(
                "the pre-switch checks of generation {number} refuse a live switch (or could not \
                 be run)"
            ),
        };
        format!("{why}; nothing was changed")
    }
}

/// One marker line of [`rollback_script`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// The script is running.
    Start,
    /// It changed nothing.
    Refused(Refusal),
    /// `nix-env` failed to move the profile.
    ProfileFailed,
    /// The profile is moved; `switch-to-configuration` is about to run.
    Switching,
    /// `switch-to-configuration` ended with this status.
    Switched(i32),
    /// The unit left no result: it was not started, or did not end. `systemd-run`'s status.
    NotRun(i32),
}

/// The marker of `line`, if it is one.
#[must_use]
pub fn parse_mark(line: &str) -> Option<Mark> {
    let value = line.strip_prefix(MARK)?;
    Some(match value {
        "start" => Mark::Start,
        "not-root" => Mark::Refused(Refusal::NotRoot),
        "no-systemd" => Mark::Refused(Refusal::NoSystemd),
        "no-lock" => Mark::Refused(Refusal::NoLock),
        "no-units" => Mark::Refused(Refusal::NoUnits),
        "no-flock" => Mark::Refused(Refusal::NoFlock),
        "profile" => Mark::Refused(Refusal::Profile),
        "inhibited" => Mark::Refused(Refusal::Inhibited),
        "busy" => Mark::Refused(Refusal::Busy),
        "gone" => Mark::Refused(Refusal::Gone),
        "moved" => Mark::Refused(Refusal::Moved),
        "missing" => Mark::Refused(Refusal::Missing),
        "changed" => Mark::Refused(Refusal::Changed),
        "profile-failed" => Mark::ProfileFailed,
        "switching" => Mark::Switching,
        other => match other.strip_prefix("not-run ") {
            Some(status) => Mark::NotRun(status.parse().ok()?),
            None => Mark::Switched(other.strip_prefix("switched ")?.parse().ok()?),
        },
    })
}

/// What [`state_script`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineState {
    /// `/run/current-system`.
    pub current: Option<StorePath>,
    /// The generation the system profile points at.
    pub profile: Option<u64>,
    /// A switch unit runs or the switch's lock is held, or neither could be asked.
    pub switching: bool,
    /// The system the last switch this program started was to, and the status it ended with.
    pub result: Option<(StorePath, i32)>,
}

/// Reads what [`state_script`] printed; `None` when it is cut off or not the script's.
#[must_use]
pub fn parse_state(stdout: &str) -> Option<MachineState> {
    let mut lines = stdout.lines();
    lines.find(|l| *l == "auspex_state=1")?;
    let current = lines.next()?.strip_prefix("current=")?;
    let profile = lines.next()?.strip_prefix("profile=")?;
    let unit = lines.next()?.strip_prefix("unit=")?;
    let lock = lines.next()?.strip_prefix("lock=")?;
    let result = lines.next()?.strip_prefix("result=")?;
    (lines.next()? == "auspex_end=1").then(|| MachineState {
        current: StorePath::new(current).ok(),
        profile: profile
            .rsplit('/')
            .next()
            .and_then(|n| n.strip_prefix("system-"))
            .and_then(|n| n.strip_suffix("-link"))
            .and_then(|n| n.parse().ok()),
        switching: unit != "idle" || lock != "free",
        result: result
            .split_once(' ')
            .and_then(|(path, status)| Some((StorePath::new(path).ok()?, status.parse().ok()?))),
    })
}
