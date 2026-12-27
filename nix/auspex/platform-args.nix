{
  pkgs,
  lib,
  system,
}:
{
  releaseOverrides.auspex-tui = import ./package.nix { inherit pkgs; };
  # ci-test needs prlimit for auspex-effects; ci-pure-check does not.
  testInputs = lib.optionals (lib.hasSuffix "-linux" system) [ pkgs.util-linux ];
}
