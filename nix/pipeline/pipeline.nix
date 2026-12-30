# The CI pipeline as a library. `mkPipeline` is plain Nix: it takes pkgs, a crane
# library already overridden with the toolchain, the source path and options, and returns
# plain derivations. It evaluates with no devenv involved — devenv is only one consumer.
#
# THE CALLER owns the pins. `pkgs`, `craneLib` (and therefore the toolchain `craneLib` was
# overridden with) and `inputs` are all arguments; nothing here imports a flake lock or a
# devenv config. A product passes its own pkgs/toolchain, so its dev shell and CI use the
# product's pins, never the template's.
#
# Apps are DISCOVERED, not listed: `nix/pipeline/discovery.nix` reads every workspace
# member's manifest and derives which crates get the wasm pass, the native-OFF
# clippy/deps pass, trunk, and which apps have platforms/android|apple. A hand-made crate
# joins CI by carrying the same `[package.metadata.app]` metadata.
#
# The library owns:
#   - the crane layering (L0/L1, the fixed vendor path, the git-source gate, the
#     "registry crates" count);
#   - the stage definitions.
# The product owns: Justfiles, gates.toml, versions.toml, nix/deps-base (decision 8).
{ lib }:
{
  # The source tree — a real path the manifests are read from (not a fileset).
  src,
  pkgs,
  # crane.lib.<system>, already overridden with the shared toolchain (see
  # nix/pipeline/toolchain.nix).
  craneLib,
  # The frozen dependency snapshot (nix/deps-base). Optional: a missing snapshot falls
  # back to a full (slow) deps build, never a wrong one.
  depsBase ? null,
  # The toolchain the bottom layer (L0) is built with: the shared toolchain without its cross
  # targets (nix/toolchain.nix, `hostOnly`). L0 compiles for the host only, and the target list
  # is derived from which shells and platforms a tree has, so with the full toolchain L0 was a
  # different derivation in a product with another app set, over the same snapshot (RT-76).
  # Every layer above keeps `craneLib`'s toolchain: the rustc and the host std are the same
  # component either way, and cargo keys a unit by `rustc -vV`, not by the sysroot it lives in —
  # measured, the template's L1 over this L0 recompiles only the lock's drift. `null` builds L0
  # with `craneLib`.
  depsToolchain ? null,
  # Name used for the crane derivations (a workspace manifest has no package.name). A constant,
  # not the source's store basename (the old default): a flake's `./.` is `<hash>-source` and a
  # devenv tree is its checkout's directory name, so the two entry points named the same layers
  # differently, and the name moved with every commit a flake was evaluated at (RT-85). The
  # bottom layer does not read it at all (`depsL0Pname`, below).
  pname ? "rust-app-template",
  # The product this tree is, from `[publish].project` in versions.toml — the value `cli new`
  # writes and the registry project the images are pushed under. Passed through to the NixOS
  # modules, which derive every host-level name from it: two products both ship a service called
  # `api`, so their modules would otherwise define `services.api`, `api.service` and `/etc/api`
  # twice on one host. It is an argument, defaulted from that one place rather than from a second
  # spelling here.
  product ? null,
  # Flake inputs the stage definitions need (e.g. `connectrpc` for the proto stage).
  # Plain Nix: any attrset the caller passes; only the stages that use it force it.
  inputs ? { },
  # Toggle built-in stages: `stages.<name>.enable = false` drops one. Defaults to "on when
  # the tree has what the stage needs" (a trunk build needs a trunk crate, etc.).
  stages ? { },
  # The product owns installed binary names and runtime helpers.
  releaseOverrides ? { },
  # Executables needed by ci-test, not by build, check or release stages.
  testInputs ? [ ],
  # The least number of tests ci-test runs at a time, for a suite that mostly waits (child
  # processes, timeouts). `null` keeps nextest's default, one per CPU, which suits CPU-bound
  # tests. A minimum and not a fixed number: a machine with more CPUs keeps using them all.
  minTestThreads ? null,
  # Product/template-added stages that reuse the dependency layers. Each entry is a
  # function `{ hostArgs, layerArgs, depsL0, depsL1, wasmArtifacts, commonArgs, src, srcSet,
  # discovery } -> drv`, or `{ drv = fn; pure ? true; group ? "check"; }`. Pure stages join
  # `ci-pure-check` by default (`group = "test"` puts one in `ci-pure-test`); `pure = false`
  # leaves the stage out of both pure aggregates (`ci-archetypes`).
  # A stage over `depsL1` extends `commonArgs.nativeBuildInputs` (or `hostArgs`') rather than
  # replacing it, or it drops the stale-lock preflight (`cargoLockPreflight`) and the fast L1
  # symlink hook (`cargoLinkInherit`); a layer of its own starts from `layerArgs`.
  extraStages ? { },
  # Extra `cargo check` argument strings for L1, one pass each over the workspace selection, never
  # unified with each other. For a stage that resolves features the workspace passes do not (a
  # `cargo doc --features ...`): without a pass it recompiles those third-party units on every
  # commit. L1 only, so L0 stays the layer every product shares.
  extraCheckPasses ? [ ],
  # Forge-specific surface (decision 8): where CI pushes to and substitutes from. Not read
  # by any derivation today; threaded through so the workflow and docs have one home for it.
  cache ? {
    substituter = null;
    push = null;
  },
  # Native build inputs every crane derivation gets. `null` (the default) derives them:
  # `pkg-config`, `openssl` and `zstd` always, and the gpui closure (`guiInputs`, below) on
  # Linux when the tree or its dependency snapshot has a desktop shell. A list replaces that
  # whole default, for every layer.
  nativeBuildInputs ? null,
}:
let
  inherit (lib)
    optional
    optionals
    optionalAttrs
    optionalString
    concatStrings
    concatMapStrings
    concatStringsSep
    concatMap
    concatMapStringsSep
    filter
    foldl'
    mapAttrs
    mapAttrs'
    hasAttr
    listToAttrs
    splitString
    length
    head
    tail
    elemAt
    last
    removePrefix
    ;

  discovery = import ./discovery.nix { inherit lib; } src;
  disc = discovery;

  r = toString src;

  # The product name every host-level artefact is namespaced by. Read from versions.toml when the
  # caller does not name one: that file's `[publish].project` is already the product's identity
  # (`cli new` fills it in, `just publish::push` tags with it), and a second spelling of the
  # product name here would be a second thing to keep in step. Missing means the tree is not this
  # template's, which is worth naming rather than defaulting to something plausible-but-colliding.
  productName =
    if product != null then
      product
    else
      (builtins.fromTOML (builtins.readFile (r + "/versions.toml"))).publish.project
        or (throw "mkPipeline: pass `product`, or set [publish].project in versions.toml — \
                the NixOS modules derive every host-level name from it");

  # --- source fileset ---------------------------------------------------------

  # `maybe rel` — a fileset for a path that may not exist (template-only files are absent
  # in a product).
  maybe = rel: lib.fileset.maybeMissing (src + rel);

  crateDirs = map (d: src + "/${d}") disc.memberDirs;

  # The non-cargo assets a trunk web shell needs: index.html, Trunk.toml, styles/.
  trunkAssets = concatMap (c: [
    (src + "/${c.dir}/index.html")
    (src + "/${c.dir}/Trunk.toml")
    (src + "/${c.dir}/styles")
  ]) disc.trunkCrates;

  # Per-service config, read at test time through CARGO_MANIFEST_DIR.
  serviceConfigs = map (s: src + "/${s.dir}/config") disc.services;

  # A service's built single-page application, when its manifest declares one. A build input
  # like any other, so it is part of the source fileset: `commonCargoSources` only takes
  # `.rs`/`.toml`/build scripts, and a bundle is none of those.
  serviceSpas = map (s: src + "/${s.dir}/${s.spa}") (filter (s: s.spa != null) disc.services);

  # Platform projects as their TRACKED files only, so a dev checkout's `.gradle/`,
  # `app/build/`, `generated/` and `.android/` never change the input hash. In a flake
  # source (no `.git`) the tree is already clean, so the whole directory is safe.
  #
  # A `path:` flake reference to a checkout is the third case (RT-85, auspex gap 24): nix copies
  # the directory, `.git` included, into the store, and `gitTracked` refuses a store path inside a
  # working tree ("The argument (/nix/store/…-source) is a store path within a working tree of a
  # Git repository"), which failed the whole evaluation. Nothing here can ask git which files are
  # tracked in such a copy, so the whole directory is taken, as for a flake source. That evaluates,
  # but it is not the drvPath CI built: every checkout that has entered `devenv shell` has an
  # untracked `platforms/android/local.properties` (nix/android.nix writes it on every entry, with
  # the SDK's store paths), so through `path:` every stage that reads `srcSet` is a derivation of
  # its own, and moves with the SDK pin. `git+file:` (or a plain `nix build .`, which is one) keeps
  # the tracked-only set and CI's drvPaths. Filtering the copy by the platform projects'
  # `.gitignore`s is the fix, left for a follow-up (RT-85 review, finding 1).
  srcIsStoreCopy = lib.hasPrefix "${builtins.storeDir}/" (toString src);
  # A checkout's tracked files, for the directories that collect untracked output beside tracked
  # input: the platform projects here, and the members' `tests/` below.
  isCheckout = lib.pathExists (src + "/.git") && !srcIsStoreCopy;
  trackedOnly =
    dir: if isCheckout then lib.fileset.intersection (lib.fileset.gitTracked src) dir else dir;
  trackedPlatforms = concatMap (
    app:
    # `maybeMissing`: an app has no `platforms/` until `add platform-*` gives it one — a
    # terminal-only app (`add crux-app --shells tui`) never does — and a bare path that does not
    # exist fails `lib.fileset.unions` at eval, before a single stage is built.
    [ (trackedOnly (lib.fileset.maybeMissing (src + "/apps/${app}/platforms"))) ]) disc.apps;

  # Build junk that lives beside the sources but belongs to no crate.
  buildJunk = lib.fileset.unions (
    [
      (maybe "/nix/deps-base")
    ]
    ++ map (c: craneLib.fileset.commonCargoSources (src + "/${c.dir}/dist")) (
      filter (c: lib.pathExists (src + "/${c.dir}/dist")) disc.trunkCrates
    )
  );

  srcSet = lib.fileset.toSource {
    root = src;
    fileset = srcFileset;
  };

  # Stages that need a different slice start from this fileset, not its store copy.
  srcFileset = lib.fileset.difference (lib.fileset.unions (
    [
      # Workspace manifest and lock.
      (maybe "/Cargo.toml")
      (maybe "/Cargo.lock")

      # The `xtask` alias every `cargo xtask` invocation resolves through.
      (maybe "/.cargo/config.toml")
      # nextest reads its test groups from here (the deploylog multi-process tests run alone).
      (maybe "/.config/nextest.toml")

      # Root files the build/test/check read.
      (maybe "/README.md")
      # Generated products keep the persistent recipe lock out of version control.
      (maybe "/.gitignore")
      (maybe "/AGENTS.md")
      (maybe "/clippy.toml")
      (maybe "/rustfmt.toml")
      (maybe "/gates.toml")
      (maybe "/versions.toml")
      (maybe "/rust-toolchain.toml")
      (maybe "/deny.toml")
      (maybe "/typos.toml")
      (maybe "/taplo.toml")
      (maybe "/devenv.nix")
      # `cargo xtask check` reads flake.nix/flake.lock to tell a product from the template (the
      # `template` input is the origin record), and devenv.lock is the second lock
      # `tools/xtask/src/locks.rs` compares against flake.lock. The origin record itself is the
      # `template` node in flake.lock — see nix/template-pin.nix.
      #
      # The flake files are also build INPUTS: `check-archetypes` runs `cli new` inside a
      # derivation with this fileset as `TEMPLATE_SOURCE`, and `new` writes the product's
      # `template` input into flake.nix. Without them the product it generates has no flake at
      # all, and the pin step fails on a missing file rather than on the change under test.
      (maybe "/flake.nix")
      (maybe "/flake.lock")
      (maybe "/devenv.yaml")
      (maybe "/devenv.lock")
      # Product invariants read the permanent generator recipe.
      (maybe "/.template/recipe.toml")
      (maybe "/.template/inputs")

      # Justfiles — discovered, not listed: the app-level Justfile per app, plus every
      # workspace member's Justfile (an app's core/client/shell Justfiles, a service's
      # Justfile). `maybe` so a member with no Justfile (a plain crate) contributes nothing.
      (maybe "/Justfile")
    ]
    ++ map maybe (map (a: "/apps/" + a + "/Justfile") disc.apps)
    ++ map maybe (map (m: "/" + m.dir + "/Justfile") disc.members)
    # Every `.rs`, `.toml` and build script in each crate directory.
    ++ map craneLib.fileset.commonCargoSources crateDirs
    # A client crate's test CA and leaf are PEM, which `commonCargoSources` does not carry
    # (the same reason `crates/oidc/src/testing` is listed below). Derived from the members,
    # not hardcoded, so `rename app` rewrites it.
    ++ map maybe (
      map (m: "/" + m.dir + "/src/testing") (lib.filter (m: lib.hasSuffix "/client" m.dir) disc.members)
    )
    # Every member's `tests/` directory, whole: the golden files, JSON lines, expected snapshots
    # and other fixtures a crate's tests read at run time through CARGO_MANIFEST_DIR. None of
    # them is `.rs` or `.toml`, so `commonCargoSources` leaves them out, and a test that passes
    # in every checkout failed in ci-pure with "No such file or directory" (RT-85, auspex gap
    # 18). Derived from the members, so the next crate with fixtures needs no edit here. The
    # whole directory rather than `tests/fixtures` alone: insta's `tests/snapshots` is the same
    # case, and a convention a crate has to know about is one it will miss. It costs nothing
    # where a `tests/` holds only `.rs` files, which `commonCargoSources` already carried; the
    # dependency layers never see it (`mkDummySrc` keeps cargo files only).
    #
    # Tracked files only, in a checkout (`trackedOnly`), as for the platform projects: insta's
    # pending `*.snap.new` and whatever else a test run leaves there would otherwise give a local
    # `devenv build` stage drvPaths CI never built (RT-85 review, finding 5). The cost: a new
    # fixture reaches a local build once it is `git add`ed, as with any flake. The `.rs` files are
    # carried by `commonCargoSources` above either way.
    ++ map (m: trackedOnly (maybe ("/" + m.dir + "/tests"))) disc.members
    ++ [
      (maybe "/just")
      (maybe "/docs")
      (maybe "/proto")
      (maybe "/.claude/skills")
      (maybe "/templates")
      (maybe "/nix")
      (maybe "/.forgejo")
      (maybe "/tools/xtask/fixtures")
      # A `cargo metadata` fixture the CLI's exact-`=`-edge parser test embeds with
      # `include_str!` — JSON, which `commonCargoSources` does not carry.
      (maybe "/tools/cli/src/update/exact-edges.json")
      # The template's generated-product gates assert exact ordered recipe steps.
      (maybe "/tools/cli/check-recipe.py")
      (maybe "/tools/cli/check-replay.py")
      (maybe "/tools/cli/test_check_replay.py")
      (maybe "/tools/cli/test_publish.py")
      (maybe "/crates/i18n-data/src/data")
      # The test-only keys and CA `oidc::testing` embeds with `include_str!` — PEM, which
      # `commonCargoSources` does not carry. A product without `crates/oidc` contributes nothing.
      (maybe "/crates/oidc/src/testing")
      # The same, for `accounts::testing`'s test-only signing keys (ADR 0031). A product
      # without `crates/accounts` contributes nothing.
      (maybe "/crates/accounts/src/testing")
      (maybe "/crates/README.md")
      (maybe "/crates/identity/README.md")
      (maybe "/services/README.md")
      (maybe "/tools/README.md")
    ]
    ++ trunkAssets
    ++ serviceConfigs
    ++ serviceSpas
    ++ trackedPlatforms
  )) buildJunk;

  stageSource =
    fileset:
    lib.fileset.toSource {
      root = src;
      inherit fileset;
    };
  filesMatching =
    predicate: rel:
    let
      path = src + rel;
    in
    if lib.pathExists path then lib.fileset.fileFilter predicate path else maybe rel;
  filesWithExt = ext: filesMatching (file: file.hasExt ext);

  cargoRoot = map maybe [
    "/Cargo.toml"
    "/Cargo.lock"
    "/.cargo/config.toml"
    "/.cargo/config"
  ];
  memberCargoFiles =
    m:
    map (path: maybe "/${m.dir}/${path}") [
      "Cargo.toml"
      ".cargo/config.toml"
      ".cargo/config"
    ];
  cargoFiles = cargoRoot ++ concatMap memberCargoFiles disc.members;

  # Cargo loads the entire workspace even for `-p`. Like the template CLI, give it real
  # manifests and stub targets for members a stage does not compile. Only the target layout
  # feeds the dummy derivation; a change to an unrelated target's body does not. Use this same
  # inventory for the live dependency layers: Crane otherwise finds nested Cargo.tomls under
  # templates/ and tools/cli/archetypes-deps and keys the layers on them.
  cargoInventory = stageSource (
    lib.fileset.unions (
      cargoFiles
      ++ concatMap (
        m:
        map (path: maybe "/${m.dir}/src/${path}") [
          "lib.rs"
          "main.rs"
          "bin"
        ]
      ) disc.members
    )
  );
  workspaceDummy = craneLib.mkDummySrc { src = cargoInventory; };

  # Follow local edges by path, not by dependency name (a Cargo alias is not a package name).
  # Visit all target tables and optional edges: Cargo still chooses features and the target.
  cargoClosure =
    { roots, allTargets }:
    let
      manifest = dir: builtins.fromTOML (builtins.readFile (r + "/${dir}/Cargo.toml"));
      membersByDir = listToAttrs (
        map (m: {
          name = m.dir;
          value = m;
        }) disc.members
      );
      workspaceDeps = disc.rootManifest.workspace.dependencies or { };
      dependencyTables =
        table:
        [
          (table.dependencies or { })
          (table.build-dependencies or { })
        ]
        ++ optional allTargets (table.dev-dependencies or { });
      localMember =
        m: name: dep:
        let
          inherited = builtins.isAttrs dep && (dep.workspace or false);
          spec = if inherited then workspaceDeps.${name} else dep;
          base = if inherited then src else src + "/${m.dir}";
          dir = removePrefix "${r}/" (toString (base + "/${spec.path}"));
        in
        if builtins.isAttrs spec && spec ? path then
          membersByDir.${dir} or (throw "mkPipeline: ${m.dir} depends on ${dir}, not a workspace member")
        else
          null;
      localDeps =
        m:
        let
          toml = manifest m.dir;
          deps = concatMap (lib.mapAttrsToList (localMember m)) (
            concatMap dependencyTables ([ toml ] ++ builtins.attrValues (toml.target or { }))
          );
        in
        filter (dep: dep != null) deps;
    in
    map (entry: entry.member) (
      builtins.genericClosure {
        startSet = map (m: {
          key = m.dir;
          member = m;
        }) roots;
        operator =
          entry:
          map (m: {
            key = m.dir;
            member = m;
          }) (localDeps entry.member);
      }
    );

  memberTestDirs =
    m:
    map (dir: maybe "/${m.dir}/${dir}") [
      "tests"
      "benches"
      "examples"
    ];

  # Dev overlays configure local processes and are read by tests, not by Cargo builds.
  memberDevFiles =
    m:
    lib.fileset.unions (
      memberTestDirs m
      ++ optional (lib.hasPrefix "services/" m.dir) (
        filesMatching (file: lib.hasSuffix ".local.toml" file.name) "/${m.dir}/config"
      )
    );

  # As for installSrc, keep Cargo sources, TOML build data and non-Rust embeds under src/.
  memberSources =
    m:
    lib.fileset.difference
      (lib.fileset.unions [
        (craneLib.fileset.commonCargoSources (src + "/${m.dir}"))
        (maybe "/${m.dir}/src")
      ])
      (
        lib.fileset.unions (
          map maybe (
            [ "/${m.dir}/dist" ]
            ++ optionals (m.dir == "tools/cli") [ "/tools/cli/archetypes-deps" ]
            ++ optionals (m.dir == "tools/xtask") [ "/tools/xtask/fixtures" ]
          )
        )
      );

  cargoStageFiles =
    members: allTargets:
    let
      has = name: builtins.any (m: m.name == name) members;
    in
    cargoFiles
    ++ map (
      m:
      if allTargets then memberSources m else lib.fileset.difference (memberSources m) (memberDevFiles m)
    ) members
    ++ optionals allTargets (concatMap (m: map trackedOnly (memberTestDirs m)) members)
    ++ map maybe (
      optionals (has "xtask") (
        if allTargets then
          [ "/tools/xtask/fixtures" ]
        else
          [
            "/tools/xtask/fixtures/accounts"
            "/tools/xtask/fixtures/database/workspace-dependencies.toml"
            "/tools/xtask/fixtures/oidc"
          ]
      )
      ++ optionals (has "cli") [
        "/gates.toml"
        "/services/README.md"
      ]
      ++ optionals (allTargets && has "xtask") [ "/versions.toml" ]
      ++ optionals (allTargets && has "cli") [
        # The CLI's tests `include_str!` the root Justfile (`just update`, RT-142).
        "/Justfile"
        "/README.md"
        "/crates/identity/README.md"
        "/.forgejo/workflows/ci.yaml"
        "/nix/ci.nix"
        "/flake.nix"
        # `update::locks` tests parse the real nix locks to check they are written the nix way (RT-141).
        "/flake.lock"
        "/devenv.lock"
      ]
    );

  # These repository paths are test subjects, not compiler inputs: the CLI tests read
  # docs/adr, the skills, AGENTS.md and real skeleton/app Justfiles (the root Justfile is a
  # compiler input of those tests, via `include_str!`, so it stays); xtask tests read the
  # nightly workflow and can skip without the service template or Android resources.
  archetypesSnapshotPath = "/tools/cli/archetypes-deps";
  testSrc = stageSource (
    lib.fileset.difference srcFileset (
      lib.fileset.unions [
        (lib.fileset.difference (maybe "/docs") (
          lib.fileset.unions [
            (maybe "/docs/adr")
            # `xtask::upgrade_notes::PATH`: the CLI tests read the template's upgrade notes (RT-139).
            (maybe "/docs/upgrading.md")
          ]
        ))
        (lib.fileset.difference (maybe "/.forgejo") (maybe "/.forgejo/workflows"))
        (maybe archetypesSnapshotPath)
      ]
    )
  );

  # --- app-specific flags, derived from the manifests -------------------------

  hostExcludedArgs = concatMapStringsSep " " (m: "--exclude ${m.name}") disc.hostExcluded;
  cargoExtraArgs = "--locked --workspace${
    optionalString (disc.hostExcluded != [ ]) " ${hostExcludedArgs}"
  }";

  wasmPkgArgs = concatMapStringsSep " " (m: "-p ${m.name}") disc.wasmCrates;
  nativeOffCheck = concatMapStringsSep "\n" (
    m: "cargo check --locked -p ${m.name} --all-targets"
  ) disc.nativeOff;
  nativeOffClippy = concatMapStringsSep "\n" (
    m: "cargo clippy --locked -p ${m.name} --all-targets -- --no-deps -D warnings"
  ) disc.nativeOff;

  # --- native build inputs ------------------------------------------------------

  # The gpui closure: what a desktop shell links and its build scripts probe for. Linux-only:
  # Wayland and X11 are not available on Darwin, and nixpkgs refuses to evaluate them there
  # (`Refusing to evaluate package 'wayland-…' because it is not available on the requested
  # hostPlatform`), which made every Darwin evaluation fail, a TUI-only product's included
  # (RT-85, auspex gap 21). Darwin's desktop shell needs its SDK instead, which RT-4 is about.
  #
  # Only when a desktop shell exists in the live tree OR in the dependency snapshot. The
  # snapshot half matters: L0 compiles the snapshot, whose desktop shell links gpui, so its
  # inputs must hold whatever the live tree is, and a layer above it with a different set
  # would re-run every build script that reads `PKG_CONFIG_PATH`. L0 itself reads only the
  # snapshot half (`depsL0NativeBuildInputs`), so the template's layer stays the one every
  # product shares. The template's snapshot has a desktop shell, so on Linux nothing changes
  # for the template or a product generated from it; a product that rebases its snapshot
  # without one, and has none, stops carrying the closure.
  hasDesktopShell = d: builtins.any (m: lib.hasSuffix "/shells/desktop" m.dir) d.members;
  guiInputs =
    d:
    optionals (pkgs.stdenv.hostPlatform.isLinux && hasDesktopShell d) (
      with pkgs;
      [
        fontconfig
        freetype
        libxkbcommon
        libglvnd
        vulkan-loader
        wayland
        libX11
        libXcursor
        libXi
        libxcb
        libxkbfile
      ]
    );
  baseInputs = with pkgs; [
    pkg-config
    openssl
    zstd
  ];
  hostNativeBuildInputs =
    if nativeBuildInputs != null then
      nativeBuildInputs
    else
      baseInputs ++ guiInputs (if hasDesktopShell depsBaseDisc then depsBaseDisc else disc);
  depsL0NativeBuildInputs =
    if nativeBuildInputs != null then nativeBuildInputs else baseInputs ++ guiInputs depsBaseDisc;

  # --- the lock preflight (RT-89) -----------------------------------------------
  #
  # A Cargo.lock that does not cover the workspace fails the first cargo command as "no matching
  # package named X found", which names a crate rather than the stale lock: auspex's first ci-pure
  # (RT-76), where `add crux-app` wrote a member whose dependencies the committed lock lacked. The
  # generators refresh the lock now (`xtask::cargo_lock`); this says what to do when one was
  # committed stale anyway.
  #
  # A setup hook rather than a line in one layer's build command, so that EVERY derivation that
  # vendors the live lock says it first: it lived in L1 alone, and anything else built from the
  # live lock (a product's `extraStages` package, the release packages, the wasm artifacts) failed
  # with the crate-named error instead, the diagnosis reaching the operator only under
  # `--keep-going`. It rides on `commonArgs.nativeBuildInputs`, which every crane derivation here
  # starts from and every stage extends rather than replaces, the layers' included, and a stage
  # that overrides `preBuild` or `buildPhaseCargoCommand` keeps it (auspex's package stage does
  # both).
  #
  # It runs after configure: crane's vendoring hook (a `preConfigureHooks` entry) and the fixed
  # vendor path's rewrite (`stableVendorDir`'s `postConfigure`) have written the cargo config the
  # check must read. And only where there is a live lock to check: a derivation with no vendored
  # sources (`cargoFmt`), one whose source root has no lock (the archetypes layer, a directory of
  # products), and one that opts out with `dontCargoLockPreflight` (the template's archetypes
  # stage, whose sliced tree only becomes a loadable workspace inside its build) skip it. L0 does
  # not get it: it vendors the snapshot's lock, never the live one, and adding it would move the
  # layer every product shares.
  cargoLockPreflight = pkgs.makeSetupHook { name = "cargo-lock-preflight"; } (
    pkgs.writeText "cargo-lock-preflight.sh" ''
      cargoLockPreflight() {
        if [ -n "''${dontCargoLockPreflight-}" ] || [ -z "''${cargoVendorDir-}" ] \
            || [ ! -f Cargo.lock ] || [ ! -f Cargo.toml ]; then
          return 0
        fi
        if ! cargo metadata --locked --offline --format-version 1 \
            >/dev/null 2>"$NIX_BUILD_TOP/cargo-lock-preflight.err"; then
          cat "$NIX_BUILD_TOP/cargo-lock-preflight.err" >&2
          echo "Cargo.lock does not cover the workspace: run \`cargo metadata\` (or any cargo command) and commit Cargo.lock" >&2
          exit 1
        fi
      }
      postConfigureHooks+=(cargoLockPreflight)
    ''
  );

  # Shared bash helpers used by both `depsL1` (when recording `link-env`) and `cargoLinkInherit`
  # (when verifying a consumer matches `depsL1` before symlinking its target directory).
  # Exported variables are read from `env -0` rather than bash indirect expansion (`${!name}`),
  # because cc-rs and pkg-config track hyphenated target-triple names such as
  # `CFLAGS_x86_64-unknown-linux-gnu`.
  linkEnvHelpers = ''
    _link_env_cargo_config_hash() {
      local files=()
      [ -f .cargo/config ] && files+=(.cargo/config)
      [ -f .cargo/config.toml ] && files+=(.cargo/config.toml)
      if [ "''${#files[@]}" -eq 0 ]; then
        echo "none"
      else
        (
          export LC_ALL=C
          for f in "''${files[@]}"; do
            printf '%s\0' "$f"
            cat "$f"
            printf '\0'
          done
        ) | b2sum | cut -d' ' -f1
      fi
    }

    _link_env_render() {
      local env0_file="$1"
      local names_file="$2"
      local -A env_map=()
      local entry key val
      while IFS= read -r -d "" entry; do
        key="''${entry%%=*}"
        val="''${entry#*=}"
        if [[ "$key" =~ ^[A-Za-z_][A-Za-z0-9_-]*$ ]]; then
          env_map["$key"]="$val"
        fi
      done < "$env0_file"

      local name esc
      while IFS= read -r name; do
        [ -n "$name" ] || continue
        # Cargo's rerun-if-env-changed distinguishes an empty export from an absent variable.
        if [ "''${env_map["$name"]+set}" = set ]; then
          esc="''${env_map["$name"]}"
          esc="''${esc//\\/\\\\}"
          esc="''${esc//$'\n'/\\n}"
          esc="''${esc//$'\r'/\\r}"
          printf '%s=%s\n' "$name" "$esc"
        else
          printf '%s unset\n' "$name"
        fi
      done < <(LC_ALL=C sort -u "$names_file")
      printf '#cargo-config %s\n' "$(_link_env_cargo_config_hash)"
    }
  '';

  # Shared by L1's installer and the harness. Resolve build-script links before moving
  # any crate directory: absolute paths would escape the store and cross-crate targets
  # can disappear partway through the move.
  cargoMaterializeLayerSymlinks = ''
    _cargoMaterializeLayerSymlinks() {
      find "$1" -type l -print0 | (
        tmp=""
        trap '[ -z "$tmp" ] || rm -rf -- "$tmp"' EXIT
        while IFS= read -r -d "" link; do
          if [ -z "$tmp" ]; then
            tmp="$(mktemp -d "$NIX_BUILD_TOP/l1-link.XXXXXX")" || exit
          fi
          cp -aL -- "$link" "$tmp/artifact" \
            && rm -- "$link" \
            && mv -T -- "$tmp/artifact" "$link" || exit
        done
      )
    }
  '';

  cargoHostTargetEnv = lib.toUpper (
    lib.replaceStrings [ "-" ] [ "_" ] pkgs.stdenv.hostPlatform.rust.rustcTargetSpec
  );

  # --- fast symlink inheritance for unpacked L1 (RT-159, [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)) -------------
  #
  # Cargo 1.101 places every unit under `debug/build/<crate>/<hash>/{fingerprint,out,run}/`
  # instead of `debug/deps/*.{rlib,rmeta}`, so crane's built-in `use-symlink` mode matches 0
  # files and copies the entire 8.7+ GB tree. Meanwhile unpacking `target.tar.zst` in every
  # stage paid ~60 s on ryza and ~186 s on 40 MB/s node slots per stage.
  #
  # Storing `depsL1` unpacked (`$out/target`, stripped of workspace dummy units) and symlinking
  # it with `cp -rs` drops inheritance to <1 s while keeping every RT-151 stage separate.
  # Because a dirty recompile over a read-only symlink fails with EACCES, the hook verifies the
  # vendor paths, every env var tracked by L1's units (plus any newly set `CARGO_{BUILD,PROFILE,
  # TARGET}_*`), the root `.cargo/config{,.toml}` digest, and crane's remap-path-prefix flag
  # before linking, falling back to a writable deep copy whenever anything differs ("slower,
  # never wrong") or `doNotLinkInheritedArtifacts` is set.
  #
  # Installed via `postUnpackHooks` so it runs after crane's own setup hooks are sourced
  # regardless of `nativeBuildInputs` ordering, and fails loudly if a crane upgrade renames the
  # two hook functions it wraps. Rides on `commonArgs.nativeBuildInputs` (like
  # `cargoLockPreflight`), while `layerArgs` stays pinned without it so `depsL0`, `wasmArtifacts`
  # and the archetypes layers keep byte-identical drvPaths.
  cargoLinkInherit = pkgs.makeSetupHook { name = "cargo-link-inherit"; } (
    pkgs.writeText "cargo-link-inherit.sh" ''
      ${linkEnvHelpers}
      ${cargoMaterializeLayerSymlinks}

      _cargoLinkInherit_comparableEnv() {
        local line
        while IFS= read -r line; do
          # Strip either "=value" or " unset" to filter names without changing their records.
          # Cross targets use their own artifact trees; global Cargo settings still apply.
          case "''${line%%[= ]*}" in
            CARGO_TARGET_APPLIES_TO_HOST | CARGO_TARGET_TMPDIR | CARGO_TARGET_${cargoHostTargetEnv}_*) ;;
            CARGO_TARGET_*) continue ;;
          esac
          printf '%s\n' "$line"
        done
      }

      _cargoLinkInherit_linkOrCopy() {
        local layer="$1"
        local targetDir="$2"
        local layerTarget="$layer/target"
        local fallback_reason="$3"

        if [ ! -d "$layerTarget" ]; then
          layerTarget="$layer"
          fallback_reason="unpacked artifact directory has no target/ subdir"
        elif [ -n "$fallback_reason" ]; then
          : # Without postConfigure we cannot trust the environment for linking.
        elif [ -n "''${doNotLinkInheritedArtifacts-}" ]; then
          fallback_reason="doNotLinkInheritedArtifacts is set"
        elif [ "1" = "''${doInstallCargoArtifacts-}" ] && [ "$(uname -s)" = Darwin ]; then
          fallback_reason="crane's Darwin full archive must contain writable files, not links into L1"
        elif [ -d "$targetDir" ] && [ -n "$(find "$targetDir" -mindepth 1 ! -type d -print -quit)" ]; then
          # Merge as writable files so collisions receive L1's bytes, not a stale local unit.
          fallback_reason="target directory already contains files"
        elif [ ! -s "$layer/link-env" ] || [ ! -s "$layer/vendor-directories" ]; then
          fallback_reason="layer has no link-env or vendor-directories metadata"
        elif [ -n "''${doRemapPathPrefix-''${dontStrip:-}}" ]; then
          fallback_reason="crane remapPathPrefix is enabled (doRemapPathPrefix/dontStrip)"
        else
          local cur_vendors cur_env0 names_file cur_link_env l1_link_env
          cur_vendors="$(mktemp "$NIX_BUILD_TOP/link-vendors.XXXXXX")"
          {
            if [ -n "''${CARGO_HOME-}" ] && [ -f "$CARGO_HOME/config.toml" ]; then
              grep -E '^directory = ' "$CARGO_HOME/config.toml" || true
            fi
          } | LC_ALL=C sort -u > "$cur_vendors"
          if ! cmp -s "$layer/vendor-directories" "$cur_vendors"; then
            fallback_reason="vendor-directories differ"
            diff -u "$layer/vendor-directories" "$cur_vendors" || true
          else
            cur_env0="$(mktemp "$NIX_BUILD_TOP/link-env0.XXXXXX")"
            names_file="$(mktemp "$NIX_BUILD_TOP/link-names.XXXXXX")"
            cur_link_env="$(mktemp "$NIX_BUILD_TOP/link-env.XXXXXX")"
            l1_link_env="$(mktemp "$NIX_BUILD_TOP/link-env-l1.XXXXXX")"
            env -0 > "$cur_env0"
            {
              sed -nE '/^#cargo-config /d; s/ unset$//; s/=.*//; p' "$layer/link-env"
              local entry key
              while IFS= read -r -d "" entry; do
                key="''${entry%%=*}"
                case "$key" in
                  CARGO_BUILD_JOBS | CARGO_TARGET_DIR) ;;
                  CARGO_BUILD_* | CARGO_PROFILE_* | CARGO_TARGET_*) printf '%s\n' "$key" ;;
                esac
              done < "$cur_env0"
            } > "$names_file"
            _cargoLinkInherit_comparableEnv < "$layer/link-env" > "$l1_link_env"
            _link_env_render "$cur_env0" "$names_file" | _cargoLinkInherit_comparableEnv > "$cur_link_env"
            if ! cmp -s "$l1_link_env" "$cur_link_env"; then
              fallback_reason="build environment or .cargo/config differs"
              diff -u "$l1_link_env" "$cur_link_env" || true
            fi
            rm -f "$cur_env0" "$names_file" "$cur_link_env" "$l1_link_env"
          fi
          rm -f "$cur_vendors"
        fi

        mkdir -p "$targetDir"
        if [ -n "$fallback_reason" ]; then
          echo "deep-copying cargo artifacts from $layerTarget to $targetDir: $fallback_reason"
          cp -r "$layerTarget" \
            --dereference \
            --no-target-directory "$targetDir" \
            --remove-destination \
            --preserve=timestamps \
            --no-preserve=ownership
          chmod -R u+w "$targetDir"
          find "$targetDir" -name '.cargo*lock' -delete
        else
          cp -rs --no-preserve=mode,ownership --preserve=timestamps \
            "$layerTarget/." "$targetDir/"
          local f
          for f in .rustc_info.json CACHEDIR.TAG; do
            if [ -L "$targetDir/$f" ]; then
              rm -f "$targetDir/$f"
              cp --preserve=timestamps --no-preserve=mode,ownership \
                "$layerTarget/$f" "$targetDir/$f"
            fi
          done
          if [ -s "$layer/writable-build-dirs" ]; then
            local d
            while IFS= read -r d; do
              [ -n "$d" ] || continue
              if [ -d "$layerTarget/debug/build/$d" ]; then
                rm -rf "$targetDir/debug/build/$d"
                cp -r --dereference --preserve=timestamps --no-preserve=ownership \
                  "$layerTarget/debug/build/$d" "$targetDir/debug/build/$d"
                chmod -R u+w "$targetDir/debug/build/$d"
              fi
            done < "$layer/writable-build-dirs"
          fi
          local n_links
          n_links="$(find "$targetDir" -type l | wc -l)"
          echo "cargoLinkInherit: linked $n_links read-only units from $layer; a \"Permission denied\" under $targetDir/ can mean an input tracked by a dependency changed after configure. Set doNotLinkInheritedArtifacts = true on this stage."
        fi
      }

      _cargoLinkInherit_runDeferred() {
        [ -n "''${_cargoLinkInherit_deferred_layer-}" ] || return 0
        local targetDir="$_cargoLinkInherit_deferred_target"
        _cargoLinkInherit_linkOrCopy "$_cargoLinkInherit_deferred_layer" "$targetDir" "''${1-}"
        local i delta
        for ((i = ''${#_cargoLinkInherit_deferred_deltas[@]} - 1; i >= 0; i--)); do
          delta="''${_cargoLinkInherit_deferred_deltas[i]}"
          echo "decompressing cargo artifact delta from $delta to $targetDir"
          # GNU tar's default removes an existing symlink rather than following it;
          # explicit --overwrite would follow it. --unlink-first is unnecessary and
          # would fail on existing nonempty directories.
          # https://www.gnu.org/software/tar/manual/html_node/Dealing-with-Old-Files.html
          zstd -d "$delta" --stdout | tar -x -C "$targetDir"
        done
        unset _cargoLinkInherit_deferred_layer _cargoLinkInherit_deferred_target _cargoLinkInherit_deferred_deltas
      }

      _cargoLinkInherit_beforeBuild() {
        _cargoLinkInherit_runDeferred "postConfigure did not run deferred inheritance"
      }

      _cargoLinkInherit_inherit() {
        # Crane recurses through inheritCargoArtifacts. Don't rescan a stock archive chain.
        if [ -n "''${_cargoLinkInherit_stock_chain-}" ]; then
          craneInheritCargoArtifacts "$@"
          return
        fi

        local preparedArtifacts="''${1:-''${cargoArtifacts:?not defined}}"
        local cargoTargetDir="''${2:-''${CARGO_TARGET_DIR:-target}}"
        local baseLayer=""
        local deltas=()
        local archive="$preparedArtifacts"
        if [ -d "$preparedArtifacts" ]; then
          archive="$preparedArtifacts/target.tar.zst"
          if [ ! -f "$archive" ] && [ -d "$preparedArtifacts/target" ]; then
            baseLayer="$preparedArtifacts"
          fi
        fi

        # Crane follows .prev only when it is a file. Find any unpacked root before
        # delegating, and queue its deltas in reverse extraction order.
        while [ -f "$archive" ] && [ -e "$archive.prev" ]; do
          deltas+=("$archive")
          archive="$(realpath "$archive.prev")"
          if [ -d "$archive" ]; then
            baseLayer="''${archive%/target}"
            break
          fi
        done

        if [ -n "$baseLayer" ]; then
          _cargoLinkInherit_deferred_layer="$baseLayer"
          _cargoLinkInherit_deferred_deltas=("''${deltas[@]}")
          _cargoLinkInherit_deferred_target="$cargoTargetDir"
          postConfigureHooks+=(_cargoLinkInherit_runDeferred)
          preBuildHooks+=(_cargoLinkInherit_beforeBuild)
        else
          local _cargoLinkInherit_stock_chain=1
          craneInheritCargoArtifacts "$@"
        fi
      }

      _cargoLinkInherit_prepareInstall() {
        local dir="''${1:-''${out}}"
        local cargoTargetDir="''${2:-''${CARGO_TARGET_DIR:-target}}"
        local mode="''${3:-''${installCargoArtifactsMode:-use-zstd}}"
        local prevCargoArtifacts="''${4:-''${cargoArtifacts:-}}"

        # Mirror crane's lib/setupHooks/installCargoArtifactsHook.sh:17 (rust-lang/rust#115982).
        if [ "$(uname -s)" = Darwin ]; then
          craneInstallCargoArtifacts "$@"
          return
        fi

        if [ "$mode" = "use-zstd" ] \
            && [ -n "$prevCargoArtifacts" ] \
            && [ -d "$prevCargoArtifacts/target" ] \
            && [ ! -f "$prevCargoArtifacts/target.tar.zst" ]; then
          mkdir -p "$dir"
          local dest="$dir/target.tar.zst"
          local prevTarget="$prevCargoArtifacts/target"
          (
            export SOURCE_DATE_EPOCH=1
            if [ -d "$cargoTargetDir" ]; then
              if [ -n "''${doCompressAndInstallFullArchive-}" ]; then
                echo "compressing and installing full dereferenced archive of $cargoTargetDir to $dest as requested" >&2
                (
                  cd "$cargoTargetDir"
                  tar \
                    --dereference \
                    --sort=name \
                    --mtime="@''${SOURCE_DATE_EPOCH}" \
                    --owner=0 \
                    --group=0 \
                    --mode=u+w \
                    --numeric-owner \
                    --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime \
                    -c .
                ) | zstd "-T''${NIX_BUILD_CORES:-0}" -o "$dest" ''${zstdCompressionExtraArgs:-}
              else
                echo "linking previous unpacked artifacts $prevTarget to $dest" >&2
                ln -s "$prevTarget" "$dest.prev"
                touch -d "@''${SOURCE_DATE_EPOCH}" "$TMPDIR/.crane.source-date-epoch"
                (
                  cd "$cargoTargetDir"
                  # Copied L1 files retain mtime @1; cp -rs links point directly into L1.
                  # Keep stage-created links even if they have old mtimes. Tar creates
                  # missing parent directories when it extracts those members.
                  tar \
                    --null \
                    --no-recursion \
                    -T <(
                      find . \
                        \( \( -type f -o -type d -empty \) -newer "$TMPDIR/.crane.source-date-epoch" \
                          -o -type l ! -lname "$prevTarget" ! -lname "$prevTarget/*" \) \
                        ! -name '.cargo*lock' -print0
                    ) \
                    --sort=name \
                    --mtime="@''${SOURCE_DATE_EPOCH}" \
                    --owner=0 \
                    --group=0 \
                    --mode=u+w \
                    --numeric-owner \
                    --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime \
                    -c
                ) | zstd "-T''${NIX_BUILD_CORES:-0}" -o "$dest" ''${zstdCompressionExtraArgs:-}
              fi
            else
              echo "'$cargoTargetDir' does not exist, will NOT output to $dest"
            fi
          )
          return 0
        fi

        craneInstallCargoArtifacts "$@"
      }

      _cargoLinkInherit_install() {
        if [ -n "''${_cargoLinkInherit_installed-}" ]; then
          return 0
        fi
        _cargoLinkInherit_installed=1
        if [ -z "''${cargoArtifacts-}" ] && [ "1" != "''${doInstallCargoArtifacts-}" ]; then
          return 0
        fi
        if ! declare -F inheritCargoArtifacts >/dev/null; then
          echo "cargoLinkInherit: crane's inheritCargoArtifacts function is missing (crane hook renamed?)" >&2
          exit 1
        fi
        if ! declare -F prepareAndInstallCargoArtifactsDir >/dev/null; then
          echo "cargoLinkInherit: crane's prepareAndInstallCargoArtifactsDir function is missing (crane hook renamed?)" >&2
          exit 1
        fi
        eval "craneInheritCargoArtifacts() $(declare -f inheritCargoArtifacts | tail -n +2)"
        eval "craneInstallCargoArtifacts() $(declare -f prepareAndInstallCargoArtifactsDir | tail -n +2)"
        inheritCargoArtifacts() { _cargoLinkInherit_inherit "$@"; }
        prepareAndInstallCargoArtifactsDir() { _cargoLinkInherit_prepareInstall "$@"; }
      }
      postUnpackHooks+=(_cargoLinkInherit_install)
    ''
  );

  # --- shared cargo arguments --------------------------------------------------

  commonArgs = {
    # The fileset is what crane's derivations build from; `src` here is the fileset, not
    # the path mkPipeline was given (which lives in the `src` argument and in `srcSet`).
    src = srcSet;
    pname = pname;
    # Every derivation names its version, so crane never looks for one. Without it crane reads
    # the root manifest, a virtual workspace whose `[workspace.package]` has none, and prints
    # "crane will use a placeholder value since `version` cannot be found" once per derivation
    # evaluated: twice on every deploy of a product with a web shell (the trunk build and its
    # wasm artifacts), and once per stage for ci-pure (RT-78). Crane's placeholder is "0.0.1",
    # which is also what `depsVersion` falls back to, so no other derivation's name or hash moves.
    version = depsVersion;
    strictDeps = false;
    CARGO_PROFILE = "";
    # `const-random` (which `ahash`'s `compile-time-rng` uses, enabled by gpui's `zed-xim`) seeds
    # from `getrandom` unless this is set, so every build of L0 gave `ahash` and every crate above
    # it another crate hash, and a layer built over one runner's L0 failed over another's with
    # E0463 (RT-98). A constant seed makes those builds the same. `const-random-macro` reads it with
    # `option_env!`, so cargo tracks it, and every derivation agrees because this is commonArgs. The
    # cost is that `ahash`'s keys are fixed for the build rather than random per build: a HashDoS
    # concern only for its user here, the desktop shell's X11 input-method client ([ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md),
    # RT-98). A top-level attribute, not `env.`: a stage that sets `env` would drop it.
    CONST_RANDOM_SEED = "rust-app-template";
    # CI builds the dev profile, so this is where "CI builds without full debuginfo" is set.
    # `line-tables-only` keeps file:line in backtraces and panic messages while dropping the
    # bulk of the DWARF — debuginfo is most of a Rust target dir — so it shrinks the L0/L1 and
    # archetypes-deps whole-archive layers and every stage's target dir, and it removes the
    # ENOSPC failure class in `ci-archetypes`. Same rule as CONST_RANDOM_SEED:
    # a top-level attribute, not `env.`, so a stage that sets its own `env` still carries it.
    # The developer's local dev profile is deliberately unchanged — this is a CI-only setting.
    CARGO_PROFILE_DEV_DEBUG = "line-tables-only";
    inherit cargoExtraArgs;
    # The stale-lock preflight (`cargoLockPreflight`, RT-89) and the unpacked-L1 symlink hook
    # (`cargoLinkInherit`, RT-159). Every consumer stage starts from `commonArgs`/`hostArgs` and
    # extends this list; `layerArgs` drops `cargoLinkInherit` so `depsL0`, `wasmArtifacts`, and
    # the archetypes dependency layers keep their drvPaths unchanged.
    nativeBuildInputs = hostNativeBuildInputs ++ [
      cargoLockPreflight
      cargoLinkInherit
    ];
  };

  # --- layered dependency artifacts -------------------------------------------

  depsLock = builtins.fromTOML (builtins.readFile (r + "/Cargo.lock"));
  depsHasGitSource = builtins.any (p: lib.hasPrefix "git+" (p.source or "")) (
    depsLock.package or [ ]
  );

  # The fixed vendor path. See [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md): a REGISTRY crate's per-crate path depends only on
  # its name/version/checksum, so remapping the vendor dir to a fixed sandbox path lets L0
  # and L1 (vendored from two different locks) reuse each other's units. Git crates are not
  # content-addressed, so the remap is dropped entirely when the live lock pins any.
  stableVendorDir =
    if depsHasGitSource then
      { }
    else
      {
        postPatch = ''
          mkdir -p "$NIX_BUILD_TOP/cargo-vendor"
          # One `cp -a` per registry, not one `ln` per crate. The registry entry in the vendor
          # directory is itself a symlink, and copying it as one would hand cargo a path that
          # resolves back to the per-lock store path this hook exists to get rid of — so it is
          # dereferenced into a real directory whose crate entries stay symlinks. Written
          # as a loop over crates first, and measured: ~3 400 forks per derivation, +13 s to
          # +23 s on every stage that consumes the artifacts. Not `cp -al`: the crate entries
          # are symlinks into the store, and a hard link across the sandbox's tmpfs/store
          # boundary is EXDEV, so `-l` dereferences and fails on all of them.
          for registry in "$cargoVendorDir"/*/; do
            cp -a "$(readlink -f "$registry")" "$NIX_BUILD_TOP/cargo-vendor/$(basename "$registry")"
          done
        '';
        postConfigure = ''
          sed -i "s|$cargoVendorDir|$NIX_BUILD_TOP/cargo-vendor|g" "$CARGO_HOME/config.toml"
          # The point of the rewrite is that no layer's fingerprints name the store path, so a
          # surviving reference is the bug this hook exists to prevent, not a cosmetic miss.
          if grep -qF "$cargoVendorDir" "$CARGO_HOME/config.toml"; then
            echo "vendor path $cargoVendorDir survived the rewrite:" >&2
            cat "$CARGO_HOME/config.toml" >&2
            exit 1
          fi
          echo "vendored sources are read from $NIX_BUILD_TOP/cargo-vendor"
        '';
      };

  # Every stage that consumes the layered artifacts has to agree on the vendored source
  # path, or cargo sees a different package set and recompiles all of it. The layers (L0 has its
  # own list, `depsL0NativeBuildInputs`) start from `layerArgs`, which drops `cargoLinkInherit` so
  # `depsL0`, `wasmArtifacts` and the archetypes layers keep byte-identical drvPaths (RT-159).
  hostArgs = commonArgs // stableVendorDir;
  layerArgs = hostArgs // {
    nativeBuildInputs = lib.remove cargoLinkInherit commonArgs.nativeBuildInputs;
  };

  # A hash of what cargo and rustc read from L0, recorded in L0 at build time (RT-98): the rlibs,
  # rmetas, proc-macro and static libraries, fingerprints, and build scripts' `cargo:` directives
  # sorted, not their logs or the archive's member order. L1 copies it as `carries-l0-units`, so a
  # person can tell which build of L0 a build of L1 carries (two builds of one L0 derivation can
  # differ, [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md), RT-98 and RT-99). Nothing compares it in a build any more: L1 is a whole
  # archive, and a stage reads no L0 bytes. It stays because removing it would move L0, the layer
  # every product shares, for no gain.
  l0UnitsRecord = ''
    (
      cd "''${CARGO_TARGET_DIR:-target}"
      export LC_ALL=C
      find . -type f \( -name '*.rlib' -o -name '*.rmeta' -o -name '*.so' -o -name '*.a' \
          -o -path '*/fingerprint/*' \) -print0 \
        | sort -z | xargs -0 -r b2sum
      find . -type f -path '*/run/stdout' -print0 | sort -z \
        | while IFS= read -r -d "" f; do
            printf '%s  %s\n' "$(grep -E '^cargo::?' "$f" | sort | b2sum | cut -d' ' -f1)" "$f"
          done
    ) | b2sum | cut -d' ' -f1 > "$out/units-b2sum"
    test -s "$out/units-b2sum"
  '';

  # The bottom layer's source: the committed snapshot, wrapped so it unpacks to the same
  # build directory name (`source`) as the real tree.
  hasDepsBase = depsBase != null && lib.pathExists depsBase;

  depsBaseSrc =
    if hasDepsBase then
      lib.fileset.toSource {
        root = depsBase;
        fileset = depsBase;
      }
    else
      lib.warn "nix/deps-base is missing; falling back to a full (slow) deps build" cargoInventory;

  depsVersionOf =
    root:
    (builtins.fromTOML (builtins.readFile (toString root + "/Cargo.toml"))).workspace.package.version
      or "0.0.1";
  depsVersion = depsVersionOf src;

  depsCommonArgs = layerArgs // {
    pname = pname;
    version = depsVersion;
    src = cargoInventory;
  };

  nativeOffCheckTee = concatMapStringsSep "\n" (
    m: "cargo check --locked -p ${m.name} --all-targets 2>&1 | tee -a \"$NIX_BUILD_TOP/cargo.log\" >&2"
  ) disc.nativeOff;

  # One `build -p <crate>` pass per crate a stage builds ON ITS OWN, in both layers (RT-94).
  # Resolver 2 resolves features for the packages a command selects, not for the workspace, so
  # `-p api` turns off features the workspace passes turn on (57 crates in the template,
  # proc-macro2 among them), and a unit whose dependency changed is a new unit: 153 of api's 267
  # registry crates, and 76 of xtask's 167, were units no layer held, recompiled by every stage
  # that selects them on every commit. The same shape, and the same reasoning, as the native-off
  # client pass above: the units are not in the host passes, so they are layered rather than paid
  # for in the stage.
  #
  # Which crates: every service (`servicePackage` builds `-p <crate>`), derived from discovery so
  # a service `cargo xtask add-service` writes gets its pass without being named here; and
  # `xtask`, which `cargo xtask` (an alias for `run -p xtask`) builds alone in `ci-xtask-check`.
  # The template's `cargo cli` resolves the same registry units as `-p xtask` (measured: an
  # identical unit set), so its stage needs no pass of its own. One command PER crate, never
  # `-p a -p b`: two selections in one command unify with each other, and each stage selects one.
  #
  # `build`, not `check`: the stages build. A crate with nothing to build (no xtask in a tree)
  # contributes no pass.
  soloPackages = d: map (s: s.pname) d.services ++ optional (d.byName ? xtask) "xtask";
  soloPasses =
    d: concatMapStringsSep "\n" (p: "cargoWithProfile build --locked -p ${p}") (soloPackages d);
  # Teed into their own log, not L1's `cargo.log`: L1's count is the rebase signal ([ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)), and
  # a product service whose `-p` features differ from the snapshot's would otherwise add crates to
  # it that no lock drift explains (a product with `cli add service billing`: 82 counted together,
  # 45 by the workspace passes, the RT-76 floor, and 45 by these).
  soloPassesTee = concatMapStringsSep "\n" (
    p:
    "cargoWithProfile build --locked -p ${p} 2>&1" + " | tee -a \"$NIX_BUILD_TOP/cargo-solo.log\" >&2"
  ) (soloPackages disc);

  # The property `soloPasses` and the fixed vendor path exist for, checked where it is spent
  # (RT-95): a stage that builds one crate alone over the layers compiles no third-party crate.
  # Nothing else would notice it breaking. `cargo xtask` and `cargo cli` run `--quiet`, and the
  # service package's log only gets longer: a `servicePackage` back on `commonArgs`, an `env` or
  # `RUSTFLAGS` added to one stage, a new stage that selects a crate with no pass, or `cli`
  # gaining a dependency feature `xtask` lacks, each puts a 76-to-267-crate recompile back on
  # every commit and fails nothing. It covers the stages that call it, no others.
  #
  # Counted from cargo's JSON messages, which crane's `buildPackage` already writes to
  # `$cargoBuildLog`: a `compiler-artifact` that is not `fresh` was compiled by this stage, and
  # every package id that is not a `path+file://` one is third-party. Distinct package ids, so a
  # crate's library and build script count once. Read the way crane reads the same log
  # (`jq -R 'fromjson?'`), since cargo forwards whatever a proc-macro prints to stdout into the
  # stream; and a log without a single `compiler-artifact` is the wrong log, not a clean build
  # (every guarded stage builds at least its own crate), so it fails rather than counting 0.
  #
  # Armed only where a stage on the right arguments can read the crates from the directories L1
  # read them from (`vendor-directories`, which L1 installs): each of them is in the store (a git
  # source in the lock: the per-lock path, shared by every derivation) or under this build's own
  # `$NIX_BUILD_TOP` (the fixed path, which in the Linux sandbox is `/build` for every
  # derivation). Not compared with the stage's own directories, since a stage that reads another
  # one is the mistake the guard is for. Off the sandbox (a darwin builder, `sandbox = false`)
  # each derivation has its own build directory, so under the fixed path nothing the layers built
  # is reused by anything; the count is printed with a line saying so, and nothing fails.
  registryGuard =
    { what, log }:
    let
      jq = "${pkgs.jq}/bin/jq";
    in
    ''
      if ! ${jq} -R -e 'fromjson? | select(.reason == "compiler-artifact")' "${log}" >/dev/null; then
        echo "${what}: ${log} holds no cargo compiler-artifact message, so it is not this build's" \
          "cargo JSON log and nothing can be counted from it" >&2
        exit 1
      fi
      if [ ! -s "$cargoArtifacts/vendor-directories" ]; then
        echo "${what}: $cargoArtifacts records no vendor-directories; the guard needs L1" \
          "(depsL1) as the stage's cargoArtifacts" >&2
        exit 1
      fi
      registry_units=$(
        ${jq} -R -r \
          'fromjson? | select(.reason == "compiler-artifact" and .fresh == false)
            | .package_id | select(test("path\\+file://") | not)' "${log}" | sort -u
      )
      compiled=$(printf '%s' "$registry_units" | grep -c . || true)
      echo "${what}: compiled $compiled registry crates"
      unreachable=
      for dir in $(sed -E 's/^directory = "(.*)"$/\1/' "$cargoArtifacts/vendor-directories"); do
        case "$dir" in
          "$NIX_BUILD_TOP"/* | ${builtins.storeDir}/*) ;;
          *) unreachable="$dir" ;;
        esac
      done
      if [ -n "$unreachable" ]; then
        echo "${what}: not checked: the dependency layers read the vendored crates from" \
          "$unreachable, which this build (NIX_BUILD_TOP=$NIX_BUILD_TOP) cannot share; outside the" \
          "Linux sandbox's fixed /build the layers are not reused at all"
      elif [ "$compiled" -gt 0 ]; then
        printf '%s\n' "$registry_units" >&2
        echo "${what} compiled the third-party crates above, which the dependency layers are" \
          "meant to hold: the stage's arguments differ from the layers' (hostArgs), or the crate" \
          "it selects has no pass in soloPackages (both in nix/pipeline/pipeline.nix)" >&2
        exit 1
      fi
    '';

  # L0's cargo command is read from the SNAPSHOT's manifests, never the live tree's (RT-76). The
  # snapshot is the only thing L0 builds, so it is the only thing L0 may be keyed by: derived from
  # the live tree, the `--exclude` list and the native-off `-p` passes made L0 a different
  # derivation in every product even over a byte-identical snapshot, and no product could
  # substitute the layer the template's CI had already pushed. `cli new` keeps the template's
  # snapshot as it is, so a new product's L0 IS the template's — [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md), "the bottom layer is
  # shared". What still reaches L0 from the product: the pins and the live lock's git-source gate
  # (`stableVendorDir`), each of which makes L0 product-private, never wrong. Not `pname` (RT-85):
  # L0 has a name of its own, so a product that names its layers differently still shares it, and
  # not the live tree's desktop shell (`depsL0NativeBuildInputs`). `check-template` asserts the
  # two `drvPath`s agree.
  #
  # The name is the one L0 has always had (the template's `pname`), so fixing it did not move
  # the layer every product substitutes.
  depsL0Pname = "rust-app-template";
  depsBaseDisc = if hasDepsBase then import ./discovery.nix { inherit lib; } depsBase else disc;
  depsL0ExtraArgs =
    let
      excluded = concatMapStringsSep " " (m: "--exclude ${m.name}") depsBaseDisc.hostExcluded;
    in
    "--locked --workspace${optionalString (depsBaseDisc.hostExcluded != [ ]) " ${excluded}"}";
  depsL0NativeOffCheck = concatMapStringsSep "\n" (
    m: "cargo check --locked -p ${m.name} --all-targets"
  ) depsBaseDisc.nativeOff;

  depsCraneLib =
    if depsToolchain == null then craneLib else craneLib.overrideToolchain (_: depsToolchain);

  # L0 — the frozen snapshot.
  depsL0 = depsCraneLib.buildDepsOnly (
    depsCommonArgs
    // {
      pname = depsL0Pname;
      nativeBuildInputs = depsL0NativeBuildInputs;
      src = depsBaseSrc;
      version = if hasDepsBase then depsVersionOf depsBase else depsVersion;
      cargoExtraArgs = depsL0ExtraArgs;
      buildPhaseCargoCommand = ''
        cargoWithProfile check ${depsL0ExtraArgs} --all-targets
        cargoWithProfile build ${depsL0ExtraArgs}
        ${depsL0NativeOffCheck}
        ${soloPasses depsBaseDisc}
      '';
      # Which build of L0 this is, by its units (`l0UnitsRecord`, RT-98). Before crane's own install
      # hook, while the target directory is still there.
      postInstall = ''
        mkdir -p "$out"
        ${l0UnitsRecord}
      '';
    }
  );

  # Workspace members whose names do not collide with any external (registry/git) package in the
  # live lock: their dummy build-dir trees are stripped from `depsL1` so consumers never see
  # read-only symlinked member units. Any colliding name is kept and listed in
  # `$out/writable-build-dirs` for `cargoLinkInherit` to deep-copy.
  depsExternalNames = lib.genAttrs (map (p: p.name) (
    filter (p: p ? source) (depsLock.package or [ ])
  )) (_: null);
  l1StrippedMembers = filter (m: !(builtins.hasAttr m.name depsExternalNames)) disc.members;
  l1CollidingMembers = filter (m: builtins.hasAttr m.name depsExternalNames) disc.members;

  # L1 — the live lock's layer, compiled over L0 and stored unpacked as `$out/target` (RT-99,
  # RT-159).
  depsL1Args = depsCommonArgs // {
    src = workspaceDummy;
    pnameSuffix = "-deps-l1";
    cargoArtifacts = depsL0;
    cargoVendorDir = liveCargoVendorDir;
    doCheck = true;
    # Stored unpacked (`$out/target`) instead of as `target.tar.zst` (RT-159, [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)): each
    # consumer stage symlinks it in <1 s via `cargoLinkInherit` instead of unpacking 9.3 GB per
    # stage. Still carries L0's units whole by copy (never by symlink or `.prev` to L0), keeping
    # RT-99's self-consistency and keeping `depsL0` out of every consumer's closure.
    doInstallCargoArtifacts = false;
    # `$out/target` is a raw Cargo artifact tree, not an installable package: stdenv's fixupPhase
    # would otherwise walk all 8.7 GB running `patchelf` on `.o` files (`wrong ELF type`),
    # rewriting proc-macro RPATHs, and `patchShebangs` (~33 s locally, more on 2-vCPU runners).
    # `dontFixup` (not `dontStrip`, which would trigger crane's `remapPathPrefixHook`) skips it
    # cleanly while `remove-references-to` in `postInstall` and `disallowedReferences` still run.
    dontFixup = true;
    # First, L0's path out of the units it carries, before moving them to `$out/target`. Every
    # ELF file L0's build linked (proc-macros, build scripts, dummy binaries) has `<L0>/lib` in
    # its RUNPATH, which stdenv's linker wrapper adds and nothing loads from, since L0's output
    # holds only its archive. On an unpacked output Nix scans every raw byte, so any surviving
    # hash would pull L0 into L1's closure; `disallowedReferences` makes a miss a build failure.
    disallowedReferences = [ depsL0 ];
    # Snapshot the exported environment right before cargo runs so `postInstall` can record the
    # exact values of every variable L1's units track (`link-env`).
    preBuild = ''
      env -0 > "$NIX_BUILD_TOP/l1-prebuild.env0"
    '';
    postInstall = ''
      ${linkEnvHelpers}
      ${cargoMaterializeLayerSymlinks}
      target_dir="''${CARGO_TARGET_DIR:-target}"

      # 1. Strip workspace dummy units (0.58 GB / 2 718 entries in the template) before scanning or
      #    moving: real builds replace these units, and leaving them read-only symlinked would
      #    make cargo fail with EACCES.
      if [ -d "$target_dir/debug" ]; then
        ${concatMapStringsSep "\n        " (
          m: ''rm -rf "$target_dir/debug/build/"${lib.escapeShellArg m.name}''
        ) l1StrippedMembers}
        find "$target_dir/debug" -maxdepth 1 -type f -delete
        rm -rf "$target_dir/debug/examples" "$target_dir/debug/incremental"
      fi
      find "$target_dir" -maxdepth 2 -name '.cargo*lock' -delete
      ${optionalString (l1CollidingMembers != [ ]) ''
        printf '%s\n' ${concatMapStringsSep " " (m: lib.escapeShellArg m.name) l1CollidingMembers} \
          > "$out/writable-build-dirs"
      ''}

      # 2. Materialize build-script links before moving the tree out of the sandbox. Scrub
      #    L0 references from the resulting files too, including any symlink referents.
      _cargoMaterializeLayerSymlinks "$target_dir"
      ( grep -rlZF -- ${depsL0} "$target_dir" || [ $? = 1 ] ) \
        | xargs -0 -r ${pkgs.removeReferencesTo}/bin/remove-references-to -t ${depsL0}

      # 3. Record `link-env`: every env var tracked by L1's units (`rerun-if-env-changed` in
      #    `run/stdout`, `# env-dep:` in `out/*.d`), fixed rustc/cargo build flags, and any set
      #    `CARGO_{BUILD,PROFILE,TARGET}_*` (minus cargo-injected per-unit and per-machine vars),
      #    plus the digest of root `.cargo/config{,.toml}`.
      names_raw="$NIX_BUILD_TOP/l1-env-names.raw"
      names_clean="$NIX_BUILD_TOP/l1-env-names.clean"
      {
        find "$target_dir" -type f -path '*/run/stdout' -print0 \
          | xargs -0 -r sed -nE 's/\r$//; s/^cargo::?rerun-if-env-changed=([A-Za-z_][A-Za-z0-9_-]*)$/\1/p'
        find "$target_dir" -type f -path '*/out/*.d' -print0 \
          | xargs -0 -r sed -nE 's/\r$//; s/^# env-dep:([A-Za-z_][A-Za-z0-9_-]*)(=.*)?$/\1/p'
        printf '%s\n' \
          RUSTFLAGS RUSTDOCFLAGS RUSTC RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER \
          RUSTC_BOOTSTRAP CARGO_ENCODED_RUSTFLAGS CARGO_ENCODED_RUSTDOCFLAGS \
          CARGO_INCREMENTAL CARGO_PROFILE
        while IFS= read -r -d "" entry; do
          key="''${entry%%=*}"
          case "$key" in
            CARGO_BUILD_* | CARGO_PROFILE_* | CARGO_TARGET_*) printf '%s\n' "$key" ;;
          esac
        done < "$NIX_BUILD_TOP/l1-prebuild.env0"
      } | LC_ALL=C sort -u > "$names_raw"
      while IFS= read -r key; do
        case "$key" in
          CARGO_PKG_* | CARGO_MANIFEST_* | CARGO_FEATURE_* | CARGO_CFG_* \
            | OUT_DIR | TARGET | HOST | NUM_JOBS | OPT_LEVEL | DEBUG | PROFILE \
            | CARGO_BUILD_JOBS | CARGO_TARGET_DIR) ;;
          *) printf '%s\n' "$key" ;;
        esac
      done < "$names_raw" > "$names_clean"
      _link_env_render "$NIX_BUILD_TOP/l1-prebuild.env0" "$names_clean" > "$out/link-env"
      test -s "$out/link-env"

      # 4. Metadata read by `registryGuard`, `cargoLinkInherit`, and `ci-deps`.
      grep -E '^directory = ' "$CARGO_HOME/config.toml" | LC_ALL=C sort -u > "$out/vendor-directories"
      test -s "$out/vendor-directories"
      cp "$cargoArtifacts/units-b2sum" "$out/carries-l0-units"
      cp "$NIX_BUILD_TOP/compiled-registry-crates" "$out/"

      # 5. Move `target/` into `$out/target` one `debug/build/<crate>` directory at a time so
      #    `ci-deps` never holds two 8.7 GB trees concurrently on an ephemeral 50 GiB slot.
      mkdir -p "$out/target/debug/build"
      if [ -d "$target_dir/debug/build" ]; then
        (
          shopt -s nullglob
          for d in "$target_dir"/debug/build/*; do
            cp -a "$d" "$out/target/debug/build/"
            rm -rf "$d"
          done
        )
      fi
      cp -a "$target_dir/." "$out/target/"
      rm -rf "$target_dir"
    '';
    env.CRANE_BUILD_DEPS_ONLY = 1;
    # A stale lock is caught before this by `cargoLockPreflight`, which every derivation on
    # `commonArgs` runs (RT-89); it used to be a block here, in L1 alone.
    buildPhaseCargoCommand = ''
      cargoWithProfile check ${cargoExtraArgs} --all-targets 2>&1 | tee "$NIX_BUILD_TOP/cargo.log" >&2
      cargoWithProfile build ${cargoExtraArgs} 2>&1 | tee -a "$NIX_BUILD_TOP/cargo.log" >&2
      ${nativeOffCheckTee}
      ${soloPassesTee}
    ''
    + concatMapStrings (args: "cargoWithProfile check ${cargoExtraArgs} ${args}\n") extraCheckPasses;
    checkPhaseCargoCommand = ''
      cargoWithProfile test ${cargoExtraArgs} --no-run 2>&1 | tee -a "$NIX_BUILD_TOP/cargo.log" >&2
      # Distinct registry crates, not a raw `Compiling` count: a raw count double-counts
      # the workspace stubs across the check and build passes and misses the `Checking`
      # units cargo only metadata-checks. Workspace members are the lines carrying a
      # `(/build/source/...)` path; every other `Compiling`/`Checking` line is a registry
      # crate (this repo has no git sources — see `depsHasGitSource`). Deduped across the
      # four passes, so a crate recompiled by check, build and the client pass counts
      # once. The `|| true`
      # is load-bearing: `set -o pipefail` turns a no-match `grep` into a failed pipeline,
      # and a no-change commit legitimately compiles nothing.
      compiled=$(
        sed -E 's/\x1b\[[0-9;]*m//g' "$NIX_BUILD_TOP/cargo.log" |
          grep -E '^ *(Compiling|Checking) ' |
          grep -vF '(' |
          sed -E 's/^ *(Compiling|Checking) +([^ ]+) v([^ ]+).*/\2 \3/' |
          sort -u |
          wc -l
      ) || true
      printf '%s\n' "$compiled" > "$NIX_BUILD_TOP/compiled-registry-crates"
      echo "layered deps: L1 compiled $compiled registry crates (see just deps::drift)"
      ${optionalString (soloPackages disc != [ ]) ''
        # The per-crate passes' own count, apart: their feature variants are not drift.
        solo=$(
          sed -E 's/\x1b\[[0-9;]*m//g' "$NIX_BUILD_TOP/cargo-solo.log" |
            grep -E '^ *(Compiling|Checking) ' |
            grep -vF '(' |
            sed -E 's/^ *(Compiling|Checking) +([^ ]+) v([^ ]+).*/\2 \3/' |
            sort -u |
            wc -l
        ) || true
        echo "layered deps: the per-crate -p passes compiled $solo registry crates" \
          "(feature variants for ${concatStringsSep ", " (soloPackages disc)}; not drift)"
      ''}
    '';
  };

  depsL1 = craneLib.mkCargoDerivation depsL1Args;

  cargoArtifacts = depsL1;

  liveCargoVendorDir = craneLib.vendorCargoDeps depsCommonArgs;
  compileArgs =
    {
      roots,
      allTargets ? false,
      extraFiles ? [ ],
    }:
    let
      members = cargoClosure { inherit roots allTargets; };
    in
    {
      src = stageSource (lib.fileset.unions (cargoStageFiles members allTargets ++ extraFiles));
      cargoVendorDir = liveCargoVendorDir;
      # Fill absent workspace targets, including explicit test/example/bench targets
      # omitted from build-only sources. Keep the vendor setup and the `source` build
      # directory name so Cargo can reuse dependency fingerprints.
      postPatch =
        (hostArgs.postPatch or "")
        + optionalString (!allTargets || length members < length disc.members) ''
          cp -R --update=none ${workspaceDummy}/. .
        '';
    };

  # crane's vendored-source rewrite, run after the fixup and only when the output still names a
  # vendored store path (the comment in `servicePackage` measures why). Shared with the release
  # packages (RT-84), which take it with `doNotRemoveReferencesToVendorDir`, as the service does.
  vendorRewriteAfterFixup = ''
    # The hashes crane's hook would rewrite, collected the way it collects them: the vendor
    # directory itself and every crate symlink under each registry in it.
    vendored="$NIX_BUILD_TOP/vendored-store-hashes"
    {
      echo "$cargoVendorDir"
      find -L "$cargoVendorDir" -mindepth 1 -maxdepth 1 -type d -print0 |
        xargs -0 -I DIR find -H DIR -type l -printf '%l\n'
    } | { grep --ignore-case --only-matching '${builtins.storeDir}/[a-z0-9]\{32\}' || true; } |
      sort -u > "$vendored"
    if [ -s "$vendored" ] && grep -r --quiet --text --ignore-case --fixed-strings \
        --file="$vendored" "$out"; then
      removeReferencesToVendoredSources "$out" "$cargoVendorDir"
    else
      echo "no vendored store path in $out after the fixup; crane's rewrite skipped"
    fi
  '';

  # --- services: one build, everything else derived from it --------------------
  #
  # Every service is built ONCE, here, and the image (and, from PR B, the NixOS module and its
  # VM checks) is derived from that one build. The alternative — one `cargo build` per artefact
  # — is how a template ends up with four spellings of the same binary and no guarantee they
  # are the same bytes.
  #
  # `cargoArtifacts = depsL1` is what makes this a build rather than a cold rebuild: the same
  # dependency layer every other stage consumes, so adding a service costs its own crates and
  # nothing else. `--locked -p <crate>` builds that one crate's binaries; a service that needs a
  # second binary adds a `[[bin]]`, not a second entry here.
  #
  # Two things have to hold for the layer to be reused, and until RT-94 neither did — the stage
  # compiled all 267 of api's registry crates on every commit:
  #   - `hostArgs`, not `commonArgs`: the fixed vendor path ([ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)). Cargo records a registry
  #     crate's source path in its unit, so a build that reads the crates from the per-lock store
  #     path matches no unit the layers built from `$NIX_BUILD_TOP/cargo-vendor`.
  #   - the layers' per-crate pass (`soloPasses`), for the features `-p` resolves.
  servicePackage =
    svc:
    craneLib.buildPackage (
      hostArgs
      // {
        inherit (compileArgs { roots = [ disc.byName.${svc.pname} ]; }) src cargoVendorDir postPatch;
        pname = svc.pname;
        version = depsVersion;
        cargoArtifacts = depsL1;
        cargoExtraArgs = "--locked -p ${svc.pname}";
        # The tests are `ci-test`'s job, over the whole workspace and in one derivation. Here the
        # question is "does this package build", and re-running the suite per service would make a
        # package build depend on a database-shaped world it does not have.
        doCheck = false;
        # crane's vendored-source hook rewrites every installed file with one `sed -i` whose pattern
        # is an alternation of every vendored crate's store hash, case-insensitive, and it runs in the
        # install phase, on the binary as cargo left it, debug info and all: 134 s of api's 294 s on a
        # 2-CPU runner. Under the per-lock vendor path it matters (master's api named the vendor
        # directory in 1422 panic locations, which it blanked). Under the fixed one those locations
        # read `/build/cargo-vendor/...` (reproducible where `NIX_BUILD_TOP` is the sandbox's `/build`,
        # and only there: [ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)'s RT-94 amendment), and the only store hashes left are in debug
        # sections (C objects a build script compiled record canonical paths), which the fixup's
        # `strip -S` deletes a moment later. So the same function runs AFTER the fixup, and only when a
        # fixed-string scan for the hashes finds one in the output that ships (0.2 s on 690 MB): the
        # git-source fallback, a `dontStrip` build, or a crate path in a kept section is rewritten
        # exactly as before. The function is crane's own, called with the same arguments.
        doNotRemoveReferencesToVendorDir = true;
        # crane's build phase leaves cargo's JSON messages in `$cargoBuildLog`; the build fails here,
        # before the install, when the layers did not cover the build (RT-95).
        postBuild = registryGuard {
          what = "service package ${svc.pname}";
          log = "$cargoBuildLog";
        };
        # The bundle: the web shell's Trunk `dist/` when a `web-shell` is declared and its crate
        # has a trunk derivation, otherwise the fallback `spa` (the committed demo bundle).
        # `web.dir` is still configuration — nothing is served unless the deployment says so.
        postInstall =
          let
            hasWebShell = svc.webShellCrate != null && builtins.hasAttr svc.webShellCrate.name trunkDerivations;
            bundle =
              if hasWebShell then
                "${trunkDerivations.${svc.webShellCrate.name}}"
              else if svc.spa != null then
                src + "/${svc.dir}/${svc.spa}"
              else
                null;
          in
          optionalString (bundle != null) ''
            install -d $out/share/${svc.name}
            # `--no-preserve=mode`: the bundle is a store path, so a plain `cp -r` carries 444 out of
            # it and crane's `stripReferencesToRustToolchain` hook — which rewrites every text file
            # with `sed -i` — then fails on a read-only file in `$out` with an error naming neither
            # the copy nor the hook.
            cp -r --no-preserve=mode ${bundle} $out/share/${svc.name}/web
          '';
        postFixup = vendorRewriteAfterFixup;
      }
    );

  # The image, as a stream rather than a tarball: `dockerTools.streamLayeredImage` emits a
  # script that writes the archive to stdout, so a push pipes it into skopeo and a VM hands it
  # to podman without ever materialising a multi-hundred-megabyte file in the store.  #
  # The shape is decision 4: a fixed unprivileged uid with passwd/group entries (a numeric
  # `User` with no entry makes glibc's lookups fail in ways that name neither the uid nor the
  # image), CA roots and zoneinfo (a scratch image has neither, and a TLS handshake or a
  # `Local::now()` then fails at runtime), no shell and no coreutils (nothing in the image needs
  # them; the entrypoint is the binary), the base config only, and the variables that make the
  # binary find them.
  serviceImage =
    svc: package:
    let
      uid = "10001";
      caBundle = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
      # The bundle, at the FHS path rather than where the package keeps it. `contents` merges a
      # store path's top-level directories into the image root, so the package's
      # `$out/share/...` would land at `/share/...` — and copying it again in `extraCommands`
      # would put the whole bundle in the image twice. A one-file tree is the small layer that
      # gets it to `/usr/share` without that.
      hasWebBundle = svc.webShellCrate != null || svc.spa != null;
      webTree =
        if !hasWebBundle then
          null
        else
          pkgs.runCommand "${svc.name}-web" { } ''
            mkdir -p $out/usr/share/${svc.name}
            cp -r --no-preserve=mode ${package}/share/${svc.name}/web $out/usr/share/${svc.name}/web
          '';
    in
    pkgs.dockerTools.streamLayeredImage {
      name = svc.name;
      tag = "latest";
      contents = [
        package
        pkgs.cacert
        pkgs.tzdata
      ]
      ++ optionals (webTree != null) [ webTree ];
      config = {
        User = "${uid}:${uid}";
        WorkingDir = "/";
        Entrypoint = [
          "/bin/${svc.pname}"
          "serve"
        ];
        Env = [
          # The product's directory, like `nix/pipeline/module.nix`: the same file a host and a
          # container read is `/etc/<product>/<service>.toml`. The path is private to the image
          # either way; agreeing on the shape is what stops the two from drifting apart.
          "APP_CONFIG_DIR=/etc/${productName}"
          "SSL_CERT_FILE=${caBundle}"
          "TZDIR=${pkgs.tzdata}/share/zoneinfo"
          # The committed config binds loopback, which is right for a devenv process and
          # useless in a container: nothing outside the container can reach a socket on its
          # 127.0.0.1. One variable, and the deployment does not have to patch the file.
          "APP__APPLICATION__HOST=0.0.0.0"
        ]
        ++ optionals (hasWebBundle) [
          # Where the package put the bundle. The service serves nothing until `web.dir` is
          # set, which is why this is here and not a default in the binary.
          "APP__WEB__DIR=/usr/share/${svc.name}/web"
        ];
        ExposedPorts = optionalAttrs (svc.port != null) {
          "${toString svc.port}/tcp" = { };
        };
      };
      extraCommands = ''
        mkdir -p etc/${productName} tmp
        chmod 1777 tmp

        # The uid needs a name for the same reason it needs to be numeric at all: `User` in an
        # OCI config is resolved by the runtime, and anything that calls `getpwuid` — a logging
        # crate filling in a username, an allocator naming an arena — fails with "no such user"
        # rather than with the uid. No shell: `/sbin/nologin` does not exist in this image, and
        # nothing may log in anyway.
        echo 'app:x:${uid}:${uid}:app:/nonexistent:/sbin/nologin' > etc/passwd
        echo 'app:x:${uid}:' > etc/group

        # The base configuration only. `<name>.local.toml` is a devenv overlay (reflection on,
        # a service name for the local collector) and a deployment that baked it would publish
        # its schema to anyone who can reach the port.
        cp ${src + "/${svc.dir}/config/${svc.name}.toml"} etc/${productName}/${svc.name}.toml
      '';
    };

  # The archive, checked rather than pushed: the template never publishes its own images
  # (decision 5). What it does on every push is prove the archive parses and carries the
  # contract a deployment depends on — the entrypoint, the user, the exposed port, the variables
  # that make the binary find its configuration — so a broken image fails here, in ci-pure,
  # instead of at a registry the product configured.
  #
  # No network and no docker daemon: `streamLayeredImage` writes the archive to stdout, skopeo's
  # `docker-archive:` transport reads the file, and `--config --raw` prints the OCI config as
  # stored in it. The assertions say what they mean on failure, because "jq exit 1" in a
  # derivation names neither the image nor the field.
  serviceImageValidation =
    svc: image:
    pkgs.runCommand "${svc.name}-image-validate"
      {
        nativeBuildInputs = [
          pkgs.skopeo
          pkgs.jq
        ];
      }
      ''
        ${image} > image.tar
        skopeo inspect --config --raw docker-archive:image.tar > config.json

        fail() {
          echo "services.${svc.name}: the image archive does not carry its contract: $*" >&2
          echo "--- image config ---" >&2
          cat config.json >&2
          exit 1
        }

        jq -e '.config.Entrypoint == [ "/bin/${svc.pname}", "serve" ]' config.json >/dev/null \
          || fail "the entrypoint is not [/bin/${svc.pname} serve]"
        jq -e '.config.User == "10001:10001"' config.json >/dev/null \
          || fail "the user is not 10001:10001"

        ${optionalString (svc.port != null) ''
          jq -e '.config.ExposedPorts | has("${toString svc.port}/tcp")' config.json >/dev/null \
            || fail "port ${toString svc.port}/tcp is not exposed"
        ''}

        # The three paths the binary needs at runtime, plus the config directory. `TZDIR` and
        # `SSL_CERT_FILE` are the ones whose absence surfaces as a runtime failure rather than a
        # startup one: a TLS handshake with no roots, a `Local::now()` with no zoneinfo.
        for variable in APP_CONFIG_DIR=/etc/${productName} TZDIR SSL_CERT_FILE; do
          jq -e --arg prefix "$variable" '.config.Env | any(startswith($prefix))' config.json >/dev/null \
            || fail "$variable is not in the environment"
        done

        ${optionalString (svc.webShellCrate != null || svc.spa != null) ''
          jq -e '.config.Env | any(startswith("APP__WEB__DIR=/usr/share/${svc.name}/web"))' config.json >/dev/null \
            || fail "APP__WEB__DIR is not in the environment, so the baked bundle would never be served"
        ''}

        echo "${svc.name}-image: archive parses, and carries its entrypoint, user, port and environment" > $out
      '';

  # The discovery entry for a service, by name. `services` is keyed by name and carries the
  # delivery surface (package, image, module, checks); the facts a check needs — the crate and
  # the bundle — come from discovery, so they are looked up rather than copied into the surface.
  discovered = listToAttrs (
    map (svc: {
      name = svc.name;
      value = svc;
    }) disc.services
  );

  # One service's NixOS module, built for a named product. Called once with this tree's own
  # product for the delivery outputs, and again by `twoProductsCheck` below under a second name —
  # which is how "two products on one host" is proved without generating a second product.
  serviceModule =
    forProduct: svc: package:
    import ./module.nix { inherit lib; } {
      product = forProduct;
      inherit (svc)
        name
        pname
        port
        hasDatabase
        settings
        settingsText
        host
        ;
      hasWeb = svc.webShellCrate != null || svc.spa != null;
      inherit package;
    };

  # The delivery surface the flake maps into its outputs — one entry per discovered service,
  # named by the service. Everything in it derives from the ONE package build above: the image
  # from the package, the NixOS module's default package from it, and the VM checks from both.
  # Adding a service adds an entry; nothing here or in the flake learns its name.
  services = listToAttrs (
    map (
      svc:
      let
        package = servicePackage svc;
        image = serviceImage svc package;
        # The NixOS module: one generic module, called with the facts discovery read out of the
        # service's own manifest and configuration, and with the product whose names it carries.
        module = serviceModule productName svc package;
      in
      {
        name = svc.name;
        value = {
          inherit package image module;
          # The product the module is namespaced by; the flake needs it to name the option it
          # defaults the package of, without importing anything that depends on `pkgs`.
          product = productName;
          # The two checks that prove the artefacts run. A NixOS test is a Linux-only derivation,
          # and guarding here keeps `packages` meaningful on every system the flake declares.
          vmTests = optionalAttrs pkgs.stdenv.hostPlatform.isLinux (
            import ./vm-tests.nix { inherit lib pkgs; } {
              inherit (svc)
                name
                pname
                port
                hasAuth
                hasWebAuth
                hasIssuer
                ;
              servesWebShell = serviceHasWebShell svc;
              inherit
                package
                image
                module
                issuerSigningKey
                ;
              product = productName;
            }
          );
        };
      }
    ) disc.services
  );

  # `<name>`, `<name>-image`, `<name>-settings-merge` and `<name>-image-validate` in `packages`,
  # so a deployment can `nix build .#<svc>`, a push can pipe `.#<svc>-image` into skopeo, and
  # ci-pure runs the two checks — all without knowing about `services`. The VM checks are split
  # out (`serviceVmTests`, below): they need KVM, so ci-vm builds them in their own job rather
  # than ci-pure, which runs on the generic `nix` label.
  servicePackages = lib.concatMapAttrs (
    name: svc:
    {
      ${name} = svc.package;
      "${name}-image" = svc.image;
    }
    // optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
      "${name}-settings-merge" = settingsMergeCheck name svc.module;
      "${name}-image-validate" = serviceImageValidation discovered.${name} svc.image;
    }
  ) services;

  # The two VM checks per service, alone: `<name>-module-vm` and `<name>-image-vm`. They are
  # `runNixOSTest` derivations, which boot a guest and so need KVM close to the slot — the one
  # thing in the pipeline that does. Exposed in `packages` (as before) but built by the ci-vm
  # job's aggregate, not by ci-pure.
  serviceVmTests = lib.concatMapAttrs (
    name: svc: lib.concatMapAttrs (kind: drv: { "${name}-${kind}-vm" = drv; }) (svc.vmTests or { })
  ) services;

  # The eval-level check that a deployment's `settings` MERGE. Two modules each set one key
  # under `settings.database`; with an attrset option the later definition would replace
  # `database` wholesale, the written file would lose one key, and the service would start with
  # half its configuration. `settings` is a freeform submodule precisely so that cannot happen,
  # and this is what holds it: evaluate a system with both definitions and read the file the
  # module generated. Evaluation is the whole test — the property is option merging, and the
  # file is generated at evaluation rather than built.
  settingsMergeCheck =
    name: module:
    let
      option = "services.${productName}.${name}";
      evaluated = pkgs.nixos [
        module
        {
          system.stateVersion = lib.trivial.release;
          services.${productName}.${name} = {
            enable = true;
            # Two definitions of the same option, one key each.
            settings.database = {
              host = "merge-check";
            };
          };
        }
        {
          services.${productName}.${name}.settings.database = {
            port = 6543;
          };
        }
      ];
      file = evaluated.config.environment.etc."${productName}/${name}.toml".source;
    in
    pkgs.runCommand "${name}-settings-merge" { } ''
      # Named failures, not bare `grep -q` exits: the regression this guards is a lost key, and a
      # bare exit code sends the reader to the module to work out which one went missing.
      grep -q 'host = "merge-check"' ${file} || {
        echo "${option}.settings: the host key was lost, so two definitions of settings.database did not merge — the generated file is:" >&2
        cat ${file} >&2
        exit 1
      }
      grep -q '^port = 6543' ${file} || {
        echo "${option}.settings: the port key was lost — the generated file is:" >&2
        cat ${file} >&2
        exit 1
      }
      echo "${option}.settings: two definitions merged into one file" > $out
    '';

  # Two products on one host — the check that every name the module creates is namespaced by the
  # product and not by the service's crate.
  #
  # Every scaffolded service is called `api` (that is what `just add service api` makes), so two
  # products' modules imported into one system are one system with two `api` services in it.
  # Before the module namespaced what it creates, that was a conflict on `services.api`,
  # `api.service` and `/etc/api/api.toml` at evaluation — or, where two identical definitions
  # merged, one product quietly running the other's unit.
  #
  # The second product is the same service's module under another name, which is what two
  # products ARE: the same template, the same crate names, a different `[publish].project`.
  # Evaluating the system is the whole test; nothing is built.
  #
  # The accounts are asserted too, which is why both services run with `dynamicUser = false`: a
  # dynamic uid would hide an account collision, and the account is the third of the three names
  # that collided.
  twoProductsCheck =
    if disc.services == [ ] then
      null
    else
      let
        svc = builtins.head disc.services;
        package = servicePackage svc;
        other = "second-product";
        system = pkgs.nixos [
          (serviceModule productName svc package)
          (serviceModule other svc package)
          {
            system.stateVersion = lib.trivial.release;
            services.${productName}.${svc.name} = {
              enable = true;
              dynamicUser = false;
            };
            services.${other}.${svc.name} = {
              enable = true;
              dynamicUser = false;
            };
          }
        ];
        units = builtins.attrNames system.config.systemd.services;
        configs = builtins.attrNames system.config.environment.etc;
        accounts = builtins.attrNames system.config.users.users;
        mine = "${productName}-${svc.name}";
        theirs = "${other}-${svc.name}";
        expect = ok: message: if ok then "" else "fail ${lib.escapeShellArg message}";
        expectUnit =
          unit:
          expect (lib.elem unit units) "${unit}.service is missing: the module did not namespace its unit by the product";
        expectConfig =
          path:
          expect (lib.elem path configs) "${path} is missing: the module did not namespace its configuration by the product";
        expectAccount =
          account:
          expect (lib.elem account accounts) "the account ${account} is missing: the module did not namespace it by the product";
      in
      pkgs.runCommand "two-products-one-system" { } ''
        fail() { echo "two products on one host: $*" >&2; exit 1; }

        # The option tree a deployment writes: `services.<product>.<service>`, both products in
        # one system, neither one a conflict. `or false` rather than a bare path, so a module
        # that stopped declaring the tree fails with the message below instead of a Nix trace
        # about a missing attribute.
        ${expect (system.config.services.${productName}.${svc.name}.enable or false
        ) "services.${productName}.${svc.name}.enable is not the option the module declares"}
        ${expect (system.config.services.${other}.${svc.name}.enable or false
        ) "services.${other}.${svc.name}.enable is not the option the module declares"}

        ${expectUnit mine}
        ${expectUnit theirs}
        ${expectConfig "${productName}/${svc.name}.toml"}
        ${expectConfig "${other}/${svc.name}.toml"}
        ${expectAccount mine}
        ${expectAccount theirs}

        echo "two products on one host: both units exist, both configurations are written, and both accounts are their own" > $out
      '';

  # The test-only key an issuer signs with in the VM tests: `accounts::testing`'s committed key A
  # (public, protects nothing), copied from the tree being built so it is the key the product's
  # own crate carries. Read only when a VM test is told the service is an issuer: a real issuer
  # links `crates/accounts`, and `authIssuerCheck` forces the issuer case only in a tree that has
  # that crate (RT-97), so a tree without `crates/accounts` never asks for it.
  issuerSigningKey = builtins.path {
    path = src + "/crates/accounts/src/testing/test-only-signing-key-a.pem";
    name = "accounts-test-only-signing-key.pem";
  };

  # A service that verifies credentials must be given an issuer by the VM tests, or both of its
  # checks fail at config load. The template cannot notice: its own `services/api` has no
  # `[auth]` (ADR 0027 — verification is a generator, not a default), so its VM tests never
  # exercise the path, and the breakage surfaced only in a product that had run
  # `cargo xtask add-auth-oidc`. This is the cheap check that would have caught it. It
  # evaluates the two VM tests' nodes and reads the environment they give the service; no VM is
  # built, which is also why it can run in `ci-pure` rather than in a stage of its own.
  #
  # Two properties. The mechanism: forced auth/web nodes carry all required settings, while
  # forced verifier-only nodes still carry just the issuer. The wiring: each REAL service
  # gets exactly what its parsed configuration and direct OIDC feature selection require.
  # Read the raw settings/manifest rather than discovery's booleans, so broken discovery or
  # a dropped VM-test argument cannot agree with itself. The template's wiring case is
  # vacuous for auth; a generated product exercises it. No VM or service binary is built.
  authIssuerCheck =
    if disc.services == [ ] || !pkgs.stdenv.hostPlatform.isLinux then
      null
    else
      let
        expected = hasAuth: hasWebAuth: hasIssuer: {
          APP__AUTH__ISSUER = hasAuth;
          APP__AUTH__PUBLIC_URL = hasWebAuth || hasIssuer;
          APP__AUTH__COOKIE_KEY = hasWebAuth;
          APP__AUTH__ISSUER__SIGNING_KEY_FILE = hasIssuer;
          APP_PROFILE = hasIssuer;
        };
        testsFor =
          svc: hasAuth: hasWebAuth: hasIssuer:
          let
            package = servicePackage svc;
          in
          import ./vm-tests.nix { inherit lib pkgs; } {
            inherit (svc) name pname port;
            servesWebShell = serviceHasWebShell svc;
            inherit
              hasAuth
              hasWebAuth
              hasIssuer
              package
              issuerSigningKey
              ;
            image = serviceImage svc package;
            module = serviceModule productName svc package;
            product = productName;
          };
        # The environment each running thing is given, by node.
        environments = svc: tests: {
          "module-vm dynamic node" =
            tests.module.nodes.dynamic.services.${productName}.${svc.name}.environment;
          "module-vm peer node" = tests.module.nodes.peer.services.${productName}.${svc.name}.environment;
          "image-vm container" =
            tests.image.nodes.machine.virtualisation.oci-containers.containers.${svc.name}.environment;
        };
        failures =
          svc: tests: want:
          lib.concatMap (
            node:
            lib.concatMap (
              key:
              let
                has = (environments svc tests).${node} ? ${key};
              in
              lib.optional (has != want.${key})
                "${svc.name} ${node}: ${key} is ${if has then "present" else "absent"}, expected ${
                  if want.${key} then "present" else "absent"
                }"
            ) (builtins.attrNames want)
          ) (builtins.attrNames (environments svc tests));
        sample = builtins.head disc.services;
        # The forced issuer case reads `issuerSigningKey`, which lives in `crates/accounts`. A
        # product generated without that crate (`cli new` keeps none) has no issuer to wire, and
        # forcing the key there failed its whole `ci-pure` at evaluation (RT-97). The template
        # always has the crate, so it keeps the case; a product regains it with
        # `add-auth-accounts`. Keyed on the directory, not the key file, so a key that moves
        # inside the crate still fails loudly rather than skipping the case.
        hasAccountsCrate = lib.pathExists (src + "/crates/accounts");
        forced =
          failures sample (testsFor sample true true false) (expected true true false)
          ++ failures sample (testsFor sample true false false) (expected true false false)
          ++ lib.optionals hasAccountsCrate (
            failures sample (testsFor sample false false true) (expected false false true)
            # An issuer that serves its own sign-in pages: the issuer's three and the cookie key.
            ++ failures sample (testsFor sample false true true) (expected false true true)
          );
        wired = lib.concatMap (
          svc:
          let
            manifest = builtins.fromTOML (builtins.readFile (src + "/${svc.dir}/Cargo.toml"));
            # Either web login: an OIDC BFF, or an issuer's own pages (`add-auth-accounts --web`).
            web =
              lib.elem "bff" (manifest.dependencies.oidc.features or [ ])
              || lib.elem "web" (manifest.dependencies.accounts.features or [ ]);
            # An issuer has `[auth]` too; it is told apart by the crate it links, read here
            # from the manifest rather than from discovery's `hasIssuer`.
            issuer = (manifest.dependencies or { }) ? accounts;
          in
          failures svc (services.${svc.name}.vmTests) (expected ((svc.settings ? auth) && !issuer) web issuer)
        ) disc.services;
        problems = forced ++ wired;
      in
      pkgs.runCommand "auth-issuer-vm-environment" { } ''
        ${
          if problems == [ ] then
            ""
          else
            ''
              echo "the VM tests do not give services exactly their required auth environment:" >&2
              ${lib.concatMapStringsSep "\n" (p: "echo ${lib.escapeShellArg ("  " + p)} >&2") problems}
              exit 1
            ''
        }
        echo "VM auth environments: issuer for OIDC auth; public URL and test cookie key only for web login; public URL, test signing key file and APP_PROFILE only for an issuer" > $out
      '';

  # --- installable packages (RT-84) --------------------------------------------
  #
  # What a product installs: one release package per binary a person runs. These are the TUI and
  # desktop shells (every `kind = "shell"` that builds for the host, so not the wasm web shell), a
  # CLI app (`kind = "app"` for the host, so not a web app), and every binary under `services/`
  # (services and workers). They are flake `packages` and `apps` and an overlay (flake.nix), and
  # devenv `outputs`. They are not ci-pure stages: the release job is RT-63, and until then nothing
  # per push pays for a release build (see `releaseDeps`).
  #
  # Two things the CI stages get right for CI are wrong for an installed binary (auspex gap 25):
  #   - `hostArgs` carry `CARGO_PROFILE = ""`, a debug build. These are `release`.
  #   - `srcSet` carries docs, CI, skills and the nix files, so a docs commit moved every package
  #     built from it, and a product redeployed for a README edit. These build from
  #     `installSrc`: what cargo reads, and nothing else.

  # What cargo reads to build a member: the workspace manifest, the lock, the cargo config, every
  # member's cargo sources, and every member's `src/` whole, for what a crate embeds
  # (`include_bytes!` of a PEM, the i18n data). Tests, fixtures, Justfiles, docs and the pipeline
  # itself are not, and a commit touching only those leaves these packages where they were.
  #
  # The rule that follows for a crate: data it reads AT BUILD TIME must live under its `src/` or
  # be `.toml`. A `migrations/` directory for `sqlx::migrate!`, an `assets/` or askama
  # `templates/` directory beside `src/` is not here, and since these packages are not built per
  # push (below), it would fail at install time, not in CI. Nothing in the template does that
  # today (`crates/i18n` reads `locales/*.toml`); a crate that starts to adds its directory here.
  installSrc = lib.fileset.toSource {
    root = src;
    fileset = lib.fileset.difference (lib.fileset.unions (
      [
        (maybe "/Cargo.toml")
        (maybe "/Cargo.lock")
        (maybe "/.cargo/config.toml")
      ]
      ++ map craneLib.fileset.commonCargoSources crateDirs
      ++ map maybe (map (m: "/" + m.dir + "/src") disc.members)
    )) (lib.fileset.unions ([ buildJunk ] ++ map (m: maybe "/${m.dir}/tests") disc.members));
  };

  # The crate's own version for the package's name (`nix profile list` shows it), read from its
  # manifest; `version.workspace = true` reads the workspace's, and neither falls back to
  # `depsVersion`.
  crateVersion =
    dir:
    let
      declared =
        (builtins.fromTOML (builtins.readFile (r + "/${dir}/Cargo.toml"))).package.version or null;
    in
    if builtins.isString declared then
      declared
    else
      disc.rootManifest.workspace.package.version or depsVersion;

  # The crates, with the attribute each is exposed under. A shell or app by its crate name
  # (`nix run .#ledger-tui`). A service's crate usually has the service's own name, and `<service>`
  # is already taken by the package the NixOS module, the image and the VM tests run (debug, over
  # L1: RT-94), so its release twin is `<service>-release`.
  installableMembers = filter (m: (m.kind == "shell" || m.kind == "app") && m.host) disc.members;
  installableSpecs =
    map (m: {
      attr = m.name;
      crate = m.name;
      dir = m.dir;
      desktop = lib.hasSuffix "/shells/desktop" m.dir;
    }) installableMembers
    ++ map (s: {
      attr = "${s.name}-release";
      crate = s.pname;
      dir = s.dir;
      desktop = false;
    }) disc.services;

  # The release arguments: the CI stages' (`hostArgs`: the fixed vendor path, the native inputs),
  # with the release profile and the narrow source.
  releaseArgs = hostArgs // {
    src = installSrc;
    CARGO_PROFILE = "release";
  };

  # The release dependency layer. The debug layers cannot serve a release build (every unit is
  # keyed by its profile), and without a layer of its own each package compiled every third-party
  # crate it links on every source commit. One `build --release -p <crate>` per package, never
  # `-p a -p b`, for the reason `soloPasses` gives: each package selects one crate, and features
  # resolve per selection. It is keyed by the manifests and the lock (`mkDummySrc`), so it is
  # rebuilt when a dependency changes, and cold, not chained on L0. A release pass in L0/L1 was
  # the alternative: it would make every product share the snapshot's release units, but every
  # ci-pure stage unpacks L1, and it would unpack the release units too, on every commit, for
  # packages no stage builds. Decided in RT-84; RT-63's release job can revisit it once it knows
  # how often it builds.
  #
  # `vendor-directories`, as L1 writes it, so `registryGuard` can check the packages over it.
  releaseDeps =
    if installableSpecs == [ ] then
      null
    else
      craneLib.buildDepsOnly (
        releaseArgs
        // {
          pname = "${pname}-release";
          doCheck = false;
          buildPhaseCargoCommand = concatMapStringsSep "\n" (
            spec: "cargoWithProfile build --locked -p ${spec.crate}"
          ) installableSpecs;
          postInstall = ''
            grep -E '^directory = ' "$CARGO_HOME/config.toml" | sort -u > "$out/vendor-directories"
            test -s "$out/vendor-directories"
          '';
        }
      );

  # What GPUI dlopens at run time (Vulkan, Wayland, the X11 and GL libraries): the dev shell puts
  # them on LD_LIBRARY_PATH (nix/desktop.nix), and an installed binary has no such variable, so the
  # desktop package carries them in its RUNPATH instead.
  desktopRuntimeLibraries = lib.makeLibraryPath (guiInputs disc);

  installable =
    spec:
    let
      overrides = releaseOverrides.${spec.crate} or { };
      bin = overrides.bin or spec.crate;
      installedName = overrides.installedName or spec.crate;
    in
    craneLib.buildPackage (
      releaseArgs
      // (overrides.runtimeEnv or { })
      // {
        pname = installedName;
        version = crateVersion spec.dir;
        cargoArtifacts = releaseDeps;
        cargoExtraArgs = "--locked -p ${spec.crate}" + optionalString (overrides ? bin) " --bin ${bin}";
        doCheck = false;
        # The program and nothing else. crane installs every library artifact its build log names,
        # and a Crux core declares `staticlib`/`cdylib` crate types for the mobile shells, which cargo
        # builds for any crate that depends on it: every package shipped `lib/lib<app>_core.{a,so,
        # rmeta}`, about 21 MB beside a 2 MB TUI binary, linked into a profile's or a system's `lib/`
        # by `nix profile install` or the overlay (RT-84 review, finding 1). The binary is asserted,
        # because `meta.mainProgram` names it.
        postInstall = ''
          if [ -d "$out/lib" ]; then
            rm -r "$out/lib"
          fi
          ${optionalString (bin != installedName) ''
            mv "$out/bin/${bin}" "$out/bin/${installedName}"
          ''}
          test -x "$out/bin/${installedName}"
        '';
        # The layer is the whole point of the package being cheap; a package that recompiles the
        # third-party crates fails here, as the guarded CI stages do (RT-95).
        postBuild = registryGuard {
          what = "release package ${spec.attr}";
          log = "$cargoBuildLog";
        };
        # As `servicePackage`: crane's rewrite only when the stripped output still names a vendored
        # store path. The RUNPATH goes in here, after the fixup, because the fixup's `--shrink-rpath`
        # drops every directory no DT_NEEDED entry uses, and GPUI dlopens these rather than linking them.
        doNotRemoveReferencesToVendorDir = true;
        postFixup =
          optionalString (spec.desktop && pkgs.stdenv.hostPlatform.isLinux) ''
            patchelf --add-rpath ${desktopRuntimeLibraries} "$out/bin/${installedName}"
          ''
          + vendorRewriteAfterFixup;
        meta.mainProgram = installedName;
      }
    );

  installables = listToAttrs (
    map (spec: {
      name = spec.attr;
      value = installable spec;
    }) installableSpecs
  );
  # The wasm closure gets the fixed vendor path but not the two-layer split ([ADR 0025](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0025-dependency-artifacts-are-a-frozen-layer-and-a-delta-layer.md)).
  wasmArtifacts =
    if disc.wasmCrates == [ ] then
      null
    else
      craneLib.buildDepsOnly (
        layerArgs
        // {
          src = cargoInventory;
          cargoExtraArgs = "--locked ${wasmPkgArgs} --target wasm32-unknown-unknown";
          doCheck = false;
        }
      );

  # --- stage: enabled-ness -----------------------------------------------------

  protoToolchain = import ../proto-tools.nix { inherit pkgs inputs; };

  # A stage is enabled by default when the tree has what it needs.
  autoEnabled = {
    "ci-fmt" = true;
    "ci-clippy" = true;
    "ci-build" = true;
    "ci-test" = true;
    "ci-typos" = true;
    "ci-xtask-check" = true;
    # Off where the tools cannot be built (nix/proto-tools.nix says why): `buf generate` cannot run
    # its template without all of them.
    "ci-proto-check" = lib.pathExists (r + "/proto/buf.yaml") && protoToolchain.available;
    "ci-i18n-data" = lib.pathExists (r + "/crates/i18n");
    "ci-trunk-build" = disc.trunkCrates != [ ];
    "ci-android-generated" = disc.androidApps != [ ];
  };

  enabled =
    name:
    let
      s = stages.${name} or { };
    in
    if hasAttr "enable" s then s.enable else autoEnabled.${name} or true;

  # --- stages ------------------------------------------------------------------

  # proto: committed generated code against a fresh `buf generate`.
  ciProtoCheck =
    if !(enabled "ci-proto-check") then
      null
    else
      let
        protoTools = protoToolchain.packages;
        protoSrc = stageSource (
          lib.fileset.unions (
            map maybe [
              "/proto"
              "/crates/proto/src/gen"
            ]
          )
        );
      in
      pkgs.runCommand "ci-proto-check"
        {
          nativeBuildInputs = protoTools ++ [ pkgs.diffutils ];
        }
        ''
          # Nix sets `HOME` to /homeless-shelter in every build, so a
          # writable one has to be exported here.
          export HOME="$NIX_BUILD_TOP"
          cp -r --no-preserve=mode,ownership ${protoSrc} work
          cd work
          buf lint proto
          buf format --diff --exit-code proto
          snapshot="$(mktemp -d)"
          cp -r crates/proto/src/gen "$snapshot/rust"
          cp -r proto/gen "$snapshot/shells"
          buf generate proto --template proto/buf.gen.yaml
          diff -r "$snapshot/rust" crates/proto/src/gen
          diff -r "$snapshot/shells" proto/gen
          echo "proto: generated code matches the .proto files" > $out
        '';

  # i18n: the committed CLDR slice against a fresh icu4x-datagen run.
  ciI18nData =
    if !(enabled "ci-i18n-data") then
      null
    else
      let
        cldr = import ../cldr.nix { inherit pkgs; };
        datagen = (import ../icu4x-datagen-tool.nix { inherit pkgs; }).datagen;
        dataSrc = stageSource (
          lib.fileset.unions (
            map maybe [
              "/just/i18n.just"
              "/crates/i18n/locales"
              "/crates/i18n-data/src"
            ]
          )
        );
      in
      pkgs.runCommand "ci-i18n-data"
        {
          nativeBuildInputs = with pkgs; [
            just
            datagen
            bash
            coreutils
            findutils
            diffutils
            gnugrep
          ];
          env.ICU4X_CLDR_ROOT = cldr.root;
        }
        ''
          cp -r --no-preserve=mode,ownership ${dataSrc} work
          cd work
          just --justfile just/i18n.just check-data
          echo "i18n: the CLDR slice matches its generator" > $out
        '';

  ciFmt =
    if !(enabled "ci-fmt") then
      null
    else
      craneLib.cargoFmt (
        commonArgs
        // {
          src = stageSource (
            lib.fileset.unions (
              cargoFiles
              ++ [
                (trackedOnly (
                  lib.fileset.fileFilter (file: file.name == "rustfmt.toml" || file.name == ".rustfmt.toml") src
                ))
              ]
              ++ map (
                m: lib.fileset.intersection (memberSources m) (craneLib.fileset.rust (src + "/${m.dir}"))
              ) disc.members
            )
          );
          cargoExtraArgs = "--all";
          doInstallCargoArtifacts = false;
        }
      );

  # The web shell, built by trunk for wasm32. One derivation per trunk crate; keyed by crate
  # name so a service declaring `web-shell` can look up its bundle.
  buildTrunk =
    crate:
    let
      depth = length (splitString "/" crate.dir);
      up = concatStrings (lib.replicate depth "../");
    in
    craneLib.buildTrunkPackage (
      hostArgs
      // compileArgs {
        roots = [ crate ];
        # Trunk and its Tailwind asset hook look in the web crate, not just at Rust inputs.
        extraFiles = [
          (lib.fileset.difference (trackedOnly (maybe "/${crate.dir}")) (
            lib.fileset.unions (
              [ (memberDevFiles crate) ]
              ++ map (d: maybe "/${crate.dir}/${d}") [
                "dist"
                "Justfile"
              ]
            )
          ))
        ];
      }
      // {
        # The crate's name rather than the workspace's (`pname`), so the derivation says which
        # shell it built: `<crate>-trunk-<version>` (RT-78).
        pname = crate.name;
        cargoArtifacts = wasmArtifacts;
        wasm-bindgen-cli = pkgs.wasm-bindgen-cli_0_2_129;
        nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ pkgs.tailwindcss_4 ];
        # Nix sets `HOME` to /homeless-shelter in every build (the old `env.HOME` never reached
        # the derivation), and trunk creates its cache directory under it whenever a tool it finds on
        # PATH is not the version it requires, to download the pinned one. A writable HOME and
        # XDG_CACHE_HOME turn that into a clean, visible download attempt; `--offline` below turns
        # it into an error naming the tool; and the Trunk.toml tool pins are dropped so the
        # nixpkgs tools are used whatever version nixpkgs ships (the pins are for devenv users).
        trunkExtraBuildArgs = "--offline=true";
        preBuild = ''
          export HOME="$NIX_BUILD_TOP/home"
          export XDG_CACHE_HOME="$HOME/.cache"
          mkdir -p "$XDG_CACHE_HOME"
          cd ${crate.dir}
          if [ -f Trunk.toml ]; then
            sed -i '/^\[tools\]$/,/^\[/{/^\[tools\]$/d;/^[A-Za-z_-]* *=/d}' Trunk.toml
          fi
        '';
        postBuild = ''
          mv ./dist ${up}
          cd ${up}
        '';
      }
    );

  # Trunk derivations keyed by crate name, so a service's `webShellCrate.name` resolves to its
  # built `dist/`. The `trunkStages` list is kept for `ciTrunkBuild`'s aggregate, and is read
  # out of the same attrset: `buildTrunk` is called once per crate, not once per use.
  trunkDerivations = builtins.listToAttrs (
    map (crate: {
      name = crate.name;
      value = buildTrunk crate;
    }) disc.trunkCrates
  );
  trunkStages = map (crate: trunkDerivations.${crate.name}) disc.trunkCrates;

  # Does this service bake a real web shell, rather than the fallback bundle? The VM tests assert
  # a hashed `.wasm` only when it does, and a product with no web shell (`--drop-example`, a
  # terminal-only Crux app) has none to find.
  serviceHasWebShell =
    svc: svc.webShellCrate != null && builtins.hasAttr svc.webShellCrate.name trunkDerivations;

  ciTrunkBuild =
    if !(enabled "ci-trunk-build") then
      null
    else if disc.trunkCrates == [ ] then
      null
    else if length disc.trunkCrates == 1 then
      head trunkStages
    else
      pkgs.symlinkJoin {
        name = "ci-trunk-build";
        paths = trunkStages;
      };

  # The Android app's generated tree. Loops over every app with an Android project. The ABI
  # set is an argument — the derivation stays a pure function of it — and the workflow selects
  # which output to build: `ci-android-generated` (all four ABIs, master) or
  # `ci-android-generated-pr` (arm64 only). boltffi names ABIs via
  # `[targets.android] architectures` (boltffi_cli 0.30.1 `AndroidConfig::architectures`,
  # default arm64/armv7/x86_64/x86), which an `--overlay` merges on top of the base
  # boltffi.toml, so nothing else in that file is overridden here.
  androidAbis = {
    master = [
      "arm64"
      "armv7"
      "x86_64"
      "x86"
    ];
    pr = [ "arm64" ];
  };
  mkAndroidGenerated =
    { architectures, pnameSuffix }:
    let
      ndk = import ../android-ndk.nix { inherit pkgs lib; };
      boltffi = (import ../boltffi-tool.nix { inherit pkgs; }).cli;
      overlay = pkgs.writeText "boltffi-android-architectures.toml" ''
        [targets.android]
        architectures = [ ${lib.concatMapStringsSep ", " (a: "\"${a}\"") architectures} ]
      '';
      androidValues =
        app:
        let
          res = "/apps/${app}/platforms/android/app/src/main/res";
          dir = src + res;
          entries = if lib.pathExists dir then builtins.readDir dir else { };
          values = filter (name: entries.${name} == "directory" && lib.hasPrefix "values" name) (
            builtins.attrNames entries
          );
        in
        map (name: trackedOnly (filesWithExt "xml" "${res}/${name}")) values;
    in
    craneLib.mkCargoDerivation (
      hostArgs
      // compileArgs {
        roots = [ disc.byName.xtask ] ++ map (app: disc.byName."${app}-core") disc.androidApps;
        extraFiles = concatMap androidValues disc.androidApps;
      }
      // {
        inherit cargoArtifacts;
        inherit pnameSuffix;
        nativeBuildInputs =
          commonArgs.nativeBuildInputs
          ++ ndk.packages
          ++ [
            boltffi
            pkgs.jdk
          ];
        cargoExtraArgs = "";
        buildPhaseCargoCommand = ''
          export HOME="$NIX_BUILD_TOP"
          ${ndk.exports}
        ''
        + concatMapStringsSep "\n" (
          app:
          let
            core = "${app}-core";
            generated = "apps/${app}/platforms/android/generated";
          in
          ''
            cargo run --locked --package ${core} --bin codegen \
              --features codegen,facet_typegen -- \
              --language kotlin --output-dir "$PWD/${generated}"
            (cd apps/${app}/core && boltffi pack android --overlay ${overlay})
            cargo run --quiet --locked -p xtask -- i18n-resources ${app} android
          ''
        ) disc.androidApps;
        installPhaseCommand =
          ""
          + concatMapStringsSep "\n" (
            app:
            let
              generated = "apps/${app}/platforms/android/generated";
            in
            ''
              test -d ${generated}
              mkdir -p "$out/$(dirname ${generated})"
              cp -r ${generated} "$out/$(dirname ${generated})/generated"
            ''
          ) disc.androidApps;
        doInstallCargoArtifacts = false;
      }
    );

  ciAndroidGenerated =
    if !(enabled "ci-android-generated") then
      null
    else
      mkAndroidGenerated {
        architectures = androidAbis.master;
        pnameSuffix = "-android-generated";
      };

  ciAndroidGeneratedPr =
    if !(enabled "ci-android-generated") then
      null
    else
      mkAndroidGenerated {
        architectures = androidAbis.pr;
        pnameSuffix = "-android-generated-pr";
      };

  ciXtaskCheck =
    if !(enabled "ci-xtask-check") then
      null
    else
      craneLib.mkCargoDerivation (
        hostArgs
        // {
          inherit cargoArtifacts;
          pnameSuffix = "-xtask-check";
          # `cargo xtask` is `run --quiet -p xtask`, so it would recompile in silence. The visible
          # build first selects the same crate, guards it, and leaves `run` nothing to compile.
          buildPhaseCargoCommand = ''
            cargo build --locked -p xtask --message-format json-render-diagnostics \
              > "$NIX_BUILD_TOP/xtask-build.json"
            ${registryGuard {
              what = "ci-xtask-check: -p xtask";
              log = "$NIX_BUILD_TOP/xtask-build.json";
            }}
            cargo xtask check
          '';
          installPhaseCommand = ''echo "xtask check passed" > $out'';
          doInstallCargoArtifacts = false;
        }
      );

  ciClippy =
    if !(enabled "ci-clippy") then
      null
    else
      craneLib.mkCargoDerivation (
        hostArgs
        // compileArgs {
          roots = filter (m: m.host || m.wasm) disc.members;
          allTargets = true;
          extraFiles = [ (maybe "/clippy.toml") ];
        }
        // {
          inherit cargoArtifacts;
          buildPhaseCargoCommand = ''
            ${optionalString (wasmArtifacts != null) ''
              mkdir -p "''${CARGO_TARGET_DIR:-target}"
              zstd -d ${wasmArtifacts}/target.tar.zst --stdout \
                | tar -x --skip-old-files -C "''${CARGO_TARGET_DIR:-target}"
              test -d "''${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown"
            ''}
            cargo clippy --locked --workspace ${hostExcludedArgs} --all-targets -- --no-deps -D warnings
            ${nativeOffClippy}
            ${optionalString (disc.wasmCrates != [ ]) ''
              cargo clippy --locked ${wasmPkgArgs} --target wasm32-unknown-unknown -- --no-deps -D warnings
            ''}
          '';
          installPhaseCommand = ''echo "clippy passed" > $out'';
          doInstallCargoArtifacts = false;
        }
      );

  ciBuild =
    if !(enabled "ci-build") then
      null
    else
      craneLib.mkCargoDerivation (
        hostArgs
        // compileArgs { roots = filter (m: m.host) disc.members; }
        // {
          inherit cargoArtifacts;
          buildPhaseCargoCommand = "cargo build --locked --workspace${
            optionalString (disc.hostExcluded != [ ]) " ${hostExcludedArgs}"
          }";
          # The head of the build→test chain: install the workspace's own units (as a delta over
          # depsL1 on Linux; a full archive on Darwin) so nextest reuses them instead of recompiling
          # them from depsL1's dummy sources.
          doInstallCargoArtifacts = true;
        }
      );

  ciTest =
    if !(enabled "ci-test") then
      null
    else
      craneLib.cargoNextest (
        hostArgs
        // {
          src =
            if
              lib.pathExists (src + "/.config/nextest.toml")
              && !lib.pathExists (testSrc + "/.config/nextest.toml")
            then
              throw "ci-test: testSrc omits the checkout's .config/nextest.toml"
            else
              testSrc;
          # `advisory_pr::tests::the_refresh_runs_in_the_template_and_in_no_product`
          # tests whether the snapshot directory exists, not its contents. Filesets
          # cannot carry an empty directory: preserve just this fact, including absence
          # in products, without making nextest depend on snapshot file contents.
          postUnpack = optionalString (lib.pathIsDirectory (src + archetypesSnapshotPath)) ''
            mkdir -p "$sourceRoot${archetypesSnapshotPath}"
          '';
          # Chained after ciBuild: reuse the workspace's lib/bin units, so nextest only compiles
          # the test harnesses. Falls back to depsL1 when the build stage is disabled.
          cargoArtifacts = if ciBuild != null then ciBuild else cargoArtifacts;
          # The shell expands this in the build, where `nproc` counts the CPUs it may use.
          cargoNextestExtraArgs =
            "--no-tests=warn"
            +
              optionalString (minTestThreads != null)
                " --test-threads $(n=$(nproc); echo $((n > ${toString minTestThreads} ? n : ${toString minTestThreads})))";
          nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ pkgs.cargo-deny ];
          # `git`, for the one test whose SUBJECT is git: `tools/cli` asks `git rev-parse
          # --is-inside-work-tree` whether a directory is inside a checkout, and that answer is
          # what decides how `nix flake lock` is told about a product's flake. The only test that
          # proves it runs the real binary against a real repository, because a stub of git would
          # only prove the stub. Without this the test passes in the dev shell, where git is on
          # PATH, and dies in the sandbox with `Os { code: 2, kind: NotFound }` — exactly the
          # false green it exists to prevent.
          #
          # `nativeCheckInputs` rather than `nativeBuildInputs`: it is a test-time tool, stdenv
          # adds it only when `doCheck` runs, and nothing in the build itself spawns git. One other
          # test runs it for the same reason: xtask's `advisory_pr` tells a shallow clone from a
          # full one by asking git, against a real `git clone --depth 1` (RT-122). The rest
          # (`repo::tests`, the rename tests) write `.git` FILES as fixtures and never execute git.
          # A stage that runs nextest in its BUILD phase needs git in `nativeBuildInputs` instead:
          # `ci-archetypes` (nix/ci.nix) runs a product's workspace nextest, xtask included.
          nativeCheckInputs = [ pkgs.git ] ++ testInputs;
          env = lib.optionalAttrs (disc.services != [ ]) {
            APP_CONFIG_DIR = (builtins.head disc.services).dir + "/config";
          };
          doInstallCargoArtifacts = false;
        }
      );

  ciTypos =
    if !(enabled "ci-typos") then
      null
    else
      pkgs.runCommand "ci-typos"
        {
          nativeBuildInputs = [ pkgs.typos ];
        }
        ''
          cd ${srcSet}
          typos --config typos.toml
          echo "typos passed" > $out
        '';

  # TOML formatting, against the tree's `taplo.toml` (RT-88): the same shape as typos.
  ciTaplo =
    if !(enabled "ci-taplo") then
      null
    else
      pkgs.runCommand "ci-taplo"
        {
          nativeBuildInputs = [ pkgs.taplo ];
        }
        ''
          export HOME="$TMPDIR"
          cd ${srcSet}
          taplo fmt --check
          echo "taplo passed" > $out
        '';

  ciNixfmt =
    if !(enabled "ci-nixfmt") then
      null
    else
      pkgs.runCommand "ci-nixfmt"
        {
          nativeBuildInputs = [ pkgs.nixfmt ];
        }
        ''
          cd ${
            stageSource (
              lib.fileset.unions (
                map maybe [
                  "/flake.nix"
                  "/devenv.nix"
                  "/just/nixfmt.sh"
                ]
                ++ [
                  (lib.fileset.difference (filesWithExt "nix" "/nix") (maybe "/nix/deps-base"))
                ]
              )
            )
          }
          bash just/nixfmt.sh --check
          echo "nixfmt passed" > $out
        '';

  # Template-only Linux harness: exercise the installed hook with tiny artifact trees,
  # without building a toolchain or any of the real dependency layers.
  cargoLinkInheritHarness = "/tools/cli/check-cargo-link-inherit.sh";
  ciCargoLinkInherit =
    if
      !(enabled "ci-cargo-link-inherit")
      || !pkgs.stdenv.hostPlatform.isLinux
      || !lib.pathExists (src + cargoLinkInheritHarness)
    then
      null
    else
      pkgs.runCommand "ci-cargo-link-inherit" { nativeBuildInputs = [ pkgs.zstd ]; } ''
        env -i PATH="$PATH" TMPDIR="$TMPDIR" NIX_BUILD_CORES=1 \
          bash ${stageSource (maybe cargoLinkInheritHarness)}${cargoLinkInheritHarness} \
            ${cargoLinkInherit}/nix-support/setup-hook \
            ${inputs.crane}/lib/setupHooks
        echo "Cargo artifact inheritance checks passed" > "$out"
      '';

  # --- extra stages ------------------------------------------------------------

  extraStageDrvs = mapAttrs (
    name: spec:
    let
      fn = if lib.isFunction spec then spec else spec.drv;
      pure = if lib.isFunction spec then true else (spec.pure or true);
      group =
        let
          g = if lib.isFunction spec then "check" else (spec.group or "check");
        in
        lib.throwIfNot (builtins.elem g [
          "check"
          "test"
        ]) "mkPipeline: extraStages.${name}: group must be \"check\" or \"test\", got \"${g}\"" g;
    in
    {
      drv = fn {
        inherit
          hostArgs
          layerArgs
          depsL0
          depsL1
          wasmArtifacts
          commonArgs
          src
          srcSet
          srcFileset
          discovery
          ;
        inherit registryGuard;
        inherit
          pkgs
          craneLib
          installables
          packages
          ;
      };
      inherit pure group;
    }
  ) extraStages;

  # --- the aggregates ----------------------------------------------------------

  pureCheckStages = [
    (optionalAttrs (enabled "ci-fmt") { "ci-fmt" = ciFmt; })
    (optionalAttrs (enabled "ci-clippy") { "ci-clippy" = ciClippy; })
    (optionalAttrs (enabled "ci-typos") { "ci-typos" = ciTypos; })
    (optionalAttrs (enabled "ci-taplo") { "ci-taplo" = ciTaplo; })
    (optionalAttrs (enabled "ci-nixfmt") { "ci-nixfmt" = ciNixfmt; })
    (optionalAttrs (ciCargoLinkInherit != null) { "ci-cargo-link-inherit" = ciCargoLinkInherit; })
    (optionalAttrs (enabled "ci-xtask-check") { "ci-xtask-check" = ciXtaskCheck; })
    (optionalAttrs (enabled "ci-proto-check") { "ci-proto-check" = ciProtoCheck; })
    (optionalAttrs (enabled "ci-i18n-data") { "ci-i18n-data" = ciI18nData; })
    (optionalAttrs (enabled "ci-trunk-build") { "ci-trunk-build" = ciTrunkBuild; })
  ];

  pureTestStages = [
    (optionalAttrs (enabled "ci-build") { "ci-build" = ciBuild; })
    (optionalAttrs (enabled "ci-test") { "ci-test" = ciTest; })
  ];

  pureCheckExtra = mapAttrs' (name: e: lib.nameValuePair name e.drv) (
    lib.filterAttrs (_: e: e.pure && e.group != "test") extraStageDrvs
  );

  pureTestExtra = mapAttrs' (name: e: lib.nameValuePair name e.drv) (
    lib.filterAttrs (_: e: e.pure && e.group == "test") extraStageDrvs
  );

  # Non-pure stages are not part of the pure aggregates, but are still exposed as
  # buildable derivations under `outputs.<name>` (same shape as pureCheckExtra) so a workflow can
  # `devenv build outputs.<name>` them as their own job (`ci-archetypes`).
  nonPureExtra = mapAttrs' (name: e: lib.nameValuePair name e.drv) (
    lib.filterAttrs (_: e: !e.pure) extraStageDrvs
  );

  pureCheckSet =
    lib.foldl' (a: b: a // b) { } (
      pureCheckStages
      ++ [
        pureCheckExtra
        servicePackages
      ]
    )
    // optionalAttrs (twoProductsCheck != null) { "two-products-one-system" = twoProductsCheck; }
    // optionalAttrs (authIssuerCheck != null) { "auth-issuer-vm-environment" = authIssuerCheck; };

  pureTestSet = lib.foldl' (a: b: a // b) { } (pureTestStages ++ [ pureTestExtra ]);

  pureSet = pureCheckSet // pureTestSet;

  mkAggregate =
    name: label: stageSet:
    let
      names = builtins.attrNames stageSet;
      echo = n: "echo \"  ✓ ${n}: ${stageSet.${n}}\"";
    in
    pkgs.runCommand name { } (
      "echo \"${name}: ${label}\"\n" + concatMapStringsSep "\n" echo names + "\necho \"${name}\" > $out\n"
    );

  # `ci-pure-check` and `ci-pure-test` — the two halves of the pure derivations, built in
  # parallel by sibling workflow jobs on separate slots (RT-159). `ci-pure-test` owns the
  # `ci-build` → `ci-test` chain (the long pole); `ci-pure-check` owns linting, formatting,
  # contract checks, xtask/cli checks, trunk builds and service packages/validation, which
  # balances wall time and keeps `wasmArtifacts` and the proto/CLDR/web tools out of
  # `ci-pure-test`'s substitution closure. Each stage stays its own derivation in the store,
  # so RT-151 per-stage cache keys are untouched.
  ciPureCheck = mkAggregate "ci-pure-check" "all pure check stages passed" pureCheckSet;
  ciPureTest = mkAggregate "ci-pure-test" "all pure test stages passed" pureTestSet;

  # `ci-pure` — union aggregate over `ci-pure-check` and `ci-pure-test`, kept for local builds
  # (`devenv build outputs.ci-pure`) and products that have not yet migrated their workflow.
  ciPure = pkgs.runCommand "ci-pure" { } ''
    echo "ci-pure: all pure stages passed"
    echo "  ✓ ci-pure-check: ${ciPureCheck}"
    echo "  ✓ ci-pure-test: ${ciPureTest}"
    echo "ci-pure" > $out
  '';

  # `ci-deps` warms depsL0 and depsL1 on trusted pushes so ci-pure-check, ci-pure-test,
  # ci-vm and ci-android can substitute them. PRs cannot upload and each consumer rebuilt L1
  # anyway (HOM-69, run 707), so the workflow skips the warm-up on PRs. Copy the count rather
  # than relying on build logs, which are absent on a cache hit.
  ciDeps = pkgs.runCommand "ci-deps" { } ''
    echo "ci-deps: shared dependency layers built"
    echo "  ✓ layer: ${depsL0}"
    echo "  ✓ layer: ${depsL1}"
    mkdir -p "$out"
    cp "${depsL1}/compiled-registry-crates" "$out/"
  '';

  # `ci-vm` — the NixOS VM tests as their own aggregate, built by the ci-vm workflow job on
  # `nix-kvm` runners. Each service's `<name>-module-vm`/`<name>-image-vm` is still its own
  # derivation (so each is cached/substituted individually); the aggregate references each as an
  # input, exactly as ciPureCheck/ciPureTest do, and succeeds with an empty body when the tree
  # has no VM tests (no services, or a non-Linux evaluation).
  ciVm = mkAggregate "ci-vm" "all VM tests passed" serviceVmTests;

  # The installable packages (RT-84) beside the CI outputs. A crate named like a stage or a
  # service's outputs would silently replace one or the other, so a clash is an error that names it.
  packages =
    let
      clashes = builtins.attrNames (builtins.intersectAttrs installables ciPackages);
    in
    if clashes != [ ] then
      throw "mkPipeline: the installable package(s) ${concatStringsSep ", " clashes} have the name of a CI output; rename the crate"
    else
      installables // ciPackages;

  ciPackages =
    pureSet
    // serviceVmTests
    // {
      "ci-pure-check" = ciPureCheck;
      "ci-pure-test" = ciPureTest;
      "ci-pure" = ciPure;
      # Not a stage: exposed so `check-template` can assert a generated product's bottom layer is
      # the template's derivation (RT-76) — `devenv eval outputs.deps-l0.drvPath` in both trees.
      "deps-l0" = depsL0;
      "deps-l1" = depsL1;
      # The shared dependency layers as one aggregate, for the first ci-deps workflow job.
      "ci-deps" = ciDeps;
      # The NixOS VM tests as one aggregate, for the ci-vm workflow job (nix-kvm).
      "ci-vm" = ciVm;
      "ci-android-generated" = ciAndroidGenerated;
      # The PR variant: arm64 only. Built by the workflow on pull requests; master builds
      # `ci-android-generated` (all four ABIs).
      "ci-android-generated-pr" = ciAndroidGeneratedPr;
    }
    // nonPureExtra;

in
{
  inherit
    packages
    discovery
    services
    serviceModule
    ;
  # The product's name (`[publish].project`), which the flake's overlay namespaces its packages by.
  product = productName;
  # The installable release packages alone (also in `packages`), for the flake's `apps` and overlay.
  inherit installables;
  # The internals, for `extraStages` authors and for the delivery outputs to build on.
  inherit
    commonArgs
    hostArgs
    depsL0
    depsL1
    cargoArtifacts
    wasmArtifacts
    srcSet
    srcFileset
    ;
  inherit depsHasGitSource;
}
