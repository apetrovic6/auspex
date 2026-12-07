# The shell's CI profile, and the switches it turns off.
#
# Every CI host step was `devenv shell -- just …`, and until AUS-50 each of them realised the whole
# developer environment: Android Studio, the emulator and its system image, the desktop's
# libraries, the web tooling, the collector `devenv up` starts. auspex has no Android, desktop or
# web shell, and no host step uses any of that. That's 18.8 GiB on runners capped at 2 CPUs and
# 3–4 GiB. In the ci-impure profile a host step realises 5.8 GiB (measured in AUS-50). The
# mechanism is rust-app-template's (RT-105 and RT-106).
#
# A devenv profile can override an option, but it can't take anything out of a list. Profiles are
# `extendModules` over the base, `packages` and `enterShell` concatenate, and only leaf options
# get the profile's priority (devenv 2.4, bootstrap/bootstrapLib.nix). So this file declares one
# switch per concern, each switch defaults to on, and the module that owns a concern puts its
# contribution behind that switch. A profile turns switches off. Plain `devenv shell` sets none of
# them, so it has the same packages, environment and devenv tasks it had before the switches
# existed, `ci:run` aside. That was checked by comparing the derivations, not assumed. The shell's
# derivation path is not the thing to compare: `DEVENV_TASK_FILE` names the tasks' tasks.json,
# which an edit to `ci:run` changes, and the path with it. `just compare-shells <before.drv>
# <after.drv>` compares the rest, the tasks included (RT-106).
#
# The other way round was rejected: a lean base, with the developer's tools as a profile applied
# by default through devenv.yaml's `profile:`. That default applies to every devenv command, not
# only `shell`, so `devenv build outputs.ci-pure` would evaluate it too. And a profile's leaf
# definitions carry an override priority the base's don't, so the developer's shell would only
# match today's by luck.
#
# Which switch a new tool goes behind (AGENTS.md says the same):
# - If any CI job that enters the shell runs it, it is in the base, behind no switch.
#   Trace the recipe the step runs (`.forgejo/workflows/ci.yaml` and `advisories.yaml`) before
#   deciding it isn't.
# - If only a person at a keyboard uses it (an IDE, an emulator, a language server, a debugger),
#   it goes behind `interactive`.
# - If it belongs to one platform, to the local stack, or to code generation CI does as a
#   derivation (Android, desktop, web, `devenv up`, the proto plugins), it goes behind that
#   concern's switch, in that concern's module.
# - Add a switch only for a concern that a CI job can do without.
# A module a product deletes takes its gate's users with it. The switches stay declared here, so
# the profile still evaluates without `nix/android.nix`. Deleting that module is AUS-6's question;
# until then, the `android` switch is what keeps Android out of CI.
#
# Two profiles, as in the template. ci-android is the ci-android job's: today auspex has no
# Android platform project, so that job skips before any `devenv` command and nothing enters the
# profile (the template's RT-75). It is defined anyway because the job's steps name it, and
# `cargo xtask check` refuses a step naming a profile this file doesn't define. Defining a profile
# realises nothing; only entering it does.
{
  pkgs,
  lib,
  config,
  ...
}: let
  cfg = config.toolset;
  switch = description:
    lib.mkOption {
      type = lib.types.bool;
      default = true;
      inherit description;
    };

  # What no CI host step uses. A set of its own, as in the template, so that the ci-android
  # profile is this and nothing more.
  notInCi = {
    interactive = false;
    protoPlugins = false;
    desktop = false;
    web = false;
    processes = false;
  };
in {
  options.toolset = {
    interactive = switch ''
      Tools only a person at a keyboard uses: Android Studio, the emulator with its system image
      and `android-emulator`, rust-analyzer, and languages.c's ccls, gdb, valgrind and
      clang-tools.
    '';
    android = switch ''
      The Android build: the SDK platform and build-tools, the NDK and its cargo linkers, JDK 21,
      aapt, Gradle's environment and local.properties (nix/android.nix), and the toolchain's four
      Android targets.
    '';
    desktop = switch "The desktop shell's GPUI libraries and LD_LIBRARY_PATH (nix/desktop.nix).";
    web = switch ''
      Trunk, cargo-leptos, Tailwind, wasm-bindgen and the trunk processes (nix/web.nix), and the
      toolchain's wasm32 target.
    '';
    protoPlugins = switch ''
      protoc and the plugins `buf generate` runs (`just proto::generate`; nix/proto.nix). buf
      itself is in every shell, because ci-impure's breaking check runs it.
    '';
    processes = switch ''
      What only `devenv up` uses: postgres, the OpenTelemetry Collector, Jaeger, and one process
      per service (nix/services.nix, nix/observability.nix).
    '';
  };

  config = lib.mkMerge [
    (lib.mkIf (!cfg.interactive) {
      languages.rust.lsp.enable = false;
      # languages.c has no switch for valgrind or clang-tools, so the module goes off and the
      # build tools it supplies come back: stdenv, and make and pkg-config for build scripts.
      # The shell's own stdenv still puts `cc` on PATH, and the rust module still adds clang
      # for its linker.
      languages.c.enable = false;
      packages = [pkgs.stdenv pkgs.gnumake pkgs.pkg-config];
    })
    {
      # The host steps of ci.yaml's ci-impure job (buf, cargo-deny, `cross::check`'s zig and
      # cross targets, publish's nix and skopeo) and of the nightly (`deny --fix`, and `cargo
      # xtask advisory-pr`'s git and curl). Nothing from Android. The toolchain keeps its cross
      # targets: discovery adds aarch64-linux and aarch64-darwin for `cross::check`; no switch owns
      # them, and nix/rust.nix's rule is all or nothing, so this profile has the full toolchain.
      profiles.ci-impure.module.toolset = notInCi // {android = false;};

      # The workflow's ci-android host steps: Gradle and boltffi. Everything Android needs to
      # build, and nothing a person uses to run what it builds.
      profiles.ci-android.module.toolset = notInCi;
    }
  ];
}
