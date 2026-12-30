{
  pkgs,
  lib,
  system,
}:
{
  releaseOverrides.auspex-tui = import ./package.nix { inherit pkgs; };
  # ci-doc's feature set is in no workspace pass, so L1 compiles it here.
  extraCheckPasses = [ "--features ${import ./doc-features.nix}" ];
  # The slow tests wait for child processes and timeouts, not for the CPU (AUS-56).
  minTestThreads = 6;
  # ci-test needs prlimit for auspex-effects; ci-pure-check does not. The hook gives the real-nix
  # tests a nix that works inside the sandbox, on a store of its own, and nixpkgs' `lib`; with them
  # set those tests fail rather than skip. nix is not put on PATH, so no other test changes.
  testInputs = lib.optionals (lib.hasSuffix "-linux" system) (
    let
      nix = pkgs.writeShellScript "auspex-test-nix" ''
        export HOME="$TMPDIR/auspex-nix/home" NIX_REMOTE="local?root=$TMPDIR/auspex-nix/root"
        export NIX_CONFIG="build-users-group ="
        mkdir -p "$HOME"
        exec ${pkgs.nix}/bin/nix "$@"
      '';
    in
    [
      pkgs.util-linux
      (pkgs.makeSetupHook { name = "auspex-test-nix-hook"; } (
        pkgs.writeText "auspex-test-nix-hook.sh" ''
          export AUSPEX_TEST_NIX=${nix}
          export AUSPEX_TEST_NIXPKGS_LIB=${pkgs.path + "/lib"}
        ''
      ))
    ]
  );
}
