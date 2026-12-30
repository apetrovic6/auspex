//! What a dry activation may run on the machine besides listing units, judged **before**
//! anything is copied there.
//!
//! `switch-to-configuration dry-activate` also runs the new system's pre-switch checks and every
//! activation snippet that says it supports a dry run, as root. Saying so is no promise: clan's
//! `password-store` and `age` secret modules mark their installers that way, and those replace
//! the machine's live secrets. So this is an allow list, by heading **and** content, of the text
//! nixpkgs and sops-nix generate. Anything else, and anything that does not read as expected,
//! means no preview.

use crate::observe::StorePath;
use crate::text::sanitize_line;

const HEADING: &str = "#### Activation script snippet ";
const CHECK_HEADING: &str = "# pre-switch check ";
const UNREADABLE: &str = "its dry-activate script is not in a form auspex knows";
const UNREADABLE_CHECKS: &str = "its pre-switch checks are not in a form auspex knows";

/// The users and groups script of nixpkgs. In a dry run it still resets the modes of `/root`
/// and `/home`.
const USERS: &str = "install -m 0700 -d /root\n\
                     install -m 0755 -d /home\n\
                     \n\
                     «perl»/bin/perl \\\n\
                     -w «update-users-groups.pl» «users-groups.json»";

/// nixpkgs' `switchInhibitors` check, whole: it leaves at once in a dry run, but only from
/// where nixpkgs has it. A text that begins alike can close the subshell and go on.
const INHIBITORS: &str = r#"incoming="${1-}"
action="${2-}"

case "$action" in
  boot|dry-activate)
    echo "Not checking switch inhibitors (action = $action)"
    exit
    ;;
esac

echo -n "Checking switch inhibitors..."

current_inhibitors="/run/current-system/switch-inhibitors"
if [ ! -f "$current_inhibitors" ]; then
  current_inhibitors="«empty-inhibitors»"
fi

new_inhibitors="$incoming/switch-inhibitors"
if [ ! -f "$new_inhibitors" ]; then
  new_inhibitors="«empty-inhibitors»"
fi

diff="$(
  «jq»/bin/jq \
    --raw-output \
    --null-input \
    --rawfile current "$current_inhibitors" \
    --rawfile newgen "$new_inhibitors" \
  '
    ($current | fromjson) as $old |
    ($newgen | fromjson) as $new |
    $old |
    to_entries |
    map(
      select(.key | in ($new)) |
      select(.value != $new.[.key]) |
      [ .key, ":", .value, "->", $new.[.key] ] | join(" ")
    ) |
    join("\n")
  ' \
)"

if [ -n "$diff" ]; then
  echo
  echo "There are changes to critical components of the system:"
  echo
  echo "$diff"
  echo
  echo "Switching into this system is not recommended."
  echo "You probably want to run 'nixos-rebuild boot' and reboot your system instead."
  echo
  echo "If you really want to switch into this configuration directly, then"
  echo "you can set NIXOS_NO_CHECK=1 to ignore pre-switch checks."
  echo
  echo "WARNING: doing so might cause the switch to fail or your system to become unstable."
  echo
  exit 1
else
  echo " done"
fi"#;

/// nixpkgs' `no-nix-channel` check, which only looks and warns.
const NO_CHANNEL: &str = r#"warn() {
    printf "\033[1;35mwarning:\033[0m %s\n" "$*" >&2
}

explainChannelWarning=0
if [[ -e "/root/.nix-defexpr/channels" ]]; then
    warn '/root/.nix-defexpr/channels exists, but channels have been disabled.'
    explainChannelWarning=1
fi
if [[ -e "/nix/var/nix/profiles/per-user/root/channels" ]]; then
    warn "/nix/var/nix/profiles/per-user/root/channels exists, but channels have been disabled."
    explainChannelWarning=1
fi
while IFS=: read -r _ _ _ _ _ home _ ; do
    if [[ -n  "$home" && -e "$home/.nix-defexpr/channels" ]]; then
        warn "$home/.nix-defexpr/channels exists, but channels have been disabled."
        explainChannelWarning=1
    fi
done < <(«getent-glibc»/bin/getent passwd)
if [[ $explainChannelWarning -eq 1 ]]; then
    echo "Due to https://github.com/NixOS/nix/issues/9574, Nix may still use these channels when NIX_PATH is unset." >&2
    echo "Delete the above directory or directories to prevent this." >&2
fi
# This check is informational only and must never block a switch.
true"#;

/// What is left of `text` after a store path whose name is `name`, with or without a version.
fn store_path<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = text.strip_prefix("/nix/store/")?;
    let (hash, rest) = rest.split_at_checked(32)?;
    if !hash
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return None;
    }
    let rest = rest.strip_prefix('-')?.strip_prefix(name)?;
    let end = rest
        .find(['/', ' ', '\n', '\'', '"', ';'])
        .unwrap_or(rest.len());
    let (version, rest) = rest.split_at(end);
    let versioned = version.strip_prefix('-').is_some_and(|v| {
        v.starts_with(|c: char| c.is_ascii_digit())
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    });
    (version.is_empty() || versioned).then_some(rest)
}

/// What is left of `text` after `template`, in which `«name»` stands for a store path.
fn after<'a>(mut text: &'a str, template: &str) -> Option<&'a str> {
    let mut parts = template.split('«');
    text = text.strip_prefix(parts.next()?)?;
    for part in parts {
        let (name, literal) = part.split_once('»')?;
        text = store_path(text, name)?.strip_prefix(literal)?;
    }
    Some(text)
}

fn is(text: &str, template: &str) -> bool {
    after(text, template).is_some_and(str::is_empty)
}

/// One `export NAME='value'` of `sops.environment`. Names that change what runs, or take the
/// dry run's own word away, are not let through.
fn is_export(line: &str) -> bool {
    line.strip_prefix("  export ")
        .and_then(|l| l.split_once('='))
        .is_some_and(|(name, value)| {
            !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !name.starts_with("LD_")
                && !matches!(name, "BASH_ENV" | "NIXOS_ACTION")
                && value
                    .strip_prefix('\'')
                    .and_then(|v| v.strip_suffix('\''))
                    .is_some_and(|v| !v.contains('\''))
        })
}

/// sops-nix's installer, which looks at `NIXOS_ACTION` itself: the program it calls.
fn sops_installer<'a>(body: &'a str) -> Option<&'a str> {
    let body = [
        "[ -e /run/current-system ] || echo setting up secrets...\n",
        "[ -e /run/current-system ] || echo setting up secrets for users...\n",
    ]
    .iter()
    .find_map(|echo| body.strip_prefix(echo))
    .unwrap_or(body);
    let call = |call: &'a str| {
        let args = after(call, "«sops-install-secrets»/bin/sops-install-secrets ")?;
        let args = args.strip_prefix("-ignore-passwd ").unwrap_or(args);
        (is(args, "«manifest.json»") || is(args, "«manifest-for-users.json»"))
            .then(|| call.split(' ').next())
            .flatten()
    };
    let Some(inner) = body.strip_prefix("(\n").and_then(|b| b.strip_suffix("\n)")) else {
        return call(body);
    };
    let mut lines: Vec<&str> = inner.lines().collect();
    let last = lines.pop().and_then(|l| l.strip_prefix("  "));
    last.and_then(call)
        .filter(|_| lines.into_iter().all(is_export))
}

/// The lines nixpkgs puts above the first snippet.
fn is_preamble(line: &str, system: &StorePath) -> bool {
    matches!(
        line,
        "" | "export PATH=\"$PATH\""
            | "export PATH=/empty"
            | "    PATH=$PATH:$i/bin:$i/sbin"
            | "done"
            | "_status=0"
            | "trap \"_status=1 _localstatus=\\$?\" ERR"
            | "# Ensure a consistent umask."
            | "umask 0022"
    ) || is(line, "#!«bash»/bin/bash")
        || is(line, "source «lib.sh»")
        || line == format!("systemConfig='{}'", system.as_str())
        || line
            .strip_prefix("for i in ")
            .and_then(|l| l.strip_suffix("; do"))
            .is_some_and(|paths| {
                paths.split(' ').all(|p| {
                    p.starts_with("/nix/store/")
                        && p.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"/._+-".contains(&b))
                })
            })
}

fn unknown(what: &str, name: &str) -> String {
    format!(
        "its {what} '{}' runs in a dry run, and auspex does not know it to be harmless",
        sanitize_line(name)
    )
}

/// Judges `<system>/dry-activate`. Gives the installer programs its text goes by the name of,
/// which the caller has to look at: a name is all that is known of them here.
///
/// # Errors
///
/// Why there is no preview: the first snippet that is not known, or that the text does not read.
pub fn dry_activate(text: &str, system: &StorePath) -> Result<Vec<String>, String> {
    let unreadable = || UNREADABLE.to_owned();
    let mut rest = text;
    let mut seen_snippet = false;
    let mut programs = Vec::new();
    while !rest.is_empty() {
        let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
        rest = tail;
        let Some(heading) = line.strip_prefix(HEADING) else {
            if line.is_empty() || (!seen_snippet && is_preamble(line, system)) {
                continue;
            }
            return Err(unreadable());
        };
        seen_snippet = true;
        if heading
            .strip_suffix(" does not support dry activation.")
            .is_some()
        {
            continue;
        }
        let name = heading.strip_suffix(':').ok_or_else(unreadable)?;
        let footer = format!(
            "\nif (( _localstatus > 0 )); then\n  printf \"Activation script snippet '%s' failed \
             (%s)\\n\" \"{name}\" \"$_localstatus\"\nfi\n"
        );
        let body = rest
            .strip_prefix("_localstatus=0\n")
            .ok_or_else(unreadable)?;
        let (body, tail) = body.split_once(&footer).ok_or_else(unreadable)?;
        rest = tail;
        let body = body.trim_matches('\n');
        let known = match name {
            "users" => is(body, USERS),
            "setupSecrets" | "setupSecretsForUsers" => {
                let program = sops_installer(body);
                programs.extend(program.map(str::to_owned));
                program.is_some()
            }
            _ => false,
        };
        if !known {
            return Err(unknown("activation snippet", name));
        }
    }
    if seen_snippet {
        Ok(programs)
    } else {
        Err(unreadable())
    }
}

/// The script of pre-switch checks that `<system>/bin/switch-to-configuration` runs: the Rust
/// one's wrapper names it in a variable, the Perl one in a here-document.
#[must_use]
pub fn pre_switch_path(switch: &str) -> Option<StorePath> {
    let mut lines = switch.lines();
    let mut found = Vec::new();
    while let Some(line) = lines.next() {
        if let Some(value) = line.strip_prefix("export PRE_SWITCH_CHECK=") {
            found.push(value.trim_matches('\'').to_owned());
        } else if line.ends_with("<<'EOFCHECKS');") {
            found.push(lines.next()?.to_owned());
        }
    }
    let [path] = found.as_slice() else {
        return None;
    };
    let store = path.strip_suffix("/bin/pre-switch-checks")?;
    StorePath::new(store).ok()
}

/// Judges the script of pre-switch checks.
///
/// # Errors
///
/// Why there is no preview: a check that is not one of nixpkgs' two, or text that does not read.
pub fn pre_switch(text: &str) -> Result<(), String> {
    let unreadable = || UNREADABLE_CHECKS.to_owned();
    let separator = format!("\n{CHECK_HEADING}");
    let mut blocks = text.split(separator.as_str());
    let preamble = blocks.next().unwrap_or_default();
    let harmless = |line: &str| {
        matches!(
            line,
            "" | "set -o errexit" | "set -o nounset" | "set -o pipefail" | "export PATH=\"$PATH\""
        ) || is(line, "#!«bash»/bin/bash")
    };
    if !preamble.lines().all(harmless) {
        return Err(unreadable());
    }
    for block in blocks {
        let (name, block) = block.split_once('\n').ok_or_else(unreadable)?;
        let block = block.trim_end_matches('\n');
        let failed = format!("  echo \"Pre-switch check '{name}' failed\" >&2\n  exit 1\nfi");
        // nixpkgs 26.11, then 25.05.
        let new = || {
            let mut rest = block;
            while rest.starts_with('#') {
                rest = rest.split_once('\n')?.1;
            }
            rest.strip_prefix("set +e\n(\n  set -e\n")?
                .strip_suffix(&failed)?
                .strip_suffix("\n) >&2\n_rc=$?\nset -e\nif [ \"$_rc\" -ne 0 ]; then\n")
        };
        let old = || {
            block
                .strip_prefix("if ! (\n")?
                .strip_suffix(&failed)?
                .strip_suffix("\n) >&2 ; then\n")
        };
        let body = new().or_else(old).ok_or_else(unreadable)?;
        if body.contains("\n) >&2") {
            return Err(unreadable());
        }
        let body = body.trim();
        let known = match name {
            "switchInhibitors" => is(body, INHIBITORS),
            "no-nix-channel" => is(body, NO_CHANNEL),
            _ => false,
        };
        if !known {
            return Err(unknown("pre-switch check", name));
        }
    }
    Ok(())
}
