{ exports }:
{
  # Keep the existing package and CI stage name. The shell's own output is an alias.
  auspex = { installables, ... }: installables.auspex-tui;
  auspex-checks = context:
    let
      checks = import ./checks.nix {
        inherit (context) pkgs;
        inherit exports;
        package = context.installables.auspex-tui;
      };
    in context.pkgs.linkFarm "auspex-checks"
      (context.pkgs.lib.mapAttrsToList (name: path: { inherit name path; }) checks);

  # Evaluate the real terminal-only product, not scaffolding. Discard derivation
  # contexts so this stage does not build the paths it checks or depend on itself.
  ci-no-trunk-eval = { pkgs, packages, discovery, ... }:
    let
      inherit (pkgs) lib;
      relevant = builtins.removeAttrs packages [ "ci-no-trunk-eval" "ci-pure" ];
      drvPaths = lib.mapAttrs (_: drv: builtins.unsafeDiscardStringContext drv.drvPath)
        (lib.filterAttrs (name: drv: name != "ci-android-generated" || drv != null) relevant);
      evaluated = builtins.tryEval (builtins.deepSeq drvPaths drvPaths);
    in pkgs.runCommand "ci-no-trunk-eval" { passthru = { inherit drvPaths; }; } (
      if discovery.apps == [ ] || discovery.trunkCrates != [ ] || (relevant ? ci-trunk-build) then ''
        echo 'ci-no-trunk-eval: expected a terminal-only app and no trunk stage' >&2
        exit 1
      '' else if !evaluated.success then ''
        echo 'ci-no-trunk-eval: run devenv eval outputs.ci-no-trunk-eval.drvPaths for the trace' >&2
        exit 1
      '' else ''
        printf '%s\n' ${lib.escapeShellArgs (lib.mapAttrsToList (n: p: "${n} ${p}") evaluated.value)} > "$out"
      ''
    );
}
