# Repository-wide command line tools: what `just check`, the scaffolder and the release
# recipes invoke. Anything a single concern needs belongs in that concern's module instead.
{ pkgs, ... }: {
  packages =
    with pkgs;
    [
      git
      just
      python3

      # `cargo xtask advisory-pr` shells out to curl for its forge calls. Pinned here rather
      # than assumed of the host: a runner's PATH carries nix, devenv, git, bash, coreutils,
      # cargo and cacert, and nothing else — so a command that reaches for curl without this line
      # works on a laptop and fails on the runner. See the module documentation in
      # tools/xtask/src/advisory_pr.rs for why curl and not an HTTP client.
      curl

      cargo-nextest
      cargo-seek
      cargo-deny
      typos
      taplo
      nixfmt

      # Structural search and rewrite by syntax tree (`ast-grep run -l rust -p '$X.unwrap()'`),
      # for agents and people alike; the shared `ast-grep` agent skill (magos) explains its use.
      ast-grep

      # `just publish::push` copies a built archive to a registry, and `publish::validate` runs
      # the same inspection the CI derivation does. On the host it has to come from the shell:
      # the runner's PATH carries nix, devenv, git, bash and coreutils, and nothing else.
      skopeo
      jq

      # auspex evaluates each machine's toplevel with nix-eval-jobs (one evaluator per machine,
      # so one failure cannot abort the rest), and `crates/auspex-effects/tests/nix_fixture.rs`
      # runs it against a fixture flake. Pinned here so that test runs in the dev shell rather
      # than skipping for want of the binary. Not in the `ci-pure` sandbox: there is no Nix
      # daemon to evaluate against there, so the test skips itself.
      nix-eval-jobs

      # `just cross::check` type-checks the package for aarch64-linux and darwin, and ring and
      # SQLite compile C on the way. zig bundles the libc headers of every target, so its `cc`
      # is the one C compiler that works for all three from a Linux host; see just/cross.just.
      zig
    ]
    ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
      # Git's address-space cap must be installed before exec, not raced from the parent.
      pkgs.util-linux
      # auspex's rollback script runs on a machine's own `sh`: its tests use these too.
      (import ./auspex/test-shells.nix pkgs)
    ]
    # util-linux's `flock`, for the same tests, where there is no util-linux.
    ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.flock ];
}
