# The wire contract: linting, code generation and compatibility.
# Import with: mod proto '<relative-path-to-repo-root>/just/proto.just'
#
# Generated output is committed (see proto/buf.gen.yaml for why), so `check` is what keeps
# the committed copy honest: it regenerates and fails if anything differs.

repo := source_directory() / ".."

default: lint

# lint the .proto files
[no-cd]
lint:
    @echo '{{ style("command") }}proto lint:{{ NORMAL }}'
    buf lint '{{ repo }}/proto'

# format the .proto files in place
[no-cd]
fix:
    @echo '{{ style("command") }}proto fix:{{ NORMAL }}'
    buf format -w '{{ repo }}/proto'

# regenerate Rust messages and Connect stubs from the .proto files
[no-cd]
[script('bash')]
generate:
    set -euo pipefail
    echo '{{ style("command") }}proto generate:{{ NORMAL }}'
    cd '{{ repo }}'
    buf generate proto --template proto/buf.gen.yaml

# fail if the committed generated code has drifted from the .proto files
#
# Compares a snapshot of the current output against a fresh generation, rather than asking
# git. `git diff` reports nothing for untracked files, so a git-based check silently
# passes before the generated tree is first committed; it would also conflate "not yet
# committed" with "out of date", which are different problems.
[no-cd]
[script('bash')]
check:
    set -euo pipefail
    echo '{{ style("command") }}proto check:{{ NORMAL }}'
    cd '{{ repo }}'
    buf lint proto
    buf format --diff --exit-code proto
    snapshot=$(mktemp -d)
    trap 'rm -rf "$snapshot"' EXIT
    # Every generated tree, not just the Rust one. The shell languages are the ones most
    # likely to rot: nothing in `cargo build` or `cargo test` touches them, so a .proto
    # change that nobody regenerates for Kotlin or Swift would otherwise go unnoticed until
    # an Android or Apple build.
    cp -r crates/proto/src/gen "$snapshot/rust"
    cp -r proto/gen "$snapshot/shells"
    buf generate proto --template proto/buf.gen.yaml
    if ! diff -r "$snapshot/rust" crates/proto/src/gen >/dev/null 2>&1 \
        || ! diff -r "$snapshot/shells" proto/gen >/dev/null 2>&1; then
        echo '{{ style("error") }}✗ generated code does not match the .proto files{{ NORMAL }}' >&2
        diff -rq "$snapshot/rust" crates/proto/src/gen >&2 || true
        diff -rq "$snapshot/shells" proto/gen >&2 || true
        echo '  run `just proto::generate` and commit the result' >&2
        exit 1
    fi
    echo '  ✓ generated code matches the .proto files'

# Check compatibility, then allow only buf's incompatibility status to be acknowledged by
# a nonempty Proto-Breaking: <reason> commit trailer in base..HEAD. Errors are never waived.
# CI must supply its event base; locally master is the development baseline.
[no-cd]
[script('bash')]
breaking $base="master" $require_base="":
    set -euo pipefail
    echo "proto breaking (vs $base):"
    cd '{{ repo }}'
    if [[ -n "$require_base" && "$require_base" != --require-base ]]; then
        echo 'usage: just proto::breaking [base] [--require-base]' >&2
        exit 1
    fi
    # The push event's zero SHA means branch creation, not a missing checkout ref.
    if [[ "$base" == 0000000000000000000000000000000000000000 ]]; then
        echo '  wire compatibility: first push, no previous contract baseline'
        exit 0
    fi
    if ! baseline=$(git rev-parse --verify --quiet "$base^{commit}"); then
        echo "  ! wire compatibility NOT checked: no commit '$base' in this clone" >&2
        echo '    fetch the base, or pass one: just proto::breaking origin/master' >&2
        if [[ -n "${CI+x}${GITHUB_ACTIONS+x}${FORGEJO_ACTIONS+x}$require_base" ]]; then
            echo '  ERROR: a compatibility baseline is required in CI' >&2
            exit 1
        fi
        exit 0
    fi
    # A first contract has no prior proto tree, even though the base commit exists.
    if ! git cat-file -e "$baseline:proto" 2>/dev/null; then
        echo "  wire compatibility: '$base' has no proto/ yet; first contract"
        exit 0
    fi
    # buf also returns 100 for schema errors. Build both inputs first so an
    # acknowledgement can never turn an invalid contract into a passing check.
    mkdir -p target
    scratch=$(mktemp -d target/proto-breaking.XXXXXX)
    trap 'rm -r "$scratch"' EXIT
    buf build proto -o "$scratch/current.binpb"
    buf build ".git#ref=$baseline,subdir=proto" -o "$scratch/base.binpb"
    status=0
    buf breaking "$scratch/current.binpb" --against "$scratch/base.binpb" || status=$?
    if [[ "$status" == 100 ]]; then
        reasons=$(git log --format='%(trailers:key=Proto-Breaking,valueonly)' "$baseline..HEAD")
        if [[ "$reasons" =~ [^[:space:]] ]]; then
            echo '  WARNING: wire incompatibility ACKNOWLEDGED by Proto-Breaking in base..HEAD:'
            printf '%s\n' "$reasons"
            exit 0
        fi
    fi
    exit "$status"

# Exercise the real recipe and buf against isolated commit histories.
[no-cd]
breaking-test:
    python3 '{{ repo }}/just/test_proto_breaking.py'
