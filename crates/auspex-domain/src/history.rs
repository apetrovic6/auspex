//! A machine's history: the timeline from the local action log, and the system generations read
//! from the machine.
//!
//! The generations script is constant and read-only: shell builtins, `readlink`, `stat`, `date`
//! and `sort` (all present on NixOS and macOS), no `nix-env`, no root. What it prints is outside
//! text: a marker line, `key=value` lines, at most [`MAX_GENERATIONS`] `g=` lines and an end
//! line. An answer without the end line, or with fewer `g=` lines than it announced, is
//! **incomplete**, never a shorter list.

use crate::observe::StorePath;
use crate::text::{sanitize_line, single_quote};

/// How many generations are listed; older ones are counted, not shown.
pub const MAX_GENERATIONS: usize = 100;

/// The longest version or revision shown, in characters.
const MAX_FIELD: usize = 64;

/// Where the system profile and its generation links are.
pub(crate) const PROFILES: &str = "/nix/var/nix/profiles";

/// Where `current-system` and `booted-system` are.
pub(crate) const RUN: &str = "/run";

/// The script sent on stdin to `/bin/sh -s`.
#[must_use]
pub fn generations_script() -> String {
    generations_script_at(PROFILES, RUN)
}

/// [`generations_script`] over other directories: what the product passes is constant, and a
/// test runs the same script over a temporary one.
#[must_use]
pub fn generations_script_at(profiles: &str, run: &str) -> String {
    format!(
        "PATH=/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:$PATH\n\
         export PATH\n\
         dir={dir}\n\
         run={run}\n\
         max={MAX_GENERATIONS}\n{BODY}",
        dir = single_quote(profiles),
        run = single_quote(run),
    )
}

const BODY: &str = r#"tab=$(printf '\t')
link() { if [ -L "$1" ]; then readlink "$1" 2>/dev/null; fi; }
if stat -c %Y / >/dev/null 2>&1; then mtime() { stat -c %Y "$1" 2>/dev/null; }
else mtime() { stat -f %m "$1" 2>/dev/null; }; fi
printf 'auspex_generations=1\n'
printf 'now=%s\n' "$(date +%s)"
if [ -e "$dir" ] && { [ ! -r "$dir" ] || [ ! -x "$dir" ]; }; then printf 'unreadable=1\n'; fi
printf 'profile=%s\n' "$(link "$dir/system")"
printf 'current=%s\n' "$(link "$run/current-system")"
printf 'booted=%s\n' "$(link "$run/booted-system")"
numbers=
total=0
for l in "$dir"/system-*-link; do
  [ -L "$l" ] || continue
  n=${l##*/system-}
  n=${n%-link}
  case $n in ''|*[!0-9]*) continue ;; esac
  numbers="$numbers$n
"
  total=$((total + 1))
done
printf 'total=%s\n' "$total"
printf '%s' "$numbers" | sort -rn | {
  i=0
  while [ "$i" -lt "$max" ] && IFS= read -r n; do
    i=$((i + 1))
    l="$dir/system-$n-link"
    version=
    for f in "$l/nixos-version" "$l/darwin-version"; do
      if [ -f "$f" ] && [ -r "$f" ]; then IFS= read -r version < "$f"; break; fi
    done
    revision=
    for f in "$l/darwin-version.json" "$l/sw/bin/nixos-version"; do
      [ -f "$f" ] && [ -r "$f" ] || continue
      j=0
      line=
      while [ "$j" -lt 200 ] && { IFS= read -r line || [ -n "$line" ]; }; do
        j=$((j + 1))
        case $line in
          *'"configurationRevision":'*)
            rest=${line#*'"configurationRevision":'}
            rest=${rest# }
            case $rest in
              '"'*) rest=${rest#?}; revision=${rest%%'"'*}; break ;;
            esac ;;
        esac
        line=
      done < "$f"
      [ -z "$revision" ] || break
    done
    case "$version$revision" in *"$tab"*) version=; revision= ;; esac
    present=0
    if [ -d "$l" ]; then present=1; fi
    printf 'g=%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$n" "$(mtime "$l")" "$(link "$l")" "$version" "$revision" "$(link "$l/kernel")" "$(link "$l/initrd")" "$present"
  done
}
printf 'auspex_end=1\n'
"#;

/// One generation of the system profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemGeneration {
    /// The number in `system-N-link`.
    pub number: u64,
    /// The link's own time, in seconds since the epoch, by the machine's clock.
    pub made: Option<i64>,
    /// What the link names; `None` when that is not a store path.
    pub store: Option<StorePath>,
    /// The first line of its `nixos-version` or `darwin-version`, made safe.
    pub version: Option<String>,
    /// Its `configurationRevision`, made safe.
    pub revision: Option<String>,
    /// What its `kernel` link names, as the probe reads the booted one.
    pub kernel: Option<StorePath>,
    /// What its `initrd` link names.
    pub initrd: Option<StorePath>,
    /// Whether the system is still there: a link may outlive what it names.
    pub present: bool,
}

/// What the machine said about its system profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generations {
    /// Newest number first, at most [`MAX_GENERATIONS`].
    pub list: Vec<SystemGeneration>,
    /// How many older ones are not in the list.
    pub older: u64,
    /// The generation the system profile points at.
    pub profile: Option<u64>,
    /// `/run/current-system`.
    pub current: Option<StorePath>,
    /// `/run/booted-system`; `None` on darwin.
    pub booted: Option<StorePath>,
    /// The machine's clock when it answered, in seconds since the epoch.
    pub now: Option<i64>,
    /// How far the machine's clock is ahead of this one, in seconds, when that is enough to
    /// matter. Set by whoever asked: the parser does not know the time.
    pub clock_ahead: Option<i64>,
}

/// How far a clock may differ before it is said.
pub const CLOCK_TOLERANCE_SECONDS: i64 = 120;

impl Generations {
    /// Fills [`Generations::clock_ahead`] from the local time.
    pub fn compare_clock(&mut self, local_now: i64) {
        self.clock_ahead = self
            .now
            .map(|now| now.saturating_sub(local_now))
            .filter(|d| d.unsigned_abs() > CLOCK_TOLERANCE_SECONDS.unsigned_abs());
    }
}

const INCOMPLETE: &str = "the answer is incomplete (cut off)";
const UNREADABLE: &str = "the answer is not one auspex can read";

fn field(text: &str) -> Option<String> {
    let text: String = sanitize_line(text).chars().take(MAX_FIELD).collect();
    (!text.is_empty()).then_some(text)
}

fn number(text: &str) -> Result<u64, &'static str> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UNREADABLE);
    }
    text.parse().map_err(|_| UNREADABLE)
}

fn seconds(text: &str) -> Option<i64> {
    // Up to the year 9999: more is not a time.
    number(text)
        .ok()
        .and_then(|n| i64::try_from(n).ok())
        .filter(|n| *n <= 253_402_300_799)
}

fn generation(value: &str) -> Result<SystemGeneration, &'static str> {
    let mut parts = value.split('\t');
    let (
        Some(n),
        Some(made),
        Some(store),
        Some(version),
        Some(revision),
        Some(kernel),
        Some(initrd),
        Some(present),
        None,
    ) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    )
    else {
        return Err(UNREADABLE);
    };
    Ok(SystemGeneration {
        number: number(n)?,
        made: seconds(made),
        store: StorePath::new(store).ok(),
        version: field(version),
        revision: field(revision),
        kernel: StorePath::new(kernel).ok(),
        initrd: StorePath::new(initrd).ok(),
        present: match present {
            "1" => true,
            "0" => false,
            _ => return Err(UNREADABLE),
        },
    })
}

/// `system-42-link`, or the same with a directory before it.
fn profile_number(target: &str) -> Option<u64> {
    let name = target.rsplit('/').next()?;
    number(name.strip_prefix("system-")?.strip_suffix("-link")?).ok()
}

/// Reads what [`generations_script`] printed. Lines before the marker (a login banner) are
/// skipped.
///
/// # Errors
///
/// One line: the answer is cut off, or not the script's.
pub fn parse_generations(stdout: &str) -> Result<Generations, String> {
    let mut lines = stdout.split('\n');
    if !lines.any(|l| l == "auspex_generations=1") {
        return Err(UNREADABLE.to_owned());
    }
    let mut out = Generations {
        list: Vec::new(),
        older: 0,
        profile: None,
        current: None,
        booted: None,
        now: None,
        clock_ahead: None,
    };
    let mut total = None;
    for line in lines {
        let (key, value) = line.split_once('=').ok_or(INCOMPLETE)?;
        match key {
            "now" => out.now = seconds(value),
            "unreadable" => return Err("this login cannot read the profiles".to_owned()),
            "profile" => out.profile = profile_number(value),
            "current" => out.current = StorePath::new(value).ok(),
            "booted" => out.booted = StorePath::new(value).ok(),
            "total" => total = Some(number(value)?),
            "g" => {
                if out.list.len() >= MAX_GENERATIONS {
                    return Err(UNREADABLE.to_owned());
                }
                let g = generation(value)?;
                if out.list.last().is_some_and(|last| last.number <= g.number) {
                    return Err(UNREADABLE.to_owned());
                }
                out.list.push(g);
            }
            "auspex_end" if value == "1" => {
                let total = total.ok_or(INCOMPLETE)?;
                let listed = out.list.len() as u64;
                if listed != total.min(MAX_GENERATIONS as u64) {
                    return Err(INCOMPLETE.to_owned());
                }
                out.older = total - listed;
                return Ok(out);
            }
            _ => return Err(UNREADABLE.to_owned()),
        }
    }
    Err(INCOMPLETE.to_owned())
}

/// What kind of action a timeline row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An update.
    Deploy,
    /// A build.
    Build,
    /// A reboot.
    Reboot,
    /// A rollback.
    Rollback,
    /// A freeze.
    Freeze,
    /// An unfreeze.
    Unfreeze,
}

/// How it ended; `None` in [`Entry::result`] while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// It worked.
    Succeeded,
    /// It failed.
    Failed,
    /// The operator stopped it.
    Cancelled,
    /// It took too long.
    TimedOut,
    /// auspex stopped before it knew.
    Interrupted,
}

impl Ended {
    /// Whether the timeline marks it as a failure.
    #[must_use]
    pub const fn is_failure(self) -> bool {
        matches!(self, Self::Failed | Self::TimedOut | Self::Interrupted)
    }
}

/// One row of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// What was done.
    pub kind: Kind,
    /// When it began, seconds since the epoch.
    pub started: i64,
    /// When it ended.
    pub finished: Option<i64>,
    /// How it ended.
    pub result: Option<Ended>,
    /// The operator.
    pub who: String,
    /// The host it was done from.
    pub host: String,
    /// The fleet commit, when known.
    pub commit: Option<String>,
    /// Whether that tree had uncommitted changes, when known.
    pub dirty: Option<bool>,
    /// The system the machine ran after this deploy, when it said.
    pub system: Option<StorePath>,
    /// The size of that system's closure in bytes, when it was known.
    pub closure_bytes: Option<u64>,
}

/// The newest rows of the log for one machine, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeline {
    /// The rows.
    pub entries: Vec<Entry>,
    /// There are older rows than these.
    pub older: bool,
}

/// How many rows the timeline shows.
pub const TIMELINE_ROWS: usize = 100;

/// The generations `entry` made, by number. Never by time.
///
/// Those with its store path, or, for a row without one, those built from its commit (a clean
/// one). A path no listed generation has means the generation is not listed, so the commit is
/// not asked then.
#[must_use]
pub fn made_by(entry: &Entry, generations: &Generations) -> Vec<u64> {
    if entry.kind != Kind::Deploy {
        return Vec::new();
    }
    let numbers = |same: &dyn Fn(&SystemGeneration) -> bool| -> Vec<u64> {
        generations
            .list
            .iter()
            .filter(|g| same(g))
            .map(|g| g.number)
            .collect()
    };
    if let Some(system) = &entry.system {
        return numbers(&|g| g.store.as_ref() == Some(system));
    }
    // A dirty tree's commit names many different systems, and a tree of unknown state may have
    // been dirty.
    if entry.dirty != Some(false) {
        return Vec::new();
    }
    numbers(&|g| entry.commit.is_some() && g.revision == entry.commit)
}

/// `2026-12-01 09:30Z`.
#[must_use]
pub fn utc(seconds: i64) -> String {
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}Z",
        rest / 3600,
        rest / 60 % 60
    )
}
