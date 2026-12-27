---
name: verifying-changes
description: Check work in this repository — which command covers what, what CI runs, and what cannot be verified on Linux. Use before claiming something works, or when deciding which gate to run for a given change.
---

# Verifying a change

## The gate

Every command here runs inside `devenv shell` — `cargo` and `just` are not on the bare
PATH. Prefix a one-off with `devenv shell -- `. See AGENTS.md.

```sh
just ci          # check-repo, check, build, test, typos, taplo, nixfmt, doc, cross-check
```

Inner loops, in increasing cost:

```sh
just rust-check                  # clippy the whole workspace, one pass
just rust-test                   # nextest the whole workspace
just check-repo                  # layout + version invariants + contract drift
just apps/<app>/dev              # one app: fix, check, build, test
just services/<name>/test        # one service's integration tests (no database needed)
```

Scope anything to a path: `just apps/counter/shells/web/check`.

## What each gate actually covers

- **`cargo xtask check`** — layout invariants and version single-sourcing; the run prints
  how many of each. No count is quoted here: the one that used to be said `~130` while the
  real figure had passed 185, and it moves with every check added.
  Catches: a crate outside every glob, a missing `[lints] workspace = true`, a `Cargo.toml`
  under `platforms/`, a stale Justfile `mod` path, an archetype with no template, a Kotlin
  package split between an app's `boltffi.toml`, its `codegen.rs` and its Gradle namespace,
  an `apps/<app>` path outside `apps/` that no rename list reaches, a Gradle or buf version
  that has drifted from `versions.toml`.
- **`just check`** — workspace clippy, *then* each module's own: wasm32 clippy for the web
  shell, Gradle lint, swiftlint. The second pass exists because cargo alone does not reach
  those.
- **`just doc`** — `RUSTDOCFLAGS=-Dwarnings cargo doc --workspace --no-deps
  --document-private-items --features …`; in `just ci`, and `ci-doc` in `ci-pure-check` (which adds
  `--locked` and excludes `host = false` members). A broken intra-doc link fails it, in private
  items and in items gated by the named features (`i18n/format`, `i18n/detect`,
  `auspex-core/fault-injection`, `telemetry/server`) too. Fix the link, or drop it and keep the
  name in backticks; never make something `pub` for a link. It does not see `i18n`'s `leptos`
  items (left out for cost, see the Justfile) or wasm-only code (`connect-web`'s
  `FetchTransport`): on the host that crate is only its crate-level prose. A new feature that
  gates items goes into the `--features` list of both `doc` and `ci-doc`.
- **`just proto::check`** — regenerates and diffs. All plugins local since RT-50; no network needed for codegen.
- **`just deny` / `just typos`** — supply chain and spelling. `just typos` is in `just ci`;
  `just deny` is not. In CI, typos runs inside `ci-pure-check` as the `ci-typos` stage and deny is a
  step of the `ci-impure` job; advisories also run on a schedule because a new advisory is a
  function of the date rather than of the commit.

## What `just ci` does NOT cover

| Not covered | How to check it |
|---|---|
| Android platform build | `devenv shell -- just apps/<app>/android` |
| Android unit tests | `just apps/<app>/platforms/android/test` |
| The platform skeletons | `just check-template` — scaffolds a product and builds a platform inside it |
| The archetype skeletons (`service`, `worker`, `lib-crate`, `cli-app`, `crux-app`, `web-app`) | `just check-template` — scaffolds a probe of each inside a generated product and runs the product's own checks. Codegen offline since RT-50 |
| The api generators (`new-migration`, `add-database`, `add-auth-oidc`, `new-feature`, `new-domain`, `new-rpc`) | the same `just check-template` — a probe walks the documented chain and runs the generated service's own `check` on what it writes (fmt, then clippy with `-D warnings`, since RT-43) and then its suite. The one step it fakes up front is `just services/<svc>/entities`: a committed fixture entity stands in while the probe has no migrated database. Later in `check-archetypes` (the `ci-archetypes` stage, part of ci-pure) the pinned sea-orm-cli runs against the probe's table in its throwaway Postgres and must write exactly that fixture (RT-51), so a pin bump or a DDL change in `new-migration` fails here. Not covered: the example service's own `services/api/src/entities/`, which differs from current CLI output (its `mod.rs` says how) |
| The template round trip (`cli new`) | `just check-template` — generates a product with a non-default org, scaffolds an app, and asserts the identifiers agree. Tests `HEAD`, not the worktree |
| `cli update`, the flake apps' compiler (RT-146), and a product's `just update` | `just check-cli-update` — generates a product at `MINIMUM_PIN`, records a `just add` and an xtask generator, commits a hand edit, updates to `HEAD` through the forge's `#update` with the dev shell's compiler and linker taken away, and asserts the result is a fresh replay at `HEAD` plus exactly the hand edit, outside the derived files. `HEAD` must be pushed. `check-template` also runs a product's `just update` against a fake `nix`, for the revision it resolves to |
| The pipeline on aarch64-darwin | `just check-darwin-eval` — evaluates (builds nothing) every output of the terminal-only archetypes product for aarch64-darwin. CI evaluates only Linux, so run it by hand after any change to `nix/pipeline` that could reach Darwin: native inputs, a new stage or package, anything keyed on the host platform |
| Anything on a device | `adb install` + `adb shell am start`, or an emulator |
| **The Apple build** | `just apps/<app>/apple` — **macOS only**, cannot run here |

The template gates are not in `just ci`, but they are not manual either: `ci-round-trips` runs
`check-template`, `check-cli-round-trip` and `check-cli-update`, and `ci-pure-check` runs the
template-only `cargo cli check` as a derivation, all on every push. The three round trips fetch
`HEAD` from the forge, so locally they pass only on a pushed commit.

The Apple shell is verified by nobody until someone builds it on a Mac. Do not describe it
as working.

## The pipeline

```sh
just pipeline                              # every stage, in workflow order
devenv build outputs.ci-test               # or one stage; nix/ci.nix is the list
```

`just pipeline` runs `devenv tasks run ci:run`, which is what `.forgejo/workflows/ci.yaml`
runs on a push: dependency warm-up, both pure aggregates and the VM aggregate, then the host
steps, each inside the
profile its CI job enters (`ci-impure`; `nix/profiles.nix`). So a green `just pipeline` and a
green push mean the same thing, including for a tool the profile leaves out. To rerun one host
step the way CI does, run `devenv --profile ci-impure shell -- just <recipe>` from a terminal
outside the dev shell. Entered from inside it, the profile inherits the dev shell's PATH, and a
tool the profile lacks is still found. After a change to `nix/`, `just compare-shells
<before.drv> <after.drv>` says whether plain `devenv shell` changed (AGENTS.md says how).

A stage is a derivation unless it needs something a sandbox cannot have — `.git` history,
today's advisory database, or a network install at run time. Derivations are cached in the
binary cache every machine substitutes from, so the second run of an unchanged stage costs
nothing; host steps always run.

Two things this means for verifying a change:

- **A derivation is built from a fileset, not from the working tree.** `nix/ci.nix` names what
  goes in. A file the check reads at run time and the fileset does not include is a check that
  silently sees less than your checkout does — which is how `ci-proto-check` once passed while
  comparing a tree against a copy of itself. Verify derivation stages from a fresh clone.
- **A store path is read-only inside the sandbox.** A stage that regenerates into the source
  must copy it to a writable directory first, with `--no-preserve=mode` or the copy is
  read-only too.

No Apple job: every runner is Linux.

## Verifying honestly

This repository's history contains several checks that passed vacuously. Prefer evidence
over a green tick:

- **Negative-test a new check.** Break the thing it is meant to catch and confirm it fails,
  then restore. A test that has never failed has not been tested.
- **Drive the real thing where you can.** A TUI can be driven through a pty; a web shell
  through headless Chromium with `--dump-dom`; an Android app through `adb shell input tap`
  plus `uiautomator dump`. All of these have been used here and they beat reasoning.
- **Read the exit code you mean.** Piping through `tail` reports `tail`'s status, not the
  command's.
- **Say what you did not check.** "Compiles" is not "works", and "works" is not "works on a
  device".

## Long or backgrounded work

Gradle, emulator boots and a cold `devenv build` take minutes. Run them with generous timeouts
and inspect the log rather than polling. Stop anything you started — and scope a kill by PID:
a `pkill -f 'target/debug/api'` here once matched an unrelated process of the same name.
