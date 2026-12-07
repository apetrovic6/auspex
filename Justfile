mod lib 'just/lib.just'
mod deps 'just/deps.just'
mod lock 'just/lock.just'
mod proto 'just/proto.just'
mod i18n 'just/i18n.just'
mod rust 'just/rust.just'
mod publish 'just/publish.just'
mod cross 'just/cross.just'

default: dev

# Modules are DISCOVERED, never listed: any apps/*/Justfile or services/*/Justfile is a
# module. Adding an app or a service therefore requires no edit to this file — the same
# property the Cargo globs give the workspace.
#
# crates/* and tools/* deliberately have no Justfile: they are plain library crates fully
# covered by the workspace-wide cargo recipes below.

# list the modules that the aggregate recipes will visit
[script('bash')]
modules:
    shopt -s nullglob
    for f in apps/*/Justfile services/*/Justfile; do dirname "$f"; done

# (internal) run RECIPE in every module, failing fast
[script('bash')]
_each recipe:
    set -euo pipefail
    for m in $(just modules); do
        echo '{{ style("command") }}'"$m/{{ recipe }}:"'{{ NORMAL }}'
        just "$m/{{ recipe }}"
        echo ''
    done

# --------------------------------------------------------------------------
# Whole-repo workflows (what CI runs)
# --------------------------------------------------------------------------

# check required tools across all modules
doctor: (_each "doctor")

# auto-fix formatting everywhere
fix: (_each "fix")

# validate formatting and lint everywhere
#
# Two passes on purpose. The workspace pass covers crates/, services/ and tools/, which have
# no Justfile of their own; the module pass runs each module's own `check`, which is where
# wasm32 clippy joins in. Without the first, library crates would never be linted or tested
# by CI at all.
#
# What the old comment here claimed — that this recipe reaches Gradle lint and swiftlint — it
# does not. The module pass runs `just <module>/check`, and a module's `check` walks
# `rust_modules`, which lists crates and not platform projects. Getting that wrong cost three
# lint gates their only runner, so the answer is now written down twice: here, and in
# `gates.toml`, where a recipe claiming to run somewhere the graph cannot reach fails
# `cargo xtask check`.
#
# Neither pass reaches a platform project, so this is not where Gradle lint or swiftlint run.
check: rust-check (_each "check")

# build everything
build: (_each "build")

# test everything (workspace crates, then each module's own tests)
test: rust-test (_each "test")

# local development workflow
dev: fmt check build test

# CI workflow — Rust side only; native platform builds get their own jobs
#
# `typos` is here and `deny` is not, and the asymmetry is the point. Both run in the
# supply-chain job, and for a while neither ran here — so a green `just ci` did not predict a
# green pipeline, and a misspelling in a doc comment reached CI twice before anyone wired this
# up. `typos` is fast, offline, and answers a question about the commit, so it belongs in the
# gate people run. `deny` answers a question about today's advisory database: it needs the
# network, and it can start failing without anything here changing, which is a reason to
# report it on a schedule rather than to block the change under review (see the supply-chain
# job's own comment). `gates.toml` records that split.
ci: check-repo check build test typos taplo doc cross-check

# --------------------------------------------------------------------------
# Repository health
# --------------------------------------------------------------------------

# scaffold a new crate, e.g. `just add lib-crate billing` or `just add cli-app mytool`
# `*flags` passes through to the CLI, e.g. `just add platform-android myapp --from-template`.
add archetype name *flags:
    nix run "git+https://forge.ugalabugala.org/manjo/rust-app-template?rev=$(nix eval --raw --impure -f nix/template-pin.nix)#add" -- {{ archetype }} {{ name }} {{ flags }}

# grow a Crux app — the client crate its shells share, or one more shell
add-client app:
    nix run "git+https://forge.ugalabugala.org/manjo/rust-app-template?rev=$(nix eval --raw --impure -f nix/template-pin.nix)#add-client" -- {{ app }}

add-shell app shell:
    nix run "git+https://forge.ugalabugala.org/manjo/rust-app-template?rev=$(nix eval --raw --impure -f nix/template-pin.nix)#add-shell" -- {{ app }} {{ shell }}


# run the whole pipeline locally, exactly as a push does — `just pipeline`
# One definition rather than a second spelling of the stages: this runs the same devenv task
# the workflows run, so a green `just pipeline` and a green push mean the same thing. It builds
# every derivation stage in one `devenv build` and then runs the host steps — the ones that need
# `.git` history, today's advisory database, or Gradle — in workflow order.
#
# `--show-output` is not cosmetic. `devenv tasks run` swallows a PASSING task's output, so
# without it this recipe prints the derivation builds and nothing else: no stage markers, no
# Gradle summary, no advisory verdict. A run you cannot read is a run you cannot trust — and
# one that fails halfway is worse, because the swallowed half is the half that says why.
#
# A single stage is `devenv build outputs.ci-<stage>`; `just --list` does not show those, so
# `nix/ci.nix` is the list. Takes no job argument, because the stages are not jobs: they are
# derivations and steps, and the split that used to make `pipeline rust` meaningful (which
# container a recipe ran in) is gone.
pipeline:
    devenv tasks run --show-output ci:run

# Evaluate all terminal-only pipeline stages on this host without building them.
# Run on an ARM Mac to check Darwin; never import a foreign package set in Linux CI.
check-pipeline-eval:
    nix eval --json .#ci-no-trunk-eval.drvPaths

# compare two plain `devenv shell` derivations — `just compare-shells <before.drv> <after.drv>`
# Their paths are not the test (RT-106). `DEVENV_TASK_FILE` names the tasks' tasks.json, which an
# edit to `ci:run`'s body changes, and the path moves with it. This compares the rest:
# - the shell: the input derivations and sources by name, the system, builder and its arguments,
#   and every environment variable by value, except `DEVENV_TASK_FILE` and the variables naming
#   the derivation's own outputs (`out`), whose hash covers everything else, tasks.json included.
#   A package that changed keeps its name but changes the store paths in the variables that carry
#   it (`nativeBuildInputs`, the profile in `shellHook`), so the values still show it;
# - the tasks: every entry of tasks.json but `ci:run`, by value, store paths included. tasks.json
#   is more than the pipeline: `devenv:enterShell`, `devenv:files` and every
#   `devenv:processes:*` are in it, and a change to one of those is a change to the shell a
#   developer gets. It is read from the tasks.json derivation (devenv 2.4 builds it with
#   structured attributes, the list under `value`), so nothing has to be built; a layout this
#   does not know fails the recipe rather than passing it.
# So "same" means the same packages, environment and tasks, `ci:run` aside. It fails on any
# other difference and prints it. Take both paths from `devenv eval shell.drvPath` in the same
# checkout, switching commits between them: the derivation embeds the checkout's directory, so
# two worktrees never compare equal (AGENTS.md).
[script('bash')]
compare-shells before after:
    set -euo pipefail
    # `nix derivation show` has printed two layouts: the derivation by path at the top level with
    # `inputDrvs`/`inputSrcs` (structured attributes as the `__json` variable), and (newer Nix)
    # under `.derivations` with `inputs.drvs`/`inputs.srcs`, `structuredAttrs` and paths without
    # the /nix/store/ prefix. Both are read.
    drv() { nix derivation show "$1" | jq '(.derivations // .) | to_entries[0].value'; }
    # The tasks of a shell derivation, as a JSON list, after checking that the tasks.json
    # derivation found among its inputs is the one `DEVENV_TASK_FILE` names.
    tasks() {
        local shell=$1 file tasks_drv
        file=$(jq -r '.env.DEVENV_TASK_FILE // ""' <<< "$shell")
        tasks_drv=$(jq -r '(.inputs.drvs // .inputDrvs) | keys[] | select(test("-tasks\\.json\\.drv$"))
          | if startswith("/") then . else "/nix/store/" + . end' <<< "$shell")
        if [ -z "$file" ] || [ "$(printf '%s\n' "$tasks_drv" | grep -c .)" != 1 ]; then
            echo "compare-shells: no DEVENV_TASK_FILE, or not exactly one tasks.json input" >&2
            return 1
        fi
        drv "$tasks_drv" | jq -c --arg file "$file" '
          (.outputs.out.path | if startswith("/") then . else "/nix/store/" + . end) as $out
          | (.structuredAttrs.value // (.env.__json // "{}" | fromjson | .value)) as $tasks
          | if $out != $file then error("\($out) is not DEVENV_TASK_FILE \($file)")
            elif ($tasks | type) != "array" or ($tasks | length) == 0
              or ($tasks | any(.name | type != "string")) then
              error("tasks.json has no task list where devenv 2.4 put it (structuredAttrs.value)")
            else $tasks end'
    }
    # One line per fact. `exact` is what is compared: each value whole, so order counts. `words`
    # is what a difference is shown as, since one value can be thousands of characters long.
    facts() {
        jq -r --arg mode "$2" --argjson tasks "$3" '
          def name: sub("^(/nix/store/)?[0-9a-z]{32}-"; "");
          . as $d
          | ($d.env | del(.DEVENV_TASK_FILE) | delpaths([$d.outputs | keys[] | [.]])) as $env
          | ((($d.inputs.drvs // $d.inputDrvs) | keys[] | "input " + name),
             (($d.inputs.srcs // $d.inputSrcs)[] | "source " + name),
             "system \($d.system)", "builder \($d.builder)", "args \($d.args | @json)",
             ($env | to_entries[]
               | if $mode == "exact" then "env \(.key)=\(.value | @json)"
                 else .key as $k | .value | splits("\\s+") | select(. != "") | "env \($k): \(.)"
                 end),
             ($tasks[] | select(.name != "ci:run")
               | if $mode == "exact" then "task \(.name)=\(tojson)"
                 else .name as $n | to_entries[] | "task \($n): \(.key)=\(.value | tojson)"
                 end))' <<< "$1" | sort -u
    }
    before=$(drv {{ quote(before) }})
    after=$(drv {{ quote(after) }})
    before_tasks=$(tasks "$before")
    after_tasks=$(tasks "$after")
    if [ "$(facts "$before" exact "$before_tasks")" != "$(facts "$after" exact "$after_tasks")" ]; then
        echo "compare-shells: the shells differ in more than DEVENV_TASK_FILE and ci:run:" >&2
        words=$(diff <(facts "$before" words "$before_tasks") <(facts "$after" words "$after_tasks") \
            | cut -c1-300 || true)
        if [ -n "$words" ]; then
            printf '%s\n' "$words" >&2
        else
            echo "(the same words, in another order or spacing:)" >&2
            diff <(facts "$before" exact "$before_tasks") <(facts "$after" exact "$after_tasks") \
                | cut -c1-200 >&2 || true
        fi
        exit 1
    fi
    if [ "$(jq -r '.env.DEVENV_TASK_FILE' <<< "$before")" = "$(jq -r '.env.DEVENV_TASK_FILE' <<< "$after")" ]; then
        echo "compare-shells: same packages, environment and tasks, and the same tasks.json"
    else
        echo "compare-shells: same packages, environment and tasks; only ci:run differs"
    fi

# verify layout invariants, version single-sourcing, the template's own checks, the
# generated wire contract and the generated CLDR slice
check-repo:
    cargo xtask check
    @just proto::check
    @just i18n::check-data

# print one value from versions.toml, e.g. `just version tools.boltffi`
version key:
    @cargo xtask version {{ key }}

# supply-chain policy: advisories, licences, banned and unexpected sources
#
# `cargo xtask deny` rather than `cargo deny check` on its own, because the failure does not say
# which of its two answers it wants — a `deny.toml` `ignore` entry or a `cargo update` — and on
# failure this adds the triage that does: findings counted by kind, and for each whether a fix is
# named. cargo-deny's own output and exit status pass through unchanged, the triage is printed
# after them, and a green run prints nothing it did not print before. CI reaches the same line
# through this recipe — `ci-impure` runs `just deny` on every push — so nothing carries a second
# copy of the triage.
#
# `*args` because the fix is this gate with one more flag, and the nightly reaches *that*
# through this recipe too (`just deny --fix`, in `advisories.yaml`). The passthrough is what keeps the claim
# above true a second time: `just deny --fix` has to arrive as `cargo xtask deny --fix` rather
# than as a flag just eats, and a separate recipe written to carry `--fix` would be a second
# command line for one gate. Measured against the just in this shell: `just deny --fix` passes
# `--fix` through, `just deny` passes nothing, and `gates.rs` still reads both as the `deny`
# recipe because `invocations` takes the first word after `just` and ignores the rest.
deny *args:
    cargo xtask deny {{ args }}

# rustdoc with warnings denied: a broken intra-doc link fails. `--document-private-items` makes it
# check the docs of private modules and items too (most of this repository's prose lives there),
# and `--features` turns on every feature that gates items on the host (`i18n`'s `format` and
# `detect`, `auspex-core`'s `fault-injection`, `telemetry`'s `server`) so their docs are checked too.
# Not `--all-features`: that adds `i18n/leptos`, whose leptos stack no other stage builds, and made
# `ci-doc` about 6x slower for one reactive `tr`. A new feature that gates items belongs here.
# `--no-deps` keeps it to this workspace.
# `ci-doc` (ci-pure) runs the same flags as a derivation, plus `--locked` and an `--exclude` for
# every `host = false` member; there are none today, so the two agree, but once one is added
# `just doc` will try to document it on the host and can fail where `ci-doc` passes.
# Not covered: wasm-only code (`connect-web` is `cfg(target_arch = "wasm32")`, so on the host only
# its crate-level prose is documented, never `FetchTransport`).
doc:
    RUSTDOCFLAGS=-Dwarnings cargo doc --workspace --no-deps --document-private-items --features i18n/format,i18n/detect,auspex-core/fault-injection,telemetry/server

# spell-check the tree
typos:
    typos

# check TOML formatting against taplo.toml (the house style, and what is excluded and why);
# `just fmt` applies it. In `just ci` for the reason `typos` is: fast, offline, and about the
# commit (RT-88).
taplo:
    taplo fmt --check

# --------------------------------------------------------------------------
# Fast workspace-wide paths (for the inner development loop)
# --------------------------------------------------------------------------
# These use cargo's own workspace handling instead of walking modules, so they run once
# over the whole dependency graph rather than once per crate. They cover `default-members`
# — the heavy shells (gpui, wasm) are excluded; reach those with `just apps/<app>/check`.

# format the whole workspace
fmt:
    @just rust::fmt
    @taplo fmt

# clippy the whole workspace in one pass
rust-check:
    @just rust::fmt-check
    cargo clippy --all-targets -- --no-deps -D warnings

# test the whole workspace in one pass
rust-test:
    cargo nextest run

# --------------------------------------------------------------------------

# clean build artefacts everywhere
clean: (_each "clean")
    cargo clean
    rm -rf target

# type-check the shipped code for the flake's other systems (aarch64-linux and aarch64-darwin)
#
# A recipe of its own rather than a dependency written `cross::check` in `ci`, because the gate
# graph (`cargo xtask check`) follows a module's recipe only through an invocation in a recipe
# body, as `check-repo` does for `proto::check`. What it covers and does not is in just/cross.just.
cross-check:
    @just cross::check
