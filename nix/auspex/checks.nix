{
  pkgs,
  package,
  exports,
}:
let
  inherit (pkgs) lib;
  system = pkgs.stdenv.hostPlatform.system;
  stub = { ... }: {
    options = {
      home.packages = lib.mkOption {
        type = lib.types.listOf lib.types.package;
        default = [ ];
      };
      home.homeDirectory = lib.mkOption {
        type = lib.types.str;
        default = "/home/test";
      };
      xdg.configHome = lib.mkOption {
        type = lib.types.str;
        default = "/home/test/.config";
      };
      xdg.configFile = lib.mkOption {
        type = lib.types.attrsOf (
          lib.types.submodule {
            options.source = lib.mkOption { type = lib.types.path; };
          }
        );
        default = { };
      };
      assertions = lib.mkOption {
        type = lib.types.listOf lib.types.unspecified;
        default = [ ];
      };
      lib = lib.mkOption {
        type = lib.types.attrs;
        default = { };
      };
    };
  };
  evaluate =
    extra:
    lib.evalModules {
      specialArgs = { inherit pkgs; };
      modules = [
        stub
        exports.homeManagerModules.auspex
        { programs.auspex.enable = lib.mkDefault true; }
        extra
      ];
    };
  checked =
    cfg:
    if builtins.all (a: a.assertion) cfg.assertions then
      cfg
    else
      throw (
        lib.concatStringsSep "\n" (map (a: a.message) (builtins.filter (a: !a.assertion) cfg.assertions))
      );
  check =
    name: condition:
    pkgs.runCommand "auspex-${name}" { } ''
      ${if condition then "" else "echo 'auspex-${name} failed' >&2; exit 1"}
      touch $out
    '';
  expected = builtins.fromTOML (builtins.readFile ./expected.toml);
  fullSettings = {
    flake = "/home/me/clan/fleet";
    ssh.control_persist = 600;
    timeouts = {
      ssh_connect = 5;
      ssh_approval = 60;
      probe = 10;
      eval = 300;
      settle = 120;
      diff = 120;
    };
    diff.enabled = false;
    behind.files = false;
    eval = {
      workers = 4;
      max_memory_mb = 4096;
    };
    prometheus = {
      url = "http://prometheus.example:9090";
      stale_after = 60;
    };
    alertmanager.url = "http://alertmanager.example:9093";
    ntfy = {
      url = "https://ntfy.example.org";
      topic = "fleet-example";
      token_file = "/home/me/.config/auspex/ntfy-token";
    };
    notify.desktop = false;
    cache.url = "https://ncps.example";
    machines.terra = {
      target = "root@192.168.1.10";
      prometheus_instance = "terra:9100";
      public = true;
      frozen = true;
    };
    rolling = {
      taghmata = {
        kubernetes = true;
        drain = true;
        drain_timeout = 900;
        etcd = true;
      };
      skitarii = {
        kubernetes = false;
        drain = false;
      };
    };
    update = {
      parallel = 3;
      ready_timeout = 300;
      poll_interval = 10;
    };
    kubernetes.kubeconfig = "/home/me/.kube/fleet";
    forge = {
      url = "https://forge.example.org";
      repo = "owner/fleet";
      token_file = "/home/me/.config/auspex/forge-token";
    };
    runners = {
      unit_glob = "ci-runner-*";
      memory_warn_percent = 80;
      forge = [
        {
          url = "https://forge.example.org";
          scope = "admin";
          token_file = "/home/me/.config/auspex/forge-admin-token";
        }
        {
          url = "https://forge.example.org";
          scope = "repo:owner/fleet";
        }
      ];
      hosts.alpha = {
        cpus = 2;
        memory = "4GiB";
      };
      machines."alpha-docker" = "alpha";
    };
    keymap = {
      quit = [
        "q"
        "esc"
      ];
      down = "j";
    };
    theme.file = "~/.config/auspex/theme.toml";
  };
  full = evaluate { programs.auspex.settings = fullSettings; };
  settingsType = full.options.programs.auspex.settings.type;
  # attrsOf declares dynamic map entries (machine names and action names), not fixed keys.
  # Submodule leaves must be actual options, never the TOML freeform fallback.
  declares =
    type: value:
    if !builtins.isAttrs value then
      true
    else if type.name == "attrsOf" then
      builtins.all (declares type.nestedTypes.elemType) (builtins.attrValues value)
    else
      let
        options = type.getSubOptions [ ];
      in
      builtins.all (name: builtins.hasAttr name options && declares options.${name}.type value.${name}) (
        builtins.attrNames value
      );
  fullSource =
    assert lib.assertMsg (declares settingsType expected)
      "auspex-full: every fixture leaf must be covered by a declared settings option";
    full.config.xdg.configFile."auspex/config.toml".source;
  unknown = (evaluate { programs.auspex.settings.future.answer = 42; }).config;
  timeoutPaths =
    map
      (name: [
        "timeouts"
        name
      ])
      [
        "ssh_connect"
        "probe"
        "eval"
        "settle"
        "diff"
      ];
  unsignedPaths = [
    [
      "prometheus"
      "stale_after"
    ]
  ];
  positivePaths = [
    [
      "eval"
      "workers"
    ]
    [
      "eval"
      "max_memory_mb"
    ]
  ];
  numberOK =
    positive: max: path:
    let
      type = lib.foldl' (type: name: (type.getSubOptions [ ]).${name}.type) settingsType path;
      probe =
        value:
        lib.getAttrFromPath path
          (evaluate {
            programs.auspex.settings = lib.setAttrByPath path value;
          }).config.programs.auspex.settings;
      rejected = value: !(builtins.tryEval (builtins.deepSeq (probe value) true)).success;
    in
    probe 1 == 1
    && !type.check "ten"
    && rejected "ten"
    && !type.check (-1)
    && rejected (-1)
    && (if positive then !type.check 0 && rejected 0 else probe 0 == 0)
    && (max == null || (probe max == max && !type.check (max + 1) && rejected (max + 1)));
  boundedOK =
    min: max: path:
    let
      type = lib.foldl' (type: name: (type.getSubOptions [ ]).${name}.type) settingsType path;
      probe =
        value:
        lib.getAttrFromPath path
          (evaluate {
            programs.auspex.settings = lib.setAttrByPath path value;
          }).config.programs.auspex.settings;
      rejected =
        value: !type.check value && !(builtins.tryEval (builtins.deepSeq (probe value) true)).success;
    in
    probe min == min && probe max == max && rejected (min - 1) && rejected (max + 1) && rejected "ten";
  slots = map (s: "base${s}") [
    "00"
    "01"
    "02"
    "03"
    "04"
    "05"
    "06"
    "07"
    "08"
    "09"
    "0A"
    "0B"
    "0C"
    "0D"
    "0E"
    "0F"
  ];
  palette = builtins.listToAttrs (
    lib.imap0 (index: slot: {
      name = slot;
      value = lib.fixedWidthString 6 "0" (toString index);
    }) slots
  );
  styled =
    colors: extra:
    checked
      (evaluate (
        {
          lib.stylix.colors = colors;
          programs.auspex.stylix.enable = true;
        }
        // extra
      )).config;
  stylix = styled palette { };
  prefixed = styled (lib.mapAttrs (_: color: "#${color}") palette) { };
  withTheme =
    file:
    styled palette {
      programs.auspex = {
        stylix.enable = true;
        settings.theme.file = file;
      };
    };
  customTheme = withTheme "/mine.toml";
  tildeTheme = withTheme "~/.config/auspex/theme.toml";
  absoluteTheme = withTheme "/home/test/.config/auspex/theme.toml";
  withFlake = flake: (evaluate { programs.auspex.settings = { inherit flake; }; }).config;
  tildeFlake = withFlake "~/clan/fleet";
  # A Nix path value must be written as its string; interpolating it would copy it into the
  # store and write a /nix/store path.
  pathFlake = withFlake /home/me/clan/fleet;
  # What a relative `./fleet` becomes in a flake: a path in the store.
  storeFlake = withFlake "${pkgs.hello}/fleet";
  storeFlakeRejected =
    !(builtins.tryEval (builtins.deepSeq (checked storeFlake).assertions true)).success
    && builtins.any (a: !a.assertion && lib.hasInfix "store" a.message) storeFlake.assertions;
  absent = (evaluate { programs.auspex.stylix.enable = true; }).config;
  partialPalettes = map (
    slot:
    (evaluate {
      programs.auspex.stylix.enable = true;
      lib.stylix.colors = builtins.removeAttrs palette [ slot ];
    }).config
  ) slots;
  paletteRejected =
    cfg:
    !(builtins.tryEval (builtins.deepSeq (checked cfg).assertions true)).success
    && builtins.any (a: !a.assertion && lib.hasInfix "requires Stylix" a.message) cfg.assertions
    && cfg.xdg.configFile == { };
  revisionWithArgs =
    module: specialArgs: override:
    (lib.evalModules {
      inherit specialArgs;
      modules = [
        {
          options.system.configurationRevision = lib.mkOption { type = lib.types.nullOr lib.types.str; };
        }
        module
        override
      ];
    }).config.system.configurationRevision;
  revision =
    module: self: override:
    revisionWithArgs module { inherit self; } override;
  revisionOK =
    module:
    builtins.all (x: x) [
      (
        revision module {
          rev = "abc";
          dirtyRev = "dirty";
        } { } == "abc"
      )
      (revision module { dirtyRev = "dirty"; } { } == "dirty")
      (revision module { } { } == null)
      (revision module { rev = "abc"; } { system.configurationRevision = "consumer"; } == "consumer")
      (revisionWithArgs module { } { _module.args.self.rev = "module-argument"; } == "module-argument")
      (!(builtins.tryEval (builtins.deepSeq (revisionWithArgs module { } { }) true)).success)
    ];
  compareToml =
    name: sources: expectedValue:
    pkgs.runCommand "auspex-${name}"
      {
        nativeBuildInputs = [ pkgs.python3 ];
        sourceFiles = lib.concatMapStringsSep " " toString (lib.toList sources);
        expectedJSON = builtins.toJSON expectedValue;
        passAsFile = [ "expectedJSON" ];
      }
      ''
        python - <<'PY'
        import json, os, tomllib
        with open(os.environ['expectedJSONPath']) as f:
            expected = json.load(f)
        for path in os.environ['sourceFiles'].split():
            with open(path, 'rb') as f:
                actual = tomllib.load(f)
            assert actual == expected, (path, actual, expected)
        PY
        touch $out
      '';
  exportedPackage = exports.packages.${system}.auspex;
  disabled =
    (evaluate {
      programs.auspex = {
        enable = false;
        stylix.enable = true;
        settings.flake = "/ignored";
      };
    }).config;
  installedPackages = map (p: p.drvPath) full.config.home.packages;
  defaultPackage = exports.packages.${system}.default;
  # Another system's package set can force source-patching IFD on that architecture.
  # Keep CI checks native to the package set supplied by the caller.
  overlayPackage = (exports.overlays.default pkgs pkgs).auspex;
  # `diff.enabled` is a boolean: a number or a string is refused at evaluation, naming nothing
  # else, and `false` (the opposite of the default) is what the fixture says.
  diffEnabledOK =
    let
      type = lib.foldl' (type: name: (type.getSubOptions [ ]).${name}.type) settingsType [
        "diff"
        "enabled"
      ];
      probe =
        value:
        (evaluate {
          programs.auspex.settings.diff.enabled = value;
        }).config.programs.auspex.settings.diff.enabled;
      rejected = value: !(builtins.tryEval (builtins.deepSeq (probe value) true)).success;
    in
    probe true == true
    && probe false == false
    && !type.check 1
    && rejected 1
    && !type.check "yes"
    && rejected "yes";
  # `behind.files` likewise: a boolean, and `false` (the opposite of the default) is what the
  # fixture says.
  behindFilesOK =
    let
      type = lib.foldl' (type: name: (type.getSubOptions [ ]).${name}.type) settingsType [
        "behind"
        "files"
      ];
      probe =
        value:
        (evaluate {
          programs.auspex.settings.behind.files = value;
        }).config.programs.auspex.settings.behind.files;
      rejected = value: !(builtins.tryEval (builtins.deepSeq (probe value) true)).success;
    in
    probe true == true
    && probe false == false
    && !type.check 1
    && rejected 1
    && !type.check "yes"
    && rejected "yes";
  # `machines.<m>.public` is a boolean: a number or a string is refused at evaluation, and a
  # machine that does not say is `null`, which is pruned from the file, so the config says
  # nothing the operator did not.
  publicOK =
    let
      machine =
        value:
        (evaluate {
          programs.auspex.settings.machines.terra.public = value;
        }).config.programs.auspex.settings.machines.terra;
      rejected = value: !(builtins.tryEval (builtins.deepSeq (machine value) true)).success;
      unset =
        (evaluate {
          programs.auspex.settings.machines.terra.target = "root@192.168.1.10";
        }).config.programs.auspex.settings.machines.terra;
    in
    (machine true).public == true
    && (machine false).public == false
    && rejected 1
    && rejected "yes"
    && unset.public == null;
  # `rolling.<tag>` is typed like every other section: a number or a string where a boolean
  # belongs is refused at evaluation, a drain timeout is between 1 s and a day, and a tag that
  # says nothing is pruned (so the file says nothing the operator did not).
  rollingOK =
    let
      tag =
        value:
        (evaluate {
          programs.auspex.settings.rolling.taghmata = value;
        }).config.programs.auspex.settings.rolling.taghmata;
      rejected = value: !(builtins.tryEval (builtins.deepSeq (tag value) true)).success;
    in
    (tag { kubernetes = true; }).kubernetes == true
    && (tag { drain = false; }).drain == false
    && (tag { etcd = true; }).etcd == true
    && rejected { etcd = "yes"; }
    && (tag { drain_timeout = 86400; }).drain_timeout == 86400
    && rejected { kubernetes = 1; }
    && rejected { drain = "yes"; }
    && rejected { drain_timeout = 0; }
    && rejected { drain_timeout = 86401; }
    && rejected { drain_timeout = "ten"; };
  # A rolling tag that says nothing is still a rolling tag: it reaches config.toml as an empty
  # table, which auspex reads as the rule with its defaults.
  emptyTag =
    (evaluate {
      programs.auspex.settings.rolling = {
        taghmata = { };
        fabricator = {
          kubernetes = false;
        };
        nulls = {
          kubernetes = null;
          drain = null;
        };
      };
    }).config.xdg.configFile."auspex/config.toml".source;
  withKubeconfig =
    kubeconfig:
    (evaluate {
      programs.auspex.settings.kubernetes = { inherit kubeconfig; };
    }).config;
  tildeKubeconfig = withKubeconfig "~/.kube/fleet";
  # A Nix path value must be written as its string, as for `flake`.
  pathKubeconfig = withKubeconfig /home/me/.kube/fleet;
  # What a relative `./kubeconfig` becomes in a flake: a path in the store.
  storeKubeconfig = withKubeconfig "${pkgs.hello}/kubeconfig";
  storeKubeconfigRejected =
    !(builtins.tryEval (builtins.deepSeq (checked storeKubeconfig).assertions true)).success
    && builtins.any (a: !a.assertion && lib.hasInfix "store" a.message) storeKubeconfig.assertions;
  updateWith = update: (evaluate { programs.auspex.settings.update = update; }).config;
  assertionsHold = c: builtins.all (a: a.assertion) c.assertions;
  # The forge token is a path on this machine, expanded as `flake` and the kubeconfig are, and one
  # in the store (world-readable) is refused.
  withTokenFile =
    token_file:
    (evaluate {
      programs.auspex.settings.forge = { inherit token_file; };
    }).config;
  tildeTokenFile = withTokenFile "~/.config/auspex/forge-token";
  pathTokenFile = withTokenFile /home/me/.config/auspex/forge-token;
  storeTokenFile = withTokenFile "${pkgs.hello}/forge-token";
  storeTokenFileRejected =
    !(builtins.tryEval (builtins.deepSeq (checked storeTokenFile).assertions true)).success
    && builtins.any (
      a: !a.assertion && lib.hasInfix "world-readable" a.message
    ) storeTokenFile.assertions;
  # The ntfy token file is expanded and refused in the store as the forge's is, and `url` and
  # `topic` come together.
  withNtfy =
    ntfy:
    (evaluate {
      programs.auspex.settings.ntfy = ntfy;
    }).config;
  ntfyPair = {
    url = "https://ntfy.example.org";
    topic = "fleet-example";
  };
  tildeNtfy = withNtfy (ntfyPair // { token_file = "~/.config/auspex/ntfy-token"; });
  # A token over plain http only to this machine.
  tokenTo =
    url:
    withNtfy (
      ntfyPair
      // {
        inherit url;
        token_file = "~/t";
      }
    );
  ntfyOK =
    assertionsHold tildeNtfy
    && !assertionsHold (tokenTo "http://ntfy.example.org")
    && !assertionsHold (tokenTo "http://localhost.example.org")
    && !assertionsHold (tokenTo "https://user:hunter2@ntfy.example.org")
    && !assertionsHold (tokenTo "https://ntfy.example.org/topic")
    && assertionsHold (tokenTo "https://ntfy.example.org:8443/")
    && assertionsHold (tokenTo "http://127.0.0.1:8080")
    && assertionsHold (tokenTo "http://[::1]/")
    && assertionsHold (withNtfy (ntfyPair // { url = "http://ntfy.example.org"; }))
    && assertionsHold (withNtfy ntfyPair)
    && assertionsHold (withNtfy (ntfyPair // { url = "http://[::1]:8080/"; }))
    && assertionsHold (withNtfy (ntfyPair // { url = "https://[fd00::1]"; }))
    && !assertionsHold (withNtfy (ntfyPair // { url = "ntfy.example.org"; }))
    && !assertionsHold (withNtfy (ntfyPair // { url = "ftp://ntfy.example.org"; }))
    && !assertionsHold (withNtfy (ntfyPair // { url = "https://user:hunter2@ntfy.example.org"; }))
    && !assertionsHold (withNtfy (ntfyPair // { url = "https://ntfy.example.org/fleet-example"; }))
    && !assertionsHold (withNtfy (ntfyPair // { url = "https://ntfy.example.org?x=1"; }))
    && !assertionsHold (withNtfy (removeAttrs ntfyPair [ "topic" ]))
    && !assertionsHold (withNtfy (removeAttrs ntfyPair [ "url" ]))
    && !assertionsHold (withNtfy (ntfyPair // { token_file = "${pkgs.hello}/token"; }))
    && !(builtins.tryEval (
      builtins.deepSeq (withNtfy (ntfyPair // { topic = "a/b"; })).programs.auspex.settings.ntfy.topic
        true
    )).success;
  # `forge.url` is https without credentials and `forge.repo` is owner/name: anything else is
  # refused at evaluation, so a home-manager switch fails rather than auspex.
  forgeOK =
    let
      option =
        name:
        lib.foldl' (type: n: (type.getSubOptions [ ]).${n}.type) settingsType [
          "forge"
          name
        ];
      probe =
        name: value:
        (evaluate {
          programs.auspex.settings.forge = {
            ${name} = value;
          };
        }).config.programs.auspex.settings.forge.${name};
      rejected = name: value: !(builtins.tryEval (builtins.deepSeq (probe name value) true)).success;
    in
    probe "url" "https://forge.example.org" == "https://forge.example.org"
    && probe "url" "https://forge.example.org:8443/forgejo" == "https://forge.example.org:8443/forgejo"
    && (option "url").check "https://forge.example.org"
    && !(option "url").check "http://forge.example.org"
    && builtins.all (rejected "url") [
      "http://forge.example.org"
      "https://user:pw@forge.example.org"
      "forge.example.org"
      "https://"
      "ftp://forge.example.org"
      1
    ]
    && probe "repo" "owner/fleet" == "owner/fleet"
    && (option "repo").check "owner/fleet"
    && !(option "repo").check "fleet"
    && builtins.all (rejected "repo") [
      "fleet"
      "a/b/c"
      "a/b c"
      "/a/b"
      ""
      1
    ]
    # What the binary refuses (`auspex_domain::ci::parse_repo`): a `.` or `..` segment and a
    # segment over 100 bytes, so a switch fails here instead of auspex failing at start.
    && builtins.all (rejected "repo") [
      "owner/.."
      "../fleet"
      "./fleet"
      "owner/."
      "../.."
      "${lib.fixedWidthString 101 "a" ""}/name"
      "owner/${lib.fixedWidthString 101 "a" ""}"
    ]
    && builtins.all (name: probe "repo" name == name) [
      "owner/.fleet"
      "owner/..fleet"
      "o/a.b"
      "owner/..."
      "a/b"
      "${lib.fixedWidthString 100 "a" ""}/${lib.fixedWidthString 100 "a" ""}"
    ]
    # And a URL the parser refuses: whitespace or a forbidden host character.
    && builtins.all (rejected "url") [
      "https://a b"
      "https://a b.example.org/x"
      "https://forge.example.org/a b"
      "https://forge.example.org/\n"
      "https://a<b>.example.org"
      "https://a|b.example.org"
      "https://a%b.example.org"
    ]
    && builtins.all (url: probe "url" url == url) [
      "https://[fd00::1]:3000/forgejo"
      "https://forge.example.org:8443/x?y#z"
      "https://forge.example.org/a%20b"
    ];
  # The runners' forges are a list with a token file each: `~/` is the home directory in every
  # entry, a Nix path value is written as its string, an entry that says no token says none, and
  # one in the store (world-readable) is refused whichever entry it is in.
  withRunnerForges =
    forge:
    (evaluate {
      programs.auspex.settings.runners.forge = forge;
    }).config;
  tildeRunners = withRunnerForges [
    {
      url = "https://forge.example.org";
      token_file = "~/.config/auspex/a";
    }
    {
      url = "https://ci.example.org";
      scope = "user";
    }
    {
      url = "https://ci.example.org";
      scope = null;
      token_file = /home/me/b;
    }
  ];
  storeRunners = withRunnerForges [
    {
      url = "https://forge.example.org";
      token_file = "~/.config/auspex/a";
    }
    {
      url = "https://ci.example.org";
      token_file = "${pkgs.hello}/token";
    }
  ];
  storeRunnersRejected =
    !(builtins.tryEval (builtins.deepSeq (checked storeRunners).assertions true)).success
    && builtins.any (
      a: !a.assertion && lib.hasInfix "world-readable" a.message
    ) storeRunners.assertions;
  # What the binary refuses (`auspex_tui::config`, `auspex_domain::observe::valid_unit_glob`,
  # `auspex_domain::runners::{Scope, parse_size}`) is refused at evaluation, so a home-manager
  # switch fails here and not auspex at start.
  runnersOK =
    let
      probe =
        value:
        (evaluate {
          programs.auspex.settings.runners = value;
        }).config.programs.auspex.settings.runners;
      rejected = value: !(builtins.tryEval (builtins.deepSeq (probe value) true)).success;
      forge = f: { forge = [ ({ url = "https://forge.example.org"; } // f) ]; };
    in
    builtins.all (g: (probe { unit_glob = g; }).unit_glob == g) [
      "gitea-runner-*"
      "ci-?"
      "a[bc]-*.x"
      "r_1@:y"
      "x"
    ]
    && builtins.all (g: rejected { unit_glob = g; }) [
      ""
      "a b"
      "a'b"
      "a;b"
      "a\"b"
      "a`b"
      "$(x)"
      "a\\b"
      "a/b"
      "é"
      (lib.fixedWidthString 65 "x" "")
      1
    ]
    # systemctl reads options after the verb: a glob that starts with `-` is one (`-H user@host`
    # makes it ssh somewhere), so it is refused here as the binary refuses it (B2).
    && builtins.all (g: rejected { unit_glob = g; }) [
      "-"
      "-Hroot@host.example.org"
      "-Mother"
      "-thelp"
      "--user"
      "-x*"
    ]
    && builtins.all (g: (probe { unit_glob = g; }).unit_glob == g) [
      "a-"
      "gitea-runner-*"
      "x-y-z"
    ]
    # An entry says where its forge is: the binary refuses one without (`runners.forge[i].url is
    # required`), so a switch fails here and not auspex at start (N7).
    && rejected { forge = [ { scope = "user"; } ]; }
    && rejected {
      forge = [
        { url = "https://forge.example.org"; }
        { token_file = "/x"; }
      ];
    }
    && (probe { forge = [ { url = "https://forge.example.org"; } ]; }).forge != [ ]
    &&
      (probe { unit_glob = lib.fixedWidthString 64 "x" ""; }).unit_glob == lib.fixedWidthString 64 "x" ""
    && (probe { memory_warn_percent = 1; }).memory_warn_percent == 1
    && (probe { memory_warn_percent = 100; }).memory_warn_percent == 100
    && builtins.all (p: rejected { memory_warn_percent = p; }) [
      0
      101
      (-1)
      "ninety"
    ]
    &&
      builtins.all
        (
          s:
          (builtins.head
            (probe (forge {
              scope = s;
            })).forge
          ).scope == s
        )
        [
          "admin"
          "user"
          "org:acme"
          "repo:owner/fleet"
          "org:.acme"
          "repo:o/..x"
        ]
    &&
      builtins.all
        (
          s:
          rejected (forge {
            scope = s;
          })
        )
        [
          "global"
          "Admin"
          "org:"
          "org:a/b"
          "repo:a"
          "repo:a/b/c"
          "repo:../x"
          "org:.."
          "org:a b"
          ""
          1
        ]
    &&
      builtins.all
        (
          u:
          rejected (forge {
            url = u;
          })
        )
        [
          "http://forge.example.org"
          "https://user:pw@forge.example.org"
          "forge.example.org"
          "https://"
          "https://a b"
          1
        ]
    && builtins.all (m: (probe { hosts.alpha.memory = m; }).hosts.alpha.memory == m) [
      "4GiB"
      "512MiB"
      "2GB"
      "100B"
      "7kB"
    ]
    && builtins.all (m: rejected { hosts.alpha.memory = m; }) [
      ""
      "4"
      "GiB"
      "4 GiB"
      "4gib"
      "1.5GiB"
      "4G"
      "-4GiB"
      4
    ]
    && (probe { hosts.alpha.cpus = 2; }).hosts.alpha.cpus == 2
    && builtins.all (c: rejected { hosts.alpha.cpus = c; }) [
      0
      (-1)
      "two"
    ]
    && (probe { machines."alpha-docker" = "alpha"; }).machines."alpha-docker" == "alpha"
    && rejected { machines.x = 1; };
in
{
  auspex-empty = check "empty" ((evaluate { }).config.xdg.configFile == { });
  auspex-full = compareToml "full" fullSource expected;
  auspex-freeform = compareToml "freeform" unknown.xdg.configFile."auspex/config.toml".source {
    future.answer = 42;
  };
  # Positive evaluation and the declared type guard prevent an unrelated throw from passing.
  auspex-types = check "types" (
    builtins.all (numberOK false null) unsignedPaths
    && builtins.all (numberOK true null) positivePaths
    && builtins.all (numberOK true 86400) timeoutPaths
    && boundedOK 60 3600 [
      "ssh"
      "control_persist"
    ]
    && boundedOK 5 600 [
      "timeouts"
      "ssh_approval"
    ]
    && boundedOK 1 16 [
      "update"
      "parallel"
    ]
    && numberOK true 86400 [
      "update"
      "ready_timeout"
    ]
    && boundedOK 1 60 [
      "update"
      "poll_interval"
    ]
    && rollingOK
  );
  auspex-stylix = compareToml "stylix" [
    stylix.xdg.configFile."auspex/theme.toml".source
    prefixed.xdg.configFile."auspex/theme.toml".source
  ] (lib.mapAttrs (_: color: "#${color}") palette);
  auspex-theme-path = pkgs.linkFarm "auspex-theme-path" [
    {
      name = "default";
      path = compareToml "theme-default" stylix.xdg.configFile."auspex/config.toml".source {
        theme.file = "/home/test/.config/auspex/theme.toml";
      };
    }
    {
      name = "tilde";
      path = compareToml "theme-tilde" tildeTheme.xdg.configFile."auspex/config.toml".source {
        theme.file = "~/.config/auspex/theme.toml";
      };
    }
    {
      name = "selected-palettes";
      path = compareToml "theme-selected" [
        tildeTheme.xdg.configFile."auspex/theme.toml".source
        absoluteTheme.xdg.configFile."auspex/theme.toml".source
      ] (lib.mapAttrs (_: color: "#${color}") palette);
    }
    {
      name = "override";
      path = compareToml "theme-override" (
        assert !builtins.hasAttr "auspex/theme.toml" customTheme.xdg.configFile;
        customTheme.xdg.configFile."auspex/config.toml".source
      ) { theme.file = "/mine.toml"; };
    }
  ];
  auspex-flake-path = pkgs.linkFarm "auspex-flake-path" [
    {
      name = "tilde";
      path = compareToml "flake-tilde" tildeFlake.xdg.configFile."auspex/config.toml".source {
        flake = "/home/test/clan/fleet";
      };
    }
    {
      name = "path-value";
      path = compareToml "flake-path" pathFlake.xdg.configFile."auspex/config.toml".source {
        flake = "/home/me/clan/fleet";
      };
    }
  ];
  auspex-flake-store-path = check "flake-store-path" (
    storeFlakeRejected
    && builtins.all (c: builtins.all (a: a.assertion) c.assertions) [
      tildeFlake
      pathFlake
    ]
  );
  auspex-diff-types = check "diff-types" diffEnabledOK;
  auspex-behind-types = check "behind-types" behindFilesOK;
  auspex-ntfy = check "ntfy" ntfyOK;
  auspex-ntfy-token-path =
    compareToml "ntfy-token" tildeNtfy.xdg.configFile."auspex/config.toml".source
      {
        ntfy = ntfyPair // {
          token_file = "/home/test/.config/auspex/ntfy-token";
        };
      };
  auspex-public-type = check "public-type" publicOK;
  auspex-rolling-empty-tag = compareToml "rolling-empty-tag" emptyTag {
    rolling = {
      taghmata = { };
      fabricator = {
        kubernetes = false;
      };
      nulls = { };
    };
  };
  auspex-kubeconfig-path = pkgs.linkFarm "auspex-kubeconfig-path" [
    {
      name = "tilde";
      path = compareToml "kubeconfig-tilde" tildeKubeconfig.xdg.configFile."auspex/config.toml".source {
        kubernetes.kubeconfig = "/home/test/.kube/fleet";
      };
    }
    {
      name = "path-value";
      path = compareToml "kubeconfig-path" pathKubeconfig.xdg.configFile."auspex/config.toml".source {
        kubernetes.kubeconfig = "/home/me/.kube/fleet";
      };
    }
  ];
  auspex-kubeconfig-store-path = check "kubeconfig-store-path" (
    storeKubeconfigRejected
    && builtins.all (c: builtins.all (a: a.assertion) c.assertions) [
      tildeKubeconfig
      pathKubeconfig
    ]
  );
  # The Rust loader's rule: a short ready_timeout alone loads (the default poll is clamped to it);
  # only an explicit poll_interval above the timeout (explicit or the 600 s default) is refused.
  auspex-poll-interval = check "poll-interval" (
    assertionsHold (updateWith {
      ready_timeout = 3;
    })
    && assertionsHold (updateWith {
      poll_interval = 5;
      ready_timeout = 5;
    })
    && assertionsHold (updateWith {
      poll_interval = 60;
    })
    && !assertionsHold (updateWith {
      poll_interval = 5;
      ready_timeout = 4;
    })
  );
  auspex-forge-token-path = pkgs.linkFarm "auspex-forge-token-path" [
    {
      name = "tilde";
      path = compareToml "forge-token-tilde" tildeTokenFile.xdg.configFile."auspex/config.toml".source {
        forge.token_file = "/home/test/.config/auspex/forge-token";
      };
    }
    {
      name = "path-value";
      path = compareToml "forge-token-path" pathTokenFile.xdg.configFile."auspex/config.toml".source {
        forge.token_file = "/home/me/.config/auspex/forge-token";
      };
    }
  ];
  auspex-forge-token-store-path = check "forge-token-store-path" (
    storeTokenFileRejected
    && builtins.all (c: builtins.all (a: a.assertion) c.assertions) [
      tildeTokenFile
      pathTokenFile
    ]
  );
  auspex-forge-types = check "forge-types" forgeOK;
  auspex-runners-types = check "runners-types" runnersOK;
  auspex-runners-token-path = pkgs.linkFarm "auspex-runners-token-path" [
    {
      name = "per-entry";
      path =
        compareToml "runners-token-per-entry" tildeRunners.xdg.configFile."auspex/config.toml".source
          {
            runners.forge = [
              {
                url = "https://forge.example.org";
                token_file = "/home/test/.config/auspex/a";
              }
              {
                url = "https://ci.example.org";
                scope = "user";
              }
              {
                url = "https://ci.example.org";
                token_file = "/home/me/b";
              }
            ];
          };
    }
  ];
  auspex-runners-token-store-path = check "runners-token-store-path" (
    storeRunnersRejected && builtins.all (a: a.assertion) tildeRunners.assertions
  );
  auspex-no-stylix = check "no-stylix" (
    paletteRejected absent && builtins.all paletteRejected partialPalettes
  );
  auspex-revisions = check "revisions" (
    revisionOK exports.nixosModules.configurationRevision
    && revisionOK exports.darwinModules.configurationRevision
    &&
      builtins.all
        (
          self:
          revision (exports.lib.mkConfigurationRevisionModule self) { } { }
          == (self.rev or self.dirtyRev or null)
        )
        [
          {
            rev = "abc";
            dirtyRev = "dirty";
          }
          { dirtyRev = "dirty"; }
          { }
        ]
    &&
      revision (exports.lib.mkConfigurationRevisionModule { rev = "abc"; }) { } {
        system.configurationRevision = "consumer";
      } == "consumer"
  );
  # The option diff's selectors on real NixOS modules (slow: a few dozen evaluations).
  auspex-access-options =
    if pkgs.stdenv.hostPlatform.isLinux then
      import ./access-options.nix { inherit pkgs; }
    else
      pkgs.runCommand "auspex-access-options" { } "touch $out";
  auspex-package =
    assert lib.assertMsg (
      defaultPackage.drvPath == exportedPackage.drvPath
      && overlayPackage.drvPath == exportedPackage.drvPath
    ) "auspex-package: default and overlay must export their system's auspex";
    assert lib.assertMsg (
      installedPackages == [ exportedPackage.drvPath ] && disabled.home.packages == [ ]
    ) "auspex-package: home-manager must install exactly auspex only when enabled";
    pkgs.runCommand "auspex-package" { nativeBuildInputs = [ package ]; } ''
      test '${package.meta.mainProgram}' = auspex
      test '${package.CARGO_PROFILE}' = release
      test "$(command -v auspex)" = '${package}/bin/auspex'
      test -x '${package}/bin/auspex'
      test "$(find '${package}' -mindepth 1 -printf '%P\n' | sort)" = "$(printf 'bin\nbin/auspex')"
      touch $out
    '';
}
