# The option diff's selectors (AUS-22) on real NixOS modules, from the nixpkgs this repo locks: each
# compared option is changed and must come out different. A renamed option reads as absent on
# both sides, which no test with a made-up configuration can see.
#
# It also evaluates ordinary updates and real lockouts, and holds the result equal to
# `access-updates.json`, from which a test of auspex-domain says which ask for the typed name.
# To write that file again:
#   nix eval --json .#checks.x86_64-linux.auspex-access-options.updates \
#     > crates/auspex-domain/tests/fixtures/access-updates.json
{ pkgs }:
let
  inherit (pkgs) lib;
  # The function auspex hands `nix eval --apply`; a test of auspex-domain keeps the file equal to it.
  apply = import ../../crates/auspex-domain/tests/fixtures/access-apply.nix;
  evaluate =
    modules:
    apply (
      import (pkgs.path + "/nixos/lib/eval-config.nix") {
        system = null;
        modules = [
          { nixpkgs.pkgs = pkgs; }
          {
            boot.loader.grub.enable = false;
            fileSystems."/" = {
              device = "none";
              fsType = "tmpfs";
            };
            system.stateVersion = "25.11";
            services.openssh.enable = lib.mkDefault true;
            # The named entries exist already, so that a change of one of their fields is what
            # shows: a new entry would differ whatever was read of it.
            networking.interfaces.eth0 = { };
            networking.firewall.interfaces.eth9 = { };
            systemd.network.networks."10-a" = { };
          }
        ]
        ++ modules;
      }
    );
  base = evaluate [ ];
  key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGZha2VrZXlmYWtla2V5ZmFrZWtleWZha2VrZXk= me";
  secret = "PRIVATE-MATERIAL-MUST-NOT-APPEAR";
  keyFiles = files: { users.users.root.openssh.authorizedKeys.keyFiles = files; };
  openssh = services: { services.openssh = services; };
  firewall = f: { networking.firewall = f; };
  net = name: n: { systemd.network.networks.${name} = n; };
  tunnel = {
    ips = [ "10.0.0.1/24" ];
    privateKey = secret;
    peers = [
      {
        publicKey = "pub";
        presharedKey = secret;
        allowedIPs = [ "10.0.0.2/32" ];
      }
    ];
  };

  # One or more changes per compared option. An entry is a change of `from`, or of the base.
  changes = {
    "services.openssh.enable" = [ (openssh { enable = false; }) ];
    "services.openssh.ports" = [ (openssh { ports = [ 2222 ]; }) ];
    "services.openssh.openFirewall" = [ (openssh { openFirewall = false; }) ];
    "services.openssh.listenAddresses" = [
      (openssh { listenAddresses = [ { addr = "10.0.0.1"; } ]; })
    ];
    "services.openssh.extraConfig" = [
      (openssh { extraConfig = "Match User root\n PubkeyAuthentication no"; })
    ];
    "services.openssh.authorizedKeysFiles" = [
      (openssh { authorizedKeysFiles = [ "/etc/more-keys" ]; })
    ];
    "services.openssh.authorizedKeysInHomedir" = [ (openssh { authorizedKeysInHomedir = false; }) ];
    "services.openssh.settings" = map (s: openssh { settings = s; }) [
      { PasswordAuthentication = false; }
      { KbdInteractiveAuthentication = false; }
      { PermitRootLogin = "no"; }
      { PubkeyAuthentication = false; }
      { AuthenticationMethods = "publickey,password"; }
      { AuthorizedKeysFile = "/nowhere"; }
      { AllowUsers = [ "ann" ]; }
      { DenyUsers = [ "root" ]; }
      { AllowGroups = [ "wheel" ]; }
      { DenyGroups = [ "wheel" ]; }
    ];
    "networking.firewall.enable" = [ (firewall { enable = false; }) ];
    "networking.firewall.allowedTCPPorts" = [ (firewall { allowedTCPPorts = [ 80 ]; }) ];
    "networking.firewall.allowedTCPPortRanges" = [
      (firewall {
        allowedTCPPortRanges = [
          {
            from = 1;
            to = 2;
          }
        ];
      })
    ];
    "networking.firewall.allowedUDPPorts" = [ (firewall { allowedUDPPorts = [ 53 ]; }) ];
    "networking.firewall.allowedUDPPortRanges" = [
      (firewall {
        allowedUDPPortRanges = [
          {
            from = 1;
            to = 2;
          }
        ];
      })
    ];
    "networking.firewall.trustedInterfaces" = [ (firewall { trustedInterfaces = [ "eth9" ]; }) ];
    "networking.firewall.interfaces" = map (i: firewall { interfaces.eth9 = i; }) [
      { allowedTCPPorts = [ 22 ]; }
      {
        allowedTCPPortRanges = [
          {
            from = 1;
            to = 2;
          }
        ];
      }
      { allowedUDPPorts = [ 53 ]; }
      {
        allowedUDPPortRanges = [
          {
            from = 1;
            to = 2;
          }
        ];
      }
    ];
    "networking.firewall.extraCommands" = [ (firewall { extraCommands = "iptables -P INPUT DROP"; }) ];
    "networking.firewall.extraInputRules" = [ (firewall { extraInputRules = "tcp dport 22 drop"; }) ];
    "networking.firewall.checkReversePath" = [ (firewall { checkReversePath = false; }) ];
    "networking.firewall.extraReversePathFilterRules" = [
      (firewall { extraReversePathFilterRules = "tcp dport 22 drop"; })
    ];
    "networking.nat.forwardPorts" = [ (nat [ (forward 22 "10.0.0.9:22" "tcp") ]) ];
    "networking.nftables.enable" = [ { networking.nftables.enable = true; } ];
    "networking.nftables.ruleset" = [ { networking.nftables.ruleset = "table ip t { }"; } ];
    "networking.nftables.tables" = [
      {
        networking.nftables.tables.mine = {
          family = "inet";
          content = "chain c { }";
        };
      }
    ];
    "networking.interfaces" = map (i: { networking.interfaces.eth0 = i; }) [
      { useDHCP = true; }
      {
        ipv4.addresses = [
          {
            address = "192.0.2.2";
            prefixLength = 24;
          }
        ];
      }
      {
        ipv6.addresses = [
          {
            address = "2001:db8::2";
            prefixLength = 64;
          }
        ];
      }
      {
        ipv4.routes = [
          {
            address = "198.51.100.0";
            prefixLength = 24;
            via = "192.0.2.1";
          }
        ];
      }
      {
        ipv6.routes = [
          {
            address = "2001:db8:1::";
            prefixLength = 64;
          }
        ];
      }
    ];
    "networking.defaultGateway" = [ { networking.defaultGateway = "192.0.2.1"; } ];
    "networking.defaultGateway6" = [ { networking.defaultGateway6 = "2001:db8::1"; } ];
    "networking.nameservers" = [ { networking.nameservers = [ "192.0.2.53" ]; } ];
    "networking.useDHCP" = [ { networking.useDHCP = false; } ];
    "networking.networkmanager.enable" = [ { networking.networkmanager.enable = true; } ];
    "systemd.network.enable" = [ { systemd.network.enable = true; } ];
    "systemd.network.networks" = map (net "10-a") [
      { matchConfig.Name = "eth1"; }
      { matchConfig.MACAddress = "00:00:5e:00:53:01"; }
      { networkConfig.DHCP = "yes"; }
      { networkConfig.Address = "192.0.2.2/24"; }
      { networkConfig.Gateway = "192.0.2.1"; }
      { networkConfig.Bridge = "br0"; }
      { networkConfig.VLAN = "v1"; }
      { address = [ "192.0.2.2/24" ]; }
      { addresses = [ { Address = "192.0.2.2/24"; } ]; }
      { gateway = [ "192.0.2.1" ]; }
      { routes = [ { Gateway = "192.0.2.1"; } ]; }
      { routes = [ { Destination = "198.51.100.0/24"; } ]; }
      { vlan = [ "v1" ]; }
      { dns = [ "192.0.2.53" ]; }
    ];
    "systemd.network.netdevs" = [
      {
        systemd.network.netdevs."10-b".netdevConfig = {
          Name = "br0";
          Kind = "bridge";
        };
      }
    ];
    "users.mutableUsers" = [ { users.mutableUsers = false; } ];
    "users.users" = [
      { users.users.root.openssh.authorizedKeys.keys = [ key ]; }
      # A file in the store, one a derivation writes (not built), and one outside the store.
      (keyFiles [ (builtins.toFile "keys" key) ])
      (keyFiles [ (pkgs.writeText "keys" key) ])
      (keyFiles [ "/etc/keys" ])
    ];
    "services.tailscale.enable" = [ { services.tailscale.enable = true; } ];
    "services.zerotierone.enable" = [ { services.zerotierone.enable = true; } ];
    "services.zerotierone.joinNetworks" = [
      { services.zerotierone.joinNetworks = [ "8056c2e21c000001" ]; }
    ];
    "networking.wireguard.interfaces" = [ { networking.wireguard.interfaces.wg0 = tunnel; } ];
    "networking.wg-quick.interfaces" = [
      {
        networking.wg-quick.interfaces.wg1 = {
          address = [ "10.1.0.1/24" ];
          privateKey = secret;
        };
      }
    ];
  };

  nat = forwardPorts: {
    networking.nat = {
      enable = true;
      inherit forwardPorts;
    };
  };
  forward = sourcePort: destination: proto: { inherit sourcePort destination proto; };

  # One field changed in an entry that is on both sides: an entry that is only added differs
  # whatever is read of it.
  field = of: from: to: [
    (of from)
    (of to)
  ];
  each =
    of: base: changed:
    map (c: field of base (lib.recursiveUpdate base c)) changed;
  peerOf = {
    publicKey = "pub";
    endpoint = "192.0.2.9:51820";
    allowedIPs = [ "10.0.0.2/32" ];
  };
  peerChanges = [
    { publicKey = "other"; }
    { endpoint = "192.0.2.10:51820"; }
    { allowedIPs = [ "10.0.0.3/32" ]; }
  ];
  wg = f: {
    networking.wireguard.interfaces.wg0 = {
      inherit (f) ips listenPort;
      privateKeyFile = "/run/key";
      peers = [ f.peer ];
    };
  };
  wgQuick = f: {
    networking.wg-quick.interfaces.wg1 = {
      inherit (f) address listenPort autostart;
      privateKeyFile = "/run/key";
      peers = [ f.peer ];
    };
  };
  eth0 = i: { networking.interfaces.eth0 = i; };
  route = {
    address = "198.51.100.0";
    prefixLength = 24;
    via = "192.0.2.1";
  };
  fields = {
    "networking.wireguard.interfaces" =
      let
        base = {
          ips = [ "10.0.0.1/24" ];
          listenPort = 51820;
          peer = peerOf;
        };
      in
      each wg base (
        [
          { ips = [ "10.0.0.4/24" ]; }
          { listenPort = 51821; }
        ]
        ++ map (peer: { inherit peer; }) peerChanges
      );
    "networking.wg-quick.interfaces" =
      let
        base = {
          address = [ "10.1.0.1/24" ];
          listenPort = 51820;
          autostart = true;
          peer = peerOf;
        };
      in
      each wgQuick base (
        [
          { address = [ "10.1.0.4/24" ]; }
          { listenPort = 51821; }
          { autostart = false; }
        ]
        ++ map (peer: { inherit peer; }) peerChanges
      );
    "networking.defaultGateway" =
      each (g: { networking.defaultGateway = g; })
        {
          address = "192.0.2.1";
          interface = "eth0";
          metric = 1;
        }
        [
          { address = "192.0.2.3"; }
          { interface = "eth1"; }
          { metric = 2; }
        ];
    "networking.defaultGateway6" = each (g: { networking.defaultGateway6 = g; }) {
      address = "2001:db8::1";
    } [ { address = "2001:db8::3"; } ];
    "services.openssh.listenAddresses" =
      each (a: openssh { listenAddresses = [ a ]; })
        {
          addr = "10.0.0.1";
          port = 22;
        }
        [
          { addr = "10.0.0.2"; }
          { port = 2222; }
        ];
    "systemd.network.netdevs" =
      each (d: { systemd.network.netdevs."10-b" = d; })
        {
          enable = true;
          netdevConfig = {
            Name = "br0";
            Kind = "bridge";
          };
        }
        [
          { enable = false; }
          { netdevConfig.Name = "br1"; }
          { netdevConfig.Kind = "dummy"; }
        ];
    "systemd.network.networks" = [
      (field (net "10-a") { enable = true; } { enable = false; })
      (field (net "10-a") { addresses = [ { Address = "192.0.2.2/24"; } ]; } {
        addresses = [ { Address = "192.0.2.3/24"; } ];
      })
      (field (net "10-a") { routes = [ { Gateway = "192.0.2.1"; } ]; } {
        routes = [ { Gateway = "192.0.2.3"; } ];
      })
      (field (net "10-a") { routes = [ { Destination = "198.51.100.0/24"; } ]; } {
        routes = [ { Destination = "203.0.113.0/24"; } ];
      })
    ];
    "networking.interfaces" = [
      (field eth0 { ipv4.routes = [ route ]; } {
        ipv4.routes = [ (route // { via = "192.0.2.3"; }) ];
      })
    ];
    "networking.nftables.tables" =
      each (t: { networking.nftables.tables.mine = t; })
        {
          enable = true;
          family = "inet";
          content = "chain c { }";
        }
        [
          { enable = false; }
          { family = "ip"; }
          { content = "chain d { }"; }
        ];
    "networking.nat.forwardPorts" = each (f: nat [ f ]) (forward 22 "10.0.0.9:22" "tcp") [
      { sourcePort = 23; }
      { destination = "10.0.0.8:22"; }
      { proto = "udp"; }
    ];
  };

  show = builtins.toJSON;
  # Options of the base that did not evaluate: renamed, removed, or a selector that fails.
  unread = builtins.filter (n: !(base.${n} ? v)) (builtins.attrNames base);
  unchanged = lib.concatLists (
    lib.mapAttrsToList (
      name: modules:
      lib.concatLists (
        lib.imap0 (
          i: module:
          let
            now = (evaluate [ module ]).${name} or { };
          in
          lib.optional (!(now ? v) || show now == show base.${name}) "${name} #${toString i}"
        ) modules
      )
    ) changes
  );
  unchangedFields = lib.concatLists (
    lib.mapAttrsToList (
      name: pairs:
      lib.concatLists (
        lib.imap0 (
          i: pair:
          let
            from = (evaluate [ (builtins.head pair) ]).${name};
            to = (evaluate [ (lib.last pair) ]).${name};
          in
          lib.optional (!(from ? v && to ? v) || show from == show to) "${name} field #${toString i}"
        ) pairs
      )
    ) fields
  );
  unlisted = lib.subtractLists (builtins.attrNames changes) (builtins.attrNames base);

  # Key files are told apart by their contents, and no secret beside a selected field leaves.
  twoKeyFiles = map (k: show (evaluate [ (keyFiles [ (builtins.toFile "keys" k) ]) ])."users.users") [
    key
    otherKey
  ];
  withSecrets = show (
    evaluate (changes."networking.wireguard.interfaces" ++ changes."networking.wg-quick.interfaces")
  );

  # An ordinary update must not ask for the typed name: a port opened, with either firewall,
  # changes no rule text but accept lines.
  exporter = {
    services.prometheus.exporters.node = {
      enable = true;
      openFirewall = true;
    };
  };
  quiet =
    backend: extra:
    let
      before = evaluate [ backend ];
      after = evaluate [
        backend
        extra
      ];
      same = n: show before.${n} == show after.${n};
      acceptsOnly =
        n:
        let
          old = before.${n}.v;
          added = builtins.filter (l: !(builtins.elem l old)) after.${n}.v;
          kept = builtins.filter (l: builtins.elem l old) after.${n}.v;
        in
        kept == old && builtins.all (l: l.accept) added;
    in
    builtins.all same [
      "networking.nftables.ruleset"
      "networking.nftables.tables"
      "services.openssh.extraConfig"
    ]
    && builtins.all acceptsOnly [
      "networking.firewall.extraCommands"
      "networking.firewall.extraInputRules"
    ];
  iptables = { };
  nftables = {
    networking.nftables.enable = true;
  };
  noisy =
    lib.concatMap
      (
        backend:
        lib.optional (
          !(quiet backend (firewall {
            allowedTCPPorts = [ 80 ];
          }))
        ) "a port opened"
        ++ lib.optional (!(quiet backend exporter)) "an exporter's openFirewall"
      )
      [
        iptables
        nftables
      ];

  # Both backends' tables: the firewall's and NAT's own are left out, one by hand is not.
  tables =
    builtins.attrNames
      (evaluate [
        nftables
        (nat [ ])
        {
          networking.nftables.tables.nixos-mine = {
            family = "inet";
            content = "chain c { }";
          };
        }
      ])."networking.nftables.tables".v;

  keys = keys: { users.users.root.openssh.authorizedKeys.keys = keys; };
  filed = lines: keyFiles [ (builtins.toFile "keys" (lib.concatStringsSep "\n" lines)) ];
  otherKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIG90aGVya2V5b3RoZXJrZXlvdGhlcmtleW90aGVyaw== you";
  node = port: lib.recursiveUpdate exporter { services.prometheus.exporters.node.port = port; };
  # What the module of an older release wrote, the same configuration otherwise.
  olderSshd = {
    services.openssh.extraConfig = lib.mkForce (builtins.readFile ./sshd-extra-25.05.txt);
  };
  desktop = {
    services.xserver.enable = true;
    services.xserver.desktopManager.xfce.enable = true;
  };
  # `alike`: nothing auspex reads differs, which is the point of the row. Every other row has
  # to differ, or it tests nothing.
  row = alike: lockout: name: before: after: {
    inherit
      alike
      name
      lockout
      before
      after
      ;
  };
  ordinary = row false false;
  real = row false true;
  unseen = row true false;
  both = f: f "iptables" iptables ++ f "nftables" nftables;
  rows = [
    (unseen "a new release"
      [
        (keys [ key ])
        olderSshd
      ]
      [ (keys [ key ]) ]
    )
    # Not GNOME, which turns NetworkManager on: that asks.
    (ordinary "a desktop with KDE Connect turned on"
      [ (keys [ key ]) ]
      [
        (keys [ key ])
        desktop
        { programs.kdeconnect.enable = true; }
      ]
    )
    (ordinary "a key added"
      [ (keys [ key ]) ]
      [
        (keys [
          key
          otherKey
        ])
      ]
    )
    (ordinary "a key moved to a file" [ (keys [ key ]) ] [ (filed [ key ]) ])
    (ordinary "a key moved out of a file" [ (filed [ key ]) ] [ (keys [ key ]) ])
    (ordinary "a key added to a key file"
      [ (filed [ key ]) ]
      [
        (filed [
          key
          otherKey
        ])
      ]
    )
    # The other lines the sshd module writes itself.
    (unseen "other host keys"
      [ ]
      [
        (openssh {
          hostKeys = [
            {
              path = "/etc/ssh/other_key";
              type = "ed25519";
            }
          ];
        })
      ]
    )
    (unseen "X11 forwarding on" [ ] [ (openssh { settings.X11Forwarding = true; }) ])
    # With iptables this also takes the ip6tables rules away, which does ask.
    (unseen "nftables: IPv6 off"
      [ nftables ]
      [
        nftables
        { networking.enableIPv6 = false; }
      ]
    )
    (real "the only key replaced" [ (keys [ key ]) ] [ (filed [ otherKey ]) ])
    (real "public key login off" [ ] [ (openssh { settings.PubkeyAuthentication = false; }) ])
    (real "a Match block" [ ] [ (openssh { extraConfig = "Match User root\n DenyUsers root"; }) ])
    (real "ssh's port closed" [ ] [ (openssh { openFirewall = false; }) ])
  ]
  ++ both (
    backend: b: [
      (ordinary "${backend}: an exporter's port opened" [ b ] [ b exporter ])
      (ordinary "${backend}: an exporter's port closed" [ b exporter ] [ b ])
      (ordinary "${backend}: an exporter's port changed" [ b (node 9100) ] [ b (node 9200) ])
      (ordinary "${backend}: a new allowed port"
        [ b ]
        [
          b
          (firewall { allowedTCPPorts = [ 80 ]; })
        ]
      )
      (real "${backend}: ssh forwarded elsewhere"
        [ b ]
        [
          b
          (nat [ (forward 22 "10.0.0.9:22" "tcp") ])
        ]
      )
      (real "${backend}: the reverse path dropped"
        [
          b
          (firewall { checkReversePath = false; })
        ]
        [
          b
          (firewall { checkReversePath = "strict"; })
        ]
      )
    ]
  )
  # One line each that ends like an accept rule and does more than accept.
  ++ map (c: real "iptables: ${c}" [ ] [ (firewall { extraCommands = c; }) ]) [
    "iptables -I nixos-fw -p tcp --dport 22 -j DROP; iptables -A nixos-fw -p tcp --dport 80 -j nixos-fw-accept"
    "iptables -F nixos-fw && iptables -A nixos-fw -p tcp --dport 80 -j nixos-fw-accept"
    "iptables -A nixos-fw -p tcp --dport 22 -j DROP -m comment --comment accept"
    "iptables -A nixos-fw -j nixos-fw-accept; iptables -I nixos-fw -j DROP; iptables -A nixos-fw -j nixos-fw-accept"
    "iptables -A nixos-fw -j nixos-fw-accept && iptables -F nixos-fw && iptables -A nixos-fw -j nixos-fw-accept"
  ]
  ++ [
    (real "iptables: the rule ssh comes in by is removed"
      [
        (firewall {
          extraCommands = "iptables -A nixos-fw -p tcp --dport 22 -j nixos-fw-accept";
        })
      ]
      [ ]
    )
    (real "iptables: a drop rule added"
      [ ]
      [
        (firewall { extraCommands = "iptables -I nixos-fw -p tcp --dport 22 -j DROP"; })
      ]
    )
    (real "nftables: a drop rule added"
      [ nftables ]
      [
        nftables
        (firewall { extraInputRules = "tcp dport 22 drop"; })
      ]
    )
  ];
  # Only what differs from the base is written, to keep the file readable.
  differs = modules: lib.filterAttrs (n: v: v != base.${n}) (evaluate modules);
  updates = {
    inherit base;
    rows = map (
      r:
      r
      // {
        before = differs r.before;
        after = differs r.after;
      }
    ) rows;
  };
  recorded = builtins.fromJSON (
    builtins.readFile ../../crates/auspex-domain/tests/fixtures/access-updates.json
  );

  failures =
    lib.optional (updates != recorded) "access-updates.json is out of date: see the top of this file"
    ++ lib.optional (tables != [ "nixos-mine" ]) "nftables tables read: ${toString tables}"
    ++ unchangedFields
    ++ map (n: "not evaluated: ${n}") unread
    ++ map (n: "a change not seen: ${n}") unchanged
    ++ map (n: "no change listed for: ${n}") unlisted
    ++ map (n: "rules change for ${n}") noisy
    ++ lib.optional (builtins.head twoKeyFiles == lib.last twoKeyFiles) "key files compare equal"
    ++ lib.optional (lib.hasInfix secret withSecrets) "a secret was selected";
in
pkgs.runCommand "auspex-access-options" { passthru = { inherit updates; }; } (
  if failures == [ ] then
    "touch $out"
  else
    throw "auspex-access-options:\n  ${lib.concatStringsSep "\n  " failures}"
)
