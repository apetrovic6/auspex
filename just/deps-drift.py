#!/usr/bin/env python3
"""Report how far the live Cargo.lock has drifted from the nix/deps-base snapshot.

Registry drift is the set difference of (name, version) pairs whose checksum differs
between the two locks (changed + added). It is a lower bound, not an estimate: one
changed package recompiles itself plus every crate that depends on it, so the actual
recompile count is what the delta deps layer (L1 in nix/ci.nix) prints in CI
("layered deps: L1 compiled N registry crates"). The rebase policy in [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/8aaabf5c1f90d6a725b2f82526b55cf057a7d3da/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md) is
written against that count; this script is the cheap, build-free "is the snapshot
stale at all" check.

Git sources are reported separately, because a moved rev is the one thing the fixed
vendor path cannot represent: crane names a git vendor dir by hash of the URL WITHOUT
the locked rev, so `nix/ci.nix` disables the remap entirely when the lock has any git
source (correct, slower). Their drift is keyed by the full `source` string, which
includes the locked rev.

Run from the repository root. Advisory only, never a gate: drift is expected after
every lock bump until someone rebases.
"""

import sys
import tomllib
from pathlib import Path


def packages(path):
    with open(path, "rb") as f:
        lock = tomllib.load(f)
    registry = {}  # (name, version) -> checksum
    git = {}  # (name, version) -> full source (includes the locked rev)
    for p in lock.get("package", []):
        src = p.get("source", "")
        key = (p["name"], p["version"])
        if src.startswith("registry+"):
            registry[key] = p.get("checksum")
        elif src.startswith("git+"):
            git[key] = src
    return registry, git


def diff(live, base):
    changed = sorted(k for k in live if k in base and live[k] != base[k])
    added = sorted(k for k in live if k not in base)
    removed = sorted(k for k in base if k not in live)
    return changed, added, removed


def read_toml(path):
    with path.open("rb") as file:
        return tomllib.load(file)


def workspace_manifests(root, manifest):
    workspace = manifest["workspace"]
    excluded = {p for pattern in workspace.get("exclude", []) for p in root.glob(pattern)}
    for member in sorted({p for pattern in workspace["members"] for p in root.glob(pattern)}):
        if member not in excluded and (member / "Cargo.toml").is_file():
            yield member.relative_to(root), read_toml(member / "Cargo.toml")


def dependency_settings(member, inherited):
    """Compare declared inputs, not comments, formatting or Cargo's feature graph."""
    for target, tables in [("", member), *sorted(member.get("target", {}).items())]:
        for kind in ("dependencies", "dev-dependencies", "build-dependencies"):
            for name, spec in tables.get(kind, {}).items():
                fields = {"version": spec} if isinstance(spec, str) else dict(spec)
                if fields.pop("workspace", False):
                    shared = inherited[name]
                    shared = {"version": shared} if isinstance(shared, str) else shared
                    fields = {
                        **shared,
                        **fields,
                        "features": shared.get("features", []) + fields.get("features", []),
                    }
                if "path" in fields:
                    continue
                fields.setdefault("default-features", True)
                fields.setdefault("optional", False)
                fields["features"] = sorted(set(fields.get("features", [])))
                yield " ".join(filter(None, (target, kind, name))), fields
    for feature, enables in member.get("features", {}).items():
        if any("/" in item for item in enables):
            yield f"feature {feature}", sorted(enables)


def manifest_drift():
    live = Path(".")
    base = Path("nix/deps-base")
    live_root = read_toml(live / "Cargo.toml")
    base_root = read_toml(base / "Cargo.toml")
    live_inherited = live_root["workspace"].get("dependencies", {})
    base_inherited = base_root["workspace"].get("dependencies", {})
    snapshots = {
        path: dict(dependency_settings(manifest, base_inherited))
        for path, manifest in workspace_manifests(base, base_root)
    }
    for path, manifest in workspace_manifests(live, live_root):
        previous = snapshots.get(path)
        candidates = [previous] if previous is not None else snapshots.values()
        for key, value in sorted(dependency_settings(manifest, live_inherited)):
            if not any(candidate.get(key) == value for candidate in candidates):
                yield f"{path}/Cargo.toml: {key}"
    for section in ("profile", "patch", "replace"):
        if live_root.get(section) != base_root.get(section):
            yield f"Cargo.toml: [{section}]"
    configs = []
    for root in (live, base):
        path = root / ".cargo/config.toml"
        config = read_toml(path) if path.is_file() else {}
        config.pop("alias", None)
        configs.append(config)
    if configs[0] != configs[1]:
        yield ".cargo/config.toml (excluding aliases)"


def main():
    live_reg, live_git = packages("Cargo.lock")
    base_reg, base_git = packages("nix/deps-base/Cargo.lock")

    reg_changed, reg_added, reg_removed = diff(live_reg, base_reg)
    git_changed, git_added, git_removed = diff(live_git, base_git)

    drift = len(reg_changed) + len(reg_added) + len(git_changed) + len(git_added)

    print(
        f"registry packages: live={len(live_reg)} snapshot={len(base_reg)} "
        f"(changed={len(reg_changed)}, added={len(reg_added)}, removed={len(reg_removed)})"
    )
    if live_git or base_git:
        print(
            f"git packages: live={len(live_git)} snapshot={len(base_git)} "
            f"(changed={len(git_changed)}, added={len(git_added)}, removed={len(git_removed)})"
        )
        if git_changed or git_added:
            print(
                "NOTE: a git rev moved or a git source appeared, so nix/ci.nix disables the "
                "fixed vendor path — the layering falls back to the per-lock path."
            )
    print(f"drift: {drift}")

    if drift == 0:
        print("no added or changed sources in the live lock; manifest drift is separate.")
    else:
        print(
            "at least this many crates recompile in L1, plus their dependents; "
            "the authoritative count is the 'layered deps: L1 compiled N registry crates' "
            "line in CI. See [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/8aaabf5c1f90d6a725b2f82526b55cf057a7d3da/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md) for when to run just deps::rebase-deps."
        )
    changed = list(manifest_drift())
    print(f"manifest drift: {len(changed)} declarations/settings not covered by the snapshot")
    for setting in changed:
        print(f"  {setting}")
    print("Advisory: does not measure Cargo feature unification or units rebuilt in L1.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
