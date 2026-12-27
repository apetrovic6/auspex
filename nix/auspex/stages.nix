{ exports }:
{
  # Keep the existing package and CI stage name. The shell's own output is an alias.
  auspex = { installables, ... }: installables.auspex-tui;
  auspex-checks =
    context:
    let
      checks = import ./checks.nix {
        inherit (context) pkgs;
        inherit exports;
        package = context.installables.auspex-tui;
      };
    in
    context.pkgs.linkFarm "auspex-checks" (
      context.pkgs.lib.mapAttrsToList (name: path: { inherit name path; }) checks
    );

  ci-doc = {
    group = "check";
    drv =
      {
        craneLib,
        hostArgs,
        depsL1,
        discovery,
        pkgs,
        ...
      }:
      craneLib.mkCargoDerivation (
        hostArgs
        // {
          cargoArtifacts = depsL1;
          pnameSuffix = "-doc";
          buildPhaseCargoCommand = ''
            RUSTDOCFLAGS=-Dwarnings cargo doc --locked --workspace \
              ${pkgs.lib.concatMapStringsSep " " (member: "--exclude ${member.name}") discovery.hostExcluded} \
              --no-deps --document-private-items --features i18n/format,i18n/detect,auspex-core/fault-injection,telemetry/server
          '';
          installPhaseCommand = ''echo "doc passed" > $out'';
          doInstallCargoArtifacts = false;
        }
      );
  };

  # Evaluate the real terminal-only product, not scaffolding. Discard derivation
  # contexts so this stage does not build the paths it checks or depend on itself.
  ci-no-trunk-eval =
    {
      pkgs,
      packages,
      discovery,
      ...
    }:
    let
      inherit (pkgs) lib;
      relevant = builtins.removeAttrs packages [
        "ci-no-trunk-eval"
        "ci-pure"
        "ci-pure-check"
        "ci-pure-test"
      ];
      drvPaths = lib.mapAttrs (_: drv: builtins.unsafeDiscardStringContext drv.drvPath) (
        lib.filterAttrs (name: drv: !lib.hasPrefix "ci-android-generated" name || drv != null) relevant
      );
      evaluated = builtins.tryEval (builtins.deepSeq drvPaths drvPaths);
    in
    pkgs.runCommand "ci-no-trunk-eval" { passthru = { inherit drvPaths; }; } (
      if discovery.apps == [ ] || discovery.trunkCrates != [ ] || (relevant ? ci-trunk-build) then
        ''
          echo 'ci-no-trunk-eval: expected a terminal-only app and no trunk stage' >&2
          exit 1
        ''
      else if !evaluated.success then
        ''
          echo 'ci-no-trunk-eval: run devenv eval outputs.ci-no-trunk-eval.drvPaths for the trace' >&2
          exit 1
        ''
      else
        ''
          printf '%s\n' ${
            lib.escapeShellArgs (lib.mapAttrsToList (n: p: "${n} ${p}") evaluated.value)
          } > "$out"
        ''
    );
}
