# The template as a flake: the consumption path for products.
#
# Products take this repository as a devenv input with `flake = true` and get both the
# pipeline library (`lib.mkPipeline`, `lib.mkToolchain`, `lib.discover`) and — from PR 2 —
# the CLI package. Every entry in `lib` is a function the product calls with its OWN pkgs/
# rust-overlay/craneLib, so a product's dev shell and CI always use the product's pins; the
# library never reads a lock of its own.
#
# The `packages` output here is a PROOF — it builds a pipeline stage from a plain flake with
# no devenv involved, using this flake's own inputs (flake.lock) as "whatever pkgs it is
# given". The template's real CI does not go through this flake: the forge workflows run
# `devenv build`, and devenv shell + devenv build resolve to the same toolchain store path
# via nix/toolchain.nix.
{
  description = "rust-app-template";

  inputs = {
    # The template this product was instantiated from, at the revision it was
    # created at. `nix flake lock --update-input template` writes the node, and
    # `nix/template-pin.nix` reads that node's revision back out for `just add`.
    template.url = "git+https://forge.ugalabugala.org/manjo/rust-app-template?rev=dac18c56345f47c0413a8784080100323e63c289";
    # The template's own inputs are this product's, so pinning the origin adds one
    # node rather than a second nixpkgs, crane, rust-overlay and connectrpc.
    template.inputs.nixpkgs.follows = "nixpkgs";
    template.inputs.crane.follows = "crane";
    template.inputs.rust-overlay.follows = "rust-overlay";
    template.inputs.connectrpc.follows = "connectrpc";
    nixpkgs.url = "github:cachix/devenv-nixpkgs/rolling";
    crane.url = "github:ipetkov/crane";
    rust-overlay.url = "github:oxalica/rust-overlay";
    rust-overlay.inputs.nixpkgs.follows = "nixpkgs";
    connectrpc.url = "github:apetrovic6/connectrpc-rust-flake";
    connectrpc.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      # devenv's in-process product checks only need the release exports.
      template ? null,
      nixpkgs,
      crane,
      rust-overlay,
      connectrpc,
      ...
    }:
    let
      # No `x86_64-darwin`: nixpkgs 26.11 dropped it, so every derivation evaluated there failed
      # ("Nixpkgs 26.11 has dropped support for x86_64-darwin"), and `nix flake show
      # --all-systems` with it (RT-85).
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);

      # The library, system-independent (a function the product calls with its own pkgs).
      mkPipeline = import ./nix/pipeline/pipeline.nix { lib = nixpkgs.lib; };
      mkToolchain = import ./nix/pipeline/toolchain.nix nixpkgs.lib;
      discover = import ./nix/pipeline/discovery.nix { lib = nixpkgs.lib; };
      versions = builtins.fromTOML (builtins.readFile ./versions.toml);

      # One evaluation per system, shared by `packages`, `checks` and `nixosModules`: the same
      # pipeline work, and evaluating it twice would give two derivations with one name.
      results = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          discovery = discover ./.;
          toolchain = mkToolchain {
            inherit pkgs rust-overlay;
            channel = versions.rust.channel;
            version = "latest";
            targets = discovery.rustTargets;
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain (_: toolchain);
          result = mkPipeline (
            {
              src = ./.;
              inherit pkgs craneLib;
              inputs = { inherit connectrpc crane; };
              depsBase = ./nix/deps-base;
              depsToolchain = mkToolchain {
                inherit pkgs rust-overlay;
                channel = versions.rust.channel;
                version = "latest";
                targets = [ ];
              };
              extraStages = import ./nix/auspex/stages.nix { exports = self; };
            }
            // import ./nix/auspex/platform-args.nix {
              inherit pkgs system;
              lib = nixpkgs.lib;
            }
          );
        in
        result
      );

      # What a deployment does, done the way a deployment does it: a plain `nixosSystem` that
      # imports `self.nixosModules.<svc>` from the flake OUTPUT. The VM tests import the module
      # straight from the pipeline and never touch this output, which is how a wrapper whose
      # `imports` read `pkgs` (an infinite recursion in every real system) shipped unnoticed.
      # A second product's module rides along, so "two products on one host" is proved through
      # the same consumer path. Evaluating the system is the test; nothing is built.
      consumerCheck =
        system: name: svc:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          lib = nixpkgs.lib;
          product = svc.product;
          other = "second-product";
          discovered = lib.findFirst (s: s.name == name) null (discover ./.).services;
          os = pkgs.nixos [
            self.nixosModules.${name}
            (results.${system}.serviceModule other discovered svc.package)
            {
              system.stateVersion = lib.trivial.release;
              services.${product}.${name} = {
                enable = true;
                dynamicUser = false;
              };
              services.${other}.${name} = {
                enable = true;
                dynamicUser = false;
              };
            }
          ];
          # A deployment that overrides `package`: the binary AND the web assets must follow it.
          # The module is the first system's, so anything it closed over instead of reading from
          # `cfg.package` would keep pointing at the template's build.
          swapped = pkgs.runCommand "swapped-${name}" { } ''
            mkdir -p $out/bin $out/share/${name}/web
            touch $out/bin/${discovered.pname} $out/share/${name}/web/index.html
          '';
          osSwapped = pkgs.nixos [
            self.nixosModules.${name}
            {
              system.stateVersion = lib.trivial.release;
              services.${product}.${name} = {
                enable = true;
                dynamicUser = false;
                package = swapped;
              };
            }
          ];
          swappedUnit = osSwapped.config.systemd.services."${product}-${name}";
          hasWeb = discovered.spa != null;
          unit = os.config.systemd.services."${product}-${name}";
          otherUnit = os.config.systemd.services."${other}-${name}";
          expect = ok: message: if ok then "" else "fail ${lib.escapeShellArg message}";
        in
        pkgs.runCommand "${name}-nixos-module" { } ''
          fail() { echo "nixosModules.${name} consumed by a plain nixosSystem: $*" >&2; exit 1; }
          ${expect (lib.hasPrefix "${svc.package}/bin/" unit.serviceConfig.ExecStart) "ExecStart is ${unit.serviceConfig.ExecStart}, not the template's package ${svc.package}"}
          ${expect (
            unit.serviceConfig.User == "${product}-${name}"
          ) "User is ${toString unit.serviceConfig.User}, not ${product}-${name}"}
          ${expect (
            otherUnit.serviceConfig.User == "${other}-${name}"
          ) "the second product's User is ${toString otherUnit.serviceConfig.User}"}
          ${expect (lib.hasPrefix "${swapped}/bin/" swappedUnit.serviceConfig.ExecStart) "with package overridden, ExecStart is ${swappedUnit.serviceConfig.ExecStart}, not under ${swapped}"}
          ${lib.optionalString hasWeb (
            expect (unit.environment.APP__WEB__DIR == "${svc.package}/share/${name}/web")
              "the web dir is ${unit.environment.APP__WEB__DIR}, not the package's ${svc.package}/share/${name}/web"
          )}
          ${lib.optionalString hasWeb (
            expect (swappedUnit.environment.APP__WEB__DIR == "${swapped}/share/${name}/web")
              "with package overridden, the web dir is ${swappedUnit.environment.APP__WEB__DIR} — it did not follow the package (${swapped})"
          )}
          echo "ok" > $out
        '';

    in
    {
      lib = {
        inherit mkPipeline mkToolchain discover;
        inherit (import ./nix/auspex/revision.nix) mkConfigurationRevisionModule;
      };

      packages = forAllSystems (
        system:
        let
          result = results.${system};
        in
        nixpkgs.lib.filterAttrs (
          name: value: !nixpkgs.lib.hasPrefix "ci-android-generated" name || value != null
        ) result.packages
        // {
          inherit (template.packages.${system}) cli;
          default = result.packages.auspex;
        }
      );

      formatter = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        pkgs.writeShellApplication {
          name = "format-nix";
          runtimeInputs = [
            pkgs.findutils
            pkgs.nixfmt
          ];
          text = builtins.readFile ./just/nixfmt.sh;
        }
      );

      # The service checks: `<svc>-module-vm` and `<svc>-image-vm`, one pair per discovered
      # service, derived from the service's package and image. They are in `packages` too, so
      # ci-pure builds them; `checks` is what a person or `nix flake check` asks for.
      #
      # Known gap (RT-85 review, finding 2): the VM tests are taken for every system, and on
      # aarch64-darwin they import a darwin build of the patched nixpkgs at evaluation, so
      # `nix flake show --all-systems` stops on an import from derivation unless it is allowed
      # (`--option allow-import-from-derivation true`), and then needs that darwin-built source in
      # a cache. A darwin host cannot run them without a Linux builder anyway; taking them on
      # `-linux` systems only, as `<svc>-nixos-module` below already is, is the fix.
      checks = forAllSystems (
        system:
        nixpkgs.lib.concatMapAttrs (
          name: svc:
          nixpkgs.lib.mapAttrs' (kind: drv: nixpkgs.lib.nameValuePair "${name}-${kind}-vm" drv) (
            svc.vmTests or { }
          )
        ) results.${system}.services
        // nixpkgs.lib.optionalAttrs (nixpkgs.lib.hasSuffix "-linux" system) (
          nixpkgs.lib.concatMapAttrs (name: svc: {
            "${name}-nixos-module" = consumerCheck system name svc;
          }) results.${system}.services
        )
        // import ./nix/auspex/checks.nix {
          pkgs = nixpkgs.legacyPackages.${system};
          exports = self;
          package = self.packages.${system}.auspex;
        }
      );

      # The NixOS modules, one per discovered service. A module is system-independent, but the
      # package it defaults to is not, so each wrapper imports the variant built for the
      # consumer's system — which is why a product's `services.<product>.<svc>` options resolve to
      # that product's own pins rather than the template's. The attribute name stays the service's
      # (`nixosModules.api`), because it is already scoped by being an input of THIS flake; what
      # the module creates on the host is scoped by the product (see nix/pipeline/module.nix).
      nixosModules =
        nixpkgs.lib.mapAttrs
          (
            name: _:
            { lib, pkgs, ... }:
            let
              # The module's text does not depend on the system, so what it IMPORTS must not
              # either: `imports` is resolved before `pkgs` exists, and an import that reads
              # `pkgs.stdenv.hostPlatform.system` is an infinite recursion in any real
              # nixosSystem ("while evaluating the module argument `pkgs'"). The first system's
              # module therefore stands for all of them, and only the package it defaults to —
              # read lazily, from `config`, where `pkgs` is available — follows the consumer.
              generic = results.${builtins.head systems}.services.${name};
              ours = results.${pkgs.stdenv.hostPlatform.system}.services.${name};
            in
            {
              imports = [ generic.module ];
              config.services.${generic.product}.${name}.package = lib.mkDefault ours.package;
            }
          )
          (
            nixpkgs.lib.listToAttrs (
              map (service: nixpkgs.lib.nameValuePair service.name service) (discover ./.).services
            )
          )
        // {
          configurationRevision = (import ./nix/auspex/revision.nix).module;
        };

      darwinModules.configurationRevision = (import ./nix/auspex/revision.nix).module;
      homeManagerModules.auspex = import ./nix/auspex/home-manager.nix { inherit (self) packages; };

      # `nix run <repo>#new -- <name> [flags]`, the `add` half for `just add`, and `#update` for
      # `just update`.
      apps = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          # One app per installable release package (RT-84), so `nix run .#<shell>` runs the release
          # build. `nix run` would find the package's `mainProgram` without these; the entries make
          # `nix flake show` list what a product runs.
          asApp = drv: {
            type = "app";
            program = pkgs.lib.getExe drv;
          };
          installableApps = nixpkgs.lib.mapAttrs (_: asApp) results.${system}.installables // {
            auspex = asApp self.packages.${system}.auspex;
            default = asApp self.packages.${system}.default;
          };
          # The product deliberately has no CLI source or archetype skeletons.
          templateApps = builtins.intersectAttrs {
            add = null;
            add-client = null;
            add-shell = null;
            cli = null;
            new = null;
            replay = null;
            update = null;
          } template.apps.${system};
          clashes = builtins.attrNames (builtins.intersectAttrs installableApps templateApps);
        in
        if clashes != [ ] then
          throw "flake apps: the installable package(s) ${builtins.concatStringsSep ", " clashes} have the name of a template CLI app; rename the crate"
        else
          installableApps // templateApps
      );

      # The installable release packages (RT-84) as an overlay, for a system configuration that
      # wants them as `pkgs.<product>.<crate>`. They come from this flake's own pins, as `packages`
      # do: the product owns the toolchain and nixpkgs its binaries are built with, not the
      # consumer.
      #
      # Under the product's name (`[publish].project`, what `cli new` names it), not at the top of
      # `pkgs`: a crate is named by whoever runs `cli add cli-app <name>`, and `notes`, `ledger`,
      # `todo` and `monitor` are nixpkgs packages already. At the top level the overlay replaced
      # them silently, for the consumer and for every nixpkgs package depending on them (RT-84
      # review, finding 2). The namespace leaves one name that can still collide, the product's
      # (`acme` is a nixpkgs package), so that one is refused, by name, rather than replaced.
      #
      # The NAMES come from the first system's results and only the values from the consumer's
      # system: nixpkgs needs an overlay's attribute names before `final` exists, so names read
      # through `final.stdenv` are an infinite recursion in every consumer (measured). The product
      # and the crates are named the same on every system.
      # Existing consumers expect a derivation at pkgs.auspex, not a namespace.
      overlays.default = final: _: {
        auspex = self.packages.${final.stdenv.hostPlatform.system}.auspex;
      };
      overlays.installables =
        final: prev:
        let
          product = results.${builtins.head systems}.product;
        in
        {
          ${product} =
            if prev ? ${product} then
              throw "overlays.installables: nixpkgs already has `${product}`, so the overlay would replace it; take the product's packages from its `packages.<system>` instead"
            else
              nixpkgs.lib.mapAttrs (
                name: _: results.${final.stdenv.hostPlatform.system}.installables.${name}
              ) results.${builtins.head systems}.installables;
        };
    };
}
