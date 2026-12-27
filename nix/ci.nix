# The CI pipeline, consumed from the pipeline library.
#
# This module is now a thin wrapper: `mkPipeline` (nix/pipeline/pipeline.nix) owns the
# crane layering and the stage definitions. This module supplies auspex's source,
# toolchain and additional stages.
#
# The library returns plain derivations; devenv is only one consumer (`outputs` below).
{
  pkgs,
  lib,
  config,
  inputs,
  ...
}:
let
  # The single shared toolchain — the same derivation the dev shell uses (nix/rust.nix).
  toolchain = import ./toolchain.nix {
    inherit pkgs lib;
    rust-overlay = inputs.rust-overlay;
  };

  craneLib = (inputs.crane.mkLib pkgs).overrideToolchain (_: toolchain);

  mkPipeline = import ./pipeline/pipeline.nix { inherit lib; };

  result = mkPipeline (
    {
      src = ../.;
      inherit pkgs craneLib;
      inherit inputs;
      depsBase = ../nix/deps-base;
      # The bottom layer is shared across products only if nothing a product changes reaches it;
      # the cross-target list does (nix/toolchain.nix, `hostOnly`).
      depsToolchain = import ./toolchain.nix {
        inherit pkgs lib;
        rust-overlay = inputs.rust-overlay;
        hostOnly = true;
      };
      # No `pname`: the library's default is the fixed name this file used to pass, so the flake
      # (which passed none, and got the source's store basename) and devenv name the layers alike.
      extraStages = import ./auspex/stages.nix { exports = import ./auspex/ci-exports.nix inputs; };
    }
    // import ./auspex/platform-args.nix {
      inherit pkgs lib;
      system = pkgs.stdenv.hostPlatform.system;
    }
  );

  # The Android Gradle/Maven dependency set and its replay wrapper, exposed as outputs so the
  # ci-android job can `devenv build outputs.gradle-deps{,-replay}` and run the Gradle steps
  # offline. Only meaningful when there is an Android app; the derivations are inert otherwise.
  gradleDeps =
    if result.discovery.androidApps != [ ] then
      import ./gradle-deps.nix { inherit pkgs lib; }
    else
      null;

  outputs =
    result.packages
    // (
      if gradleDeps != null then
        {
          "gradle-deps" = gradleDeps.deps;
          "gradle-deps-replay" = gradleDeps.replay;
        }
      else
        { }
    );
  hasAndroid = result.discovery.androidApps != [ ];
in
{
  inherit outputs;

  tasks."ci:run" = {
    description = "Run the full CI pipeline locally";
    # Each host step runs in the profile its CI job enters (nix/profiles.nix), so a tool a
    # profile lacks fails here as it fails on the runner (RT-105). The task itself runs in the
    # developer's shell, and a nested `devenv shell` inherits its environment: PATH would still
    # carry protoc, Android Studio's SDK and the rest, and ANDROID_HOME and the cargo Android
    # linkers would still be set, which is a different environment, and a different sccache key,
    # from the runner's. So `in_profile` enters the profile with `--clean`, keeping only what the
    # host contributes on a runner too:
    #   - PATH, without its /nix/store and .devenv entries. Those are the developer shell's (and,
    #     on a machine where the host PATH itself holds store paths, some of the host's, which
    #     makes this run stricter than the runner, never looser).
    #   - the identity, locale, terminal and Nix variables a shell needs to work;
    #   - CARGO_HOME, RUSTC_WRAPPER and every SCCACHE_*/AWS_* variable, which are how a runner
    #     supplies the compile cache;
    #   - ROUND_TRIP_ROOT, which the workflow passes to the round trips, and CHECK_TEMPLATE_CACHE.
    #
    # The cleaned shell can lose the profile's PATH to the host's startup files (RT-106). Bash
    # running `-c <command>` reads no startup file, except under its remote-shell rule: stdin is
    # a socket (or SSH_CLIENT is set) and SHLVL is below 2. `--clean` drops SHLVL, so a step's
    # own `bash -c` qualifies, and so does this task's check below. Exempt are script files
    # (`[script('bash')]` recipes, shebangs) and bash invoked as `sh`, which is how `just` runs
    # every other recipe line (`sh -cu`; on NixOS /bin/sh is bash): probed, `bash -c` reset PATH
    # and `sh -c` kept it. A bash under the rule sources /etc/bashrc (a compile-time option, on
    # in nixpkgs' bash). On NixOS that file sources /etc/profile unless __ETC_PROFILE_DONE is
    # set, and /etc/profile sources set-environment unless __NIXOS_SET_ENVIRONMENT_DONE is set,
    # which resets PATH to the system's: the step's tools are gone, or worse, the host's run
    # instead. Reproduced with a socketpair stdin and no markers, every run. So, belt and braces:
    #   - every step runs with stdin from /dev/null, which takes the socket half of the rule out
    #     of play on any host, for the check's own `bash -c` and every `bash -c` the step starts.
    #     No step reads stdin. SSH_CLIENT would trigger the rule whatever stdin is, but `--clean`
    #     does not keep it, so a step never sees it;
    #   - the two __*_DONE markers are kept, which defuses the NixOS files if something else
    #     sources them. They are NixOS's own names and mean nothing elsewhere;
    #   - `in_profile` checks that `just` is the profile's own before running the step, so a
    #     shell that comes up with the wrong PATH fails here, by name, rather than as
    #     `just: command not found`. It sees the step's starting PATH only, not a reset in a
    #     bash the step starts later; the two lines above are what covers those.
    # RT-105's recheck saw a reset in about 2 of 30 runs with the markers kept. Its cause is not
    # confirmed: this rule with the markers kept did not reproduce it (20 of 20 kept the
    # profile's PATH here).
    exec = ''
      set -euo pipefail
      cd "''${DEVENV_ROOT:-.}"
      # Resolved before PATH is filtered: a devenv from `nix shell nixpkgs#devenv` (or any other
      # store path on the host's PATH) is one of the entries the filter removes.
      devenv_bin=$(command -v devenv) || { echo "ci:run: devenv is not on PATH" >&2; exit 1; }
      # With nothing left after the filter, grep exits 1, and pipefail would end the task right
      # here without a word: that status is allowed (an empty host PATH is fine, the profile has
      # its own). Any other, grep's 2 for an error, still fails.
      host_path=$(printf '%s\n' "$PATH" | tr ':' '\n' \
        | { grep -v -e '^/nix/store/' -e "^$DEVENV_ROOT/" || [ $? -eq 1 ]; } | paste -sd: -)
      keep=__NIXOS_SET_ENVIRONMENT_DONE,__ETC_PROFILE_DONE,PATH,HOME,USER,LOGNAME,TERM,LANG,LC_ALL,TZ
      keep="$keep,TMPDIR,XDG_RUNTIME_DIR,XDG_CACHE_HOME,XDG_CONFIG_HOME,SSH_AUTH_SOCK"
      keep="$keep,NIX_PATH,NIX_CONFIG,NIX_REMOTE,NIX_SSL_CERT_FILE,SSL_CERT_FILE"
      keep="$keep,CARGO_HOME,RUSTC_WRAPPER,ROUND_TRIP_ROOT,CHECK_TEMPLATE_CACHE"
      for var in $(compgen -e | grep -E '^(SCCACHE|AWS)_' || true); do keep="$keep,$var"; done
      in_profile() {
        local profile=$1
        shift
        # The `just` nix/tooling.nix puts in the shell, compared after resolving symlinks: a
        # profile's bin directory is a symlink tree, and a host's `just` can be a store path too
        # (NixOS's system profile), so "under /nix/store" alone would pass a reset PATH.
        PATH="$host_path" "$devenv_bin" --profile "$profile" --clean "$keep" shell -- \
          ${pkgs.bash}/bin/bash -c '
            want=$1
            shift
            got=$(${pkgs.coreutils}/bin/readlink -f "$(command -v just || true)" || true)
            if [ "$got" != "$want" ]; then
              echo "in_profile: just is ''${got:-missing}, expected $want: the shell PATH was reset" >&2
              echo "in_profile: (nix/ci.nix, tasks.ci:run, says how) PATH=$PATH" >&2
              exit 1
            fi
            exec "$@"
          ' in_profile "$(${pkgs.coreutils}/bin/readlink -f ${lib.getExe pkgs.just})" "$@" </dev/null
      }
      echo '== shared dependency layers'
      devenv build outputs.ci-deps
      echo '== derivation stages'
      devenv build outputs.ci-pure-check outputs.ci-pure-test outputs.ci-vm
      # Already proved by entering this task's shell; kept so the list stays the workflow's.
      echo '== developer shell evaluates'
      devenv eval shell.drvPath
      echo '== proto breaking regression'
      in_profile ci-impure just proto::breaking-test
      echo '== proto breaking'
      # Local development compares the branch with origin/master, never a possibly absent
      # local master. On master use PROTO_BASE=<previous-tip> to check a landed push.
      in_profile ci-impure just proto::breaking "''${PROTO_BASE:-origin/master}" --require-base
      echo '== upgrade notes'
      # The same base as the wire check, as in the workflow's step.
      in_profile ci-impure just upgrade-notes "''${PROTO_BASE:-origin/master}" --require-base
      echo '== deny'
      in_profile ci-impure just deny
      echo '== cross check'
      in_profile ci-impure just cross::check
      ${lib.optionalString hasAndroid ''
        echo '== android generated tree'
        gen=$(devenv build outputs.ci-android-generated \
          | ${lib.getExe pkgs.jq} -er '."outputs.ci-android-generated"')
        for project in apps/*/platforms/android; do
          [ -d "$project" ] || continue
          app="''${project#apps/}"; app="''${app%%/*}"
          if [ -d "$gen/$project/generated" ]; then
            mkdir -p "$project/generated"
            cp -r --no-preserve=mode,ownership "$gen/$project/generated/." "$project/generated/"
          else
            in_profile ci-android just "apps/$app/generate-android"
          fi
        done
        echo '== android gradle'
        replay=$(devenv build outputs.gradle-deps outputs.gradle-deps-replay \
          | ${lib.getExe pkgs.jq} -er '."outputs.gradle-deps-replay"')
        for project in apps/*/platforms/android; do
          [ -d "$project" ] || continue
          app="''${project#apps/}"; app="''${app%%/*}"
          in_profile ci-android "$replay" just "apps/$app/platforms/android/ci"
        done
      ''}
      ${lib.optionalString (!hasAndroid) ''
        echo 'No Android platforms; skipping Android generation and Gradle.'
      ''}
    '';
  };
}
