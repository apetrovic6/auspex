#!/usr/bin/env bash
# Change detection for PR-only skipping of ci-vm and ci-android.
#
#   bash just/ci-changes.sh plan <base-commit> [head-commit]
#
# Print one decision per optional job. Missing history, an empty diff or failed
# evaluation fails open. Pushes and the pure check/test jobs do not use this plan:
# their stage filesets already give unchanged work a cache hit without putting a
# second evaluation on the critical path. This includes the auspex app, crates and
# Nix stages. VM and Android derivations get their Rust inputs from Nix as well.
#
# Android additionally compares its profile shell and files read by host Gradle
# steps. If neither tree has an Android platform, there is nothing to build.
# Workflow or planner changes always run both jobs.
set -u

all_run() {
  printf '%s=run\n' vm android
  exit 0
}

mode="${1:-}"
[ "$mode" = plan ] || all_run
base="${2:-}"
head="${3:-HEAD}"
[ -n "$base" ] || all_run

head_sha="$(git rev-parse --verify --quiet "$head^{commit}")" || all_run
base_sha="$(git rev-parse --verify --quiet "$base^{commit}")" || all_run
merge_base="$(git merge-base "$base_sha" "$head_sha" 2>/dev/null)" || all_run
[ -n "$merge_base" ] || all_run

changed="$(git diff --no-renames --name-only "$merge_base" "$head_sha" 2>/dev/null)" || all_run
[ -n "$changed" ] || all_run
if grep -qxE '\.forgejo/workflows/ci\.yaml|just/ci-changes\.sh' <<< "$changed"; then
  all_run
fi

scratch="$(mktemp -d "${TMPDIR:-/tmp}/ci-changes.XXXXXX")" || all_run
tree="$scratch/tree"
cleanup() {
  git worktree remove --force "$tree" >/dev/null 2>&1 || true
  rm -rf -- "$scratch"
}
trap cleanup EXIT

# Both commits are evaluated in this one worktree, one after the other. Same directory, not
# merely the same files: a devenv shell's derivation embeds its root (DEVENV_ROOT, the runtime
# directory named after it, the task file), so the profile shell of one commit evaluated in two
# directories is two derivations. The `outputs.*` stages do not embed it.
git worktree add --quiet --detach "$tree" "$head_sha" >/dev/null 2>&1 || all_run

bounded() {
  if command -v timeout >/dev/null 2>&1; then
    timeout 900 "$@"
  else
    "$@"
  fi
}

# devenv's evaluation cache is keyed on the directory, and the directory is about to show a
# second commit, so it is bypassed.
evaluate() {
  (cd "$tree" && bounded devenv --no-eval-cache "$@")
}

# `<name> <drvPath>` lines for one commit, `<name> unavailable` where evaluation failed.
fingerprint() {
  local commit="$1" attr json value attrs=() exprs=()
  git -C "$tree" checkout --quiet --force --detach "$commit" >/dev/null 2>&1 || return 1
  attrs=(ci-vm)
  if compgen -G "$tree/apps/*/platforms/android" >/dev/null; then
    echo 'android-platform present'
    attrs+=(ci-android-generated ci-android-generated-pr gradle-deps gradle-deps-replay)
  else
    echo 'android-platform absent'
  fi
  for attr in "${attrs[@]}"; do exprs+=("outputs.$attr.drvPath"); done
  # One evaluation for all of them; one per attribute only if that fails, so a single broken
  # attribute marks only its own job `run`.
  if ! json="$(evaluate eval "${exprs[@]}")" \
    || ! jq -er 'to_entries[] | "\(.key | sub("^outputs\\."; "") | sub("\\.drvPath$"; "")) \(.value)"' \
      <<< "$json"; then
    for attr in "${attrs[@]}"; do
      if json="$(evaluate eval "outputs.$attr.drvPath")" && value="$(jq -er '.[]' <<< "$json")"; then
        echo "$attr $value"
      else
        echo "$attr unavailable"
      fi
    done
  fi
  if [ "${#attrs[@]}" -gt 1 ]; then
    if json="$(evaluate --profile ci-android eval shell.drvPath)" \
      && value="$(jq -er '.[]' <<< "$json")"; then
      echo "profile-ci-android $value"
    else
      echo "profile-ci-android unavailable"
    fi
  fi
}

head_fp="$(fingerprint "$head_sha")" || all_run
base_fp="$(fingerprint "$merge_base")" || all_run
echo "ci-changes: merge-base $merge_base; derivations that differ (< base, > head):" >&2
diff <(echo "$base_fp") <(echo "$head_fp") >&2 || true

# Both sides evaluated the attribute, and to the same derivation.
same() {
  local name="$1" a b
  a="$(awk -v n="$name" '$1 == n { print $2 }' <<< "$head_fp")"
  b="$(awk -v n="$name" '$1 == n { print $2 }' <<< "$base_fp")"
  [ -n "$a" ] && [ "$a" != unavailable ] && [ "$a" = "$b" ]
}

decide() {
  if "$@"; then echo skip; else echo run; fi
}

# Files the Android host steps read from the checkout rather than from a derivation.
android_host_changed() {
  local file
  while IFS= read -r file; do
    case "$file" in
      apps/*/platforms/android/* | apps/*/Justfile | just/* | proto/*) return 0 ;;
    esac
  done <<< "$changed"
  return 1
}

android_unchanged() {
  if grep -qx 'android-platform absent' <<< "$head_fp" &&
    grep -qx 'android-platform absent' <<< "$base_fp"; then
    return 0
  fi
  same ci-android-generated && same ci-android-generated-pr && same gradle-deps \
    && same gradle-deps-replay && same profile-ci-android && ! android_host_changed
}

echo "vm=$(decide same ci-vm)"
echo "android=$(decide android_unchanged)"
