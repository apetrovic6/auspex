#!/nix/store/q76h188d5hfmxkqxkavljz0vl482sq7p-bash-5.3p20/bin/bash
set -o errexit
set -o nounset
set -o pipefail

export PATH="$PATH"

# pre-switch check no-nix-channel
#
# Run with errexit in a subshell that is not part of an `if`/`||`
# condition, so that `set -e` is actually honoured inside the
# check body.
set +e
(
  set -e
  warn() {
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
done < <(/nix/store/0vr3l0sxz3arj2jlk44wsp0f0m4b4yli-getent-glibc-2.44-57/bin/getent passwd)
if [[ $explainChannelWarning -eq 1 ]]; then
    echo "Due to https://github.com/NixOS/nix/issues/9574, Nix may still use these channels when NIX_PATH is unset." >&2
    echo "Delete the above directory or directories to prevent this." >&2
fi
# This check is informational only and must never block a switch.
true

) >&2
_rc=$?
set -e
if [ "$_rc" -ne 0 ]; then
  echo "Pre-switch check 'no-nix-channel' failed" >&2
  exit 1
fi

# pre-switch check switchInhibitors
#
# Run with errexit in a subshell that is not part of an `if`/`||`
# condition, so that `set -e` is actually honoured inside the
# check body.
set +e
(
  set -e
  incoming="${1-}"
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
  current_inhibitors="/nix/store/vy3mqpr366dknc6kfwb81rzm6l803p1b-empty-inhibitors"
fi

new_inhibitors="$incoming/switch-inhibitors"
if [ ! -f "$new_inhibitors" ]; then
  new_inhibitors="/nix/store/vy3mqpr366dknc6kfwb81rzm6l803p1b-empty-inhibitors"
fi

diff="$(
  /nix/store/wafp2pl3bhdb3mj1px00ccnwasfxmr8q-jq-1.8.2-bin/bin/jq \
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
fi

) >&2
_rc=$?
set -e
if [ "$_rc" -ne 0 ]; then
  echo "Pre-switch check 'switchInhibitors' failed" >&2
  exit 1
fi


