# The option diff's selectors (AUS-22) on real NixOS modules, from the nixpkgs this repo locks: each
# compared option is changed and must come out different. A renamed option reads as absent on
# both sides, which no test with a made-up configuration can see.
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
  unlisted = lib.subtractLists (builtins.attrNames changes) (builtins.attrNames base);

  # Key files are told apart by their contents, and no secret beside a selected field leaves.
  twoKeyFiles = map (k: show (evaluate [ (keyFiles [ (builtins.toFile "keys" k) ]) ])."users.users") [
    key
    "${key}2"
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

  failures =
    map (n: "not evaluated: ${n}") unread
    ++ map (n: "a change not seen: ${n}") unchanged
    ++ map (n: "no change listed for: ${n}") unlisted
    ++ map (n: "rules change for ${n}") noisy
    ++ lib.optional (builtins.head twoKeyFiles == lib.last twoKeyFiles) "key files compare equal"
    ++ lib.optional (lib.hasInfix secret withSecrets) "a secret was selected";
in
pkgs.runCommand "auspex-access-options" { } (
  if failures == [ ] then
    "touch $out"
  else
    throw "auspex-access-options:\n  ${lib.concatStringsSep "\n  " failures}"
)
