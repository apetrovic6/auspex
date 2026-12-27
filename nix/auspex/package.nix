{ pkgs }:
{
  bin = "auspex-tui";
  installedName = "auspex";
  # Keep the PATH of subprocesses intact. The binary prefers nix-eval-jobs on
  # the operator's PATH, then this fallback. Linux runs git through prlimit.
  runtimeEnv = {
    AUSPEX_NIX_EVAL_JOBS = "${pkgs.nix-eval-jobs}/bin/nix-eval-jobs";
  }
  // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
    AUSPEX_PRLIMIT = "${pkgs.util-linux}/bin/prlimit";
  };
}
