# Shared Rust recipes, so that every crate's Justfile is a thin, four-line delegation
# instead of a copy of the same cargo invocations.
# Import with: mod rust '<relative-path-to-repo-root>/just/rust.just'
#
# Named packages use `-p`; an empty package selects Cargo's default-members. The root
# and module workflows share these leaves, including when no app or service exists.
#
# Lint flags deliberately do NOT appear here: pedantic/nursery live in
# [workspace.lints.clippy] and each crate opts in with `[lints] workspace = true`, so
# cargo, rust-analyzer and CI all see the same lint set. `-D warnings` just promotes them.

[no-cd]
fmt:
    cargo fmt --all

# Only the caller that already ran the workspace formatter passes `aggregate`.
[no-cd]
fmt-check scope='standalone':
    @if [ {{ quote(scope) }} != aggregate ]; then cargo fmt --all -- --check; fi

[no-cd]
clippy pkg *args:
    cargo clippy {{ if pkg == "" { "" } else { "-p " + pkg } }} {{ args }} -- --no-deps -D warnings

[no-cd]
build pkg *args:
    cargo build {{ if pkg == "" { "" } else { "-p " + pkg } }} {{ args }}

# --no-tests=warn: nextest exits 4 ("no tests to run") by default, which would fail CI for
# any crate that legitimately has no tests yet — a UI shell, a freshly scaffolded crate.
# `warn` keeps that visible without turning it into a build break.
[no-cd]
[positional-arguments]
[script('bash')]
test pkg *args:
    pkg=$1
    shift
    # Opt-in for aggregate calls only. A test or any uncertainty runs nextest as usual.
    if [[ ${1:-} == --skip-empty ]]; then
        shift
        if python3 {{ quote(source_directory() / 'skip-empty-tests.py') }} "$pkg"; then
            echo "Skipping nextest for $pkg: no test entry points"
            exit 0
        fi
    fi
    if [[ -n $pkg ]]; then set -- -p "$pkg" "$@"; fi
    exec cargo nextest run --no-tests=warn "$@"

[no-cd]
run pkg *args:
    cargo run -p {{ pkg }} {{ args }}
