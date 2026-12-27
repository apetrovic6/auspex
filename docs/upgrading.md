# Upgrading

What a deployment has to do when a product takes a template change: a setting that became
required, a secret to provision, a manual step before or after the rollout. A change that only
needs the code merged has no entry. `update` prints the entries added between the revision a
product is pinned to and the one it moves to, so the note reaches whoever runs the update.

Rules, held by `cargo xtask check` and by `cargo xtask check-upgrade-notes` against the PR's base:

- One entry per change: `## YYYY-MM-DD — <title>` (an em dash), then what to do. The date is
  the day it was written, and the heading is the entry's key. A commit SHA would be better, but
  the merge SHA does not exist yet when the PR is written.
- Headings are unique.
- **Append-only.** Never edit or remove an entry: an update that already reported it would
  disagree with one that did not. A correction is a new entry.
- Say who it applies to (which generator, which setting), so a product it doesn't concern can
  skip it.
- Link ADRs that products keep, never ones `cli new` drops: their links are rewritten with the
  revision, so the entry would read as edited between two revisions (`cargo cli check`).

## 2026-11-14 — Web login: `auth.public_url` and `auth.cookie_key` are required

Applies to a service that ran `cargo xtask add-auth-oidc <service> --web` (browser login
through the service, ADR 0029). Without both settings the service refuses to start, naming the
missing one.

- `auth.public_url`: the origin browsers use, e.g. `https://app.example.com`, in `[auth]` or as
  `APP__AUTH__PUBLIC_URL`. HTTPS, no path; plain HTTP only for `localhost` or `127.0.0.1`.
- `auth.cookie_key`: the standard padded base64 of 32 random bytes
  (`openssl rand -base64 32`), in a file named by `APP__AUTH__COOKIE_KEY_FILE`. It is a
  deployment secret: never commit it.
- Register `<public_url>/auth/callback` as a redirect URI with the identity provider.

## 2026-12-12 — Products get their own README; the template README moves to docs/rust-app-template.md

Applies to a product generated before this change (RT-155). From now on `cli new` writes a short
product README at `README.md` and carries the template's README at `docs/rust-app-template.md`;
`update` no longer merges `README.md`, so a template README change lands in the docs file and
never touches the product's README.

A product made before this change still has the template's README at the root. Move it once, by
hand, the way the pilot did:

- replace `README.md` with the product's own short overview — its name, what it does, how to
  build and run — and a pointer to `docs/rust-app-template.md` for everything inherited from the
  template;
- move the template's README content into `docs/rust-app-template.md`, keeping the ADR links the
  template shipped and retargeting the relative `docs/…` links one level up (as the template's
  `new` does now).

Until that hand port is done, a template README change between the product's pin and the revision
it updates to can conflict on `README.md`; resolve it by keeping the product's side and applying
the template's README change to `docs/rust-app-template.md`.

## 2026-12-22 — CI splits `ci-pure` into `ci-pure-check` and `ci-pure-test`

Applies to every product whose forge branch protection requires `ci / ci-pure (pull_request)`
(RT-159). `.forgejo/workflows/ci.yaml` replaces the single `ci-pure` job with two parallel jobs
(`ci-pure-check` for formatting, clippy, xtask check, proto/i18n/typos/taplo/nixfmt, trunk and
service packaging/validation; `ci-pure-test` for workspace build and nextest). `outputs.ci-pure`
stays exposed in `nix/pipeline` as the union of both aggregates for local builds.

Update branch protection in this order so pull requests do not deadlock on a missing status check:

- Once `ci / ci-pure-check (pull_request)` and `ci / ci-pure-test (pull_request)` pass on the
  update PR, remove `ci / ci-pure (pull_request)` (and `ci / ci-pure (push)` if listed) from
  branch protection.
- Merge the update PR onto the default branch.
- Add `ci / ci-pure-check (pull_request)` and `ci / ci-pure-test (pull_request)` (and the
  corresponding `(push)` contexts if listed) to branch protection.

## 2026-12-22 — Root Rust check and test dispatch (RT-158)

Root `just check` and `just ci` now format the workspace once. Direct module checks still
check formatting. If you have customized an app or service Justfile, let its `check` and
`test` recipes accept the new optional `scope='standalone'` argument. In an app aggregate,
forward it to the child recipes; for formatting, forward it to `just rust::fmt-check`.
Keep your extra checks and tests in the same recipes.

The desktop and standalone web-app skeletons skip their package nextest build under root
`just test` only when the package has a single binary and its source can be checked for test
entry points. If it gains tests or a less simple layout, root nextest runs the package as before.
Direct `just <module>/test` is unchanged. For packages with tests, a custom Justfile can
delegate directly to `rust::test`.

## 2026-12-23 — CI stages that change tracked Cargo inputs need writable artifacts

Applies to product `extraStages` that inherit the shared Cargo dependency layer and change a
variable tracked by a dependency in `preBuild` or `buildPhaseCargoCommand`. Set
`doNotLinkInheritedArtifacts = true` on those stages so Cargo can rebuild the affected units.

Look for `cargoLinkInherit: linked … read-only units` followed by a Cargo error reporting
`Permission denied` while writing under `target/`. The dependency layer was linked before the
variable changed, and Cargo cannot overwrite the read-only files.

## 2026-12-25 — Publishing moves to zot, with `REGISTRY_*` secrets

Applies to every product whose master pipeline publishes service images (HOM-121).
`versions.toml` `[publish].registry` becomes `zot.noosphere.uk`, and `just publish::push` and
the CI `publish` step now read `REGISTRY_USERNAME`/`REGISTRY_PASSWORD`. `HARBOR_USERNAME` and
`HARBOR_PASSWORD` are no longer read, and there is no fallback to them.

- Before merging the update, provision `REGISTRY_USERNAME` and `REGISTRY_PASSWORD` as the
  repository's action secrets: the product's zot push user (`<project>-ci`, allowed to push only
  under `<project>/**`). Without them the step takes its "unset" path and skips with a notice,
  so the pipeline stays green and nothing is pushed.
- If the product published somewhere other than the template's default registry, keep its own
  `registry` value when the update proposes the new one.
- Deployments that pull from `harbor.noosphere.uk/<project>/…` keep running the images already
  there; point them at `zot.noosphere.uk/<project>/…` to pick up new revisions.
- The old `HARBOR_*` secrets can be removed once a master publish to zot has succeeded.
