{
  pkgs,
  lib,
  system,
}:
{
  releaseOverrides.auspex-tui = import ./package.nix { inherit pkgs; };
  # ci-test needs prlimit for auspex-effects; ci-pure-check does not.
  # ci-doc's feature set is in no workspace pass, so L1 compiles it here.
  extraCheckPasses = [ "--features ${import ./doc-features.nix}" ];
  testInputs = lib.optionals (lib.hasSuffix "-linux" system) [ pkgs.util-linux ];
}
