# The Rust toolchain itself, as a single shared derivation.
#
# The toolchain is computed once in nix/toolchain.nix and used verbatim by the dev shell
# and by CI, so local clippy and CI clippy see the same compiler (amendment A). Cross
# targets are derived from the tree by nix/pipeline/discovery.nix — a web shell implies
# wasm32, an Android project the four Android triples — so no module contributes a target
# list by hand and deleting a platform is deleting that platform's files, not auditing
# `languages.rust.targets` in several modules.
#
# A shell whose switches (nix/profiles.nix) turn off every concern its cross targets belong to
# gets the host-only toolchain instead. In the template that is the ci-impure profile: Android
# and web are off, nothing it runs cross-compiles, and the four Android `rust-std`s and wasm32's
# are 557 MiB. The host-only toolchain is the derivation the bottom dependency layer is built
# with (nix/ci.nix, `depsToolchain`), so CI already has it in the cache.
#
# All or nothing, never a filtered list. A target that belongs to no switch keeps the whole
# toolchain, because some step needs it with every switch off: a product that adds a target to
# discovery for a host check is an example. Dropping only some targets would also make a
# toolchain the pipeline never builds, so nothing would have it in the cache.
{
  pkgs,
  lib,
  config,
  inputs,
  ...
}:
let
  discovery = import ./pipeline/discovery.nix { inherit lib; } ../.;
  switchedOff =
    target:
    (lib.hasSuffix "-linux-android" target || lib.hasSuffix "-linux-androideabi" target)
    && !config.toolset.android
    || target == "wasm32-unknown-unknown" && !config.toolset.web;
in
{
  # https://devenv.sh/languages/rust/
  languages.rust = {
    enable = true;
    # The aggregated toolchain (channel + version + targets), the same derivation the CI
    # pipeline passes to crane. Set explicitly rather than via `channel`/`version`, so the
    # two consumers cannot drift.
    toolchainPackage = import ./toolchain.nix {
      inherit pkgs lib;
      rust-overlay = inputs.rust-overlay;
      hostOnly = lib.all switchedOff discovery.rustTargets;
    };
  };
}
