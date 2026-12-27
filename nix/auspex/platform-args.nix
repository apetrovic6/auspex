{
  pkgs,
  lib,
  system,
}:
{
  releaseOverrides.auspex-tui = import ./package.nix { inherit pkgs; };
  # auspex-effects launches git through prlimit on Linux.
  testInputs = lib.optionals (lib.hasSuffix "-linux" system) [ pkgs.util-linux ];
}
