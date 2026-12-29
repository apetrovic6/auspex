c:
let
  has = p: o: p == [] || (o ? ${builtins.head p} && has (builtins.tail p) o.${builtins.head p});
  get = p: f:
    if !(has p c.options) then { absent = true; }
    else let r = builtins.tryEval (let v = f (builtins.foldl' (a: n: a.${n}) c.config p); in builtins.deepSeq v v);
    in if r.success then { v = r.value; } else { failed = true; };
  range = r: { from = r.from; to = r.to; };
  address = a: "${a.address}/${toString a.prefixLength}";
  route = r: "${r.address}/${toString r.prefixLength} via ${toString (r.via or null)}";
  gateway = g: if g == null then null else
    { address = g.address or null; interface = g.interface or null; metric = g.metric or null; };
  peer = p: { publicKey = p.publicKey or null; endpoint = p.endpoint or null;
    allowedIPs = p.allowedIPs or []; };
  hash = builtins.hashString "sha256";
  noStore = s: builtins.concatStringsSep "<store>" (builtins.filter builtins.isString
    (builtins.split "${builtins.storeDir}/[^[:space:]\"']*"
      (builtins.unsafeDiscardStringContext (if s == null then "" else s))));
  digest = s: let t = noStore s; in
    if t == "" then "" else { len = builtins.stringLength t; sha = hash t; };
  lines = s: builtins.filter
    (l: builtins.isString l && builtins.match "[[:space:]]*(#.*)?" l == null)
    (builtins.split "\n" (noStore s));
  rules = s: map (l: { sha = hash l; accept =
    builtins.match ".*-A nixos-fw .*-j nixos-fw-accept[[:space:]]*" l != null
    || builtins.match "[^#;]*[[:space:]]accept([[:space:]]+comment[[:space:]]+\"[^\"]*\")?[[:space:]]*" l != null;
    }) (lines s);
  sshExtra = s: let
    own = map (p: "Port ${toString p}") (c.config.services.openssh.ports or [])
      ++ map (a: "ListenAddress ${a.addr}${if (a.port or null) == null then "" else ":${toString a.port}"}")
        (c.config.services.openssh.listenAddresses or []);
    in digest (builtins.concatStringsSep "\n"
      (builtins.filter (l: !(builtins.elem l own)) (lines s)));
  keyFile = f: let
    s = toString f;
    p = builtins.unsafeDiscardStringContext s;
    built = builtins.any (x: x ? outputs || x ? allOutputs)
      (builtins.attrValues (builtins.getContext s));
    store = "${builtins.storeDir}/";
    inStore = builtins.substring 0 (builtins.stringLength store) p == store
      && builtins.match ".*/\.\.(/.*)?" p == null;
    in if built then { path = p; }
    else if inStore && builtins.pathExists s then
      let t = builtins.unsafeDiscardStringContext (builtins.readFile s);
      in { len = builtins.stringLength t; sha = hash t; }
    else { unread = p; };
in {
  "services.openssh.enable" = get [ "services" "openssh" "enable" ] (v: v);
  "services.openssh.ports" = get [ "services" "openssh" "ports" ] (v: v);
  "services.openssh.openFirewall" = get [ "services" "openssh" "openFirewall" ] (v: v);
  "services.openssh.listenAddresses" = get [ "services" "openssh" "listenAddresses" ] (v: map (a: { addr = a.addr or null; port = a.port or null; }) v);
  "services.openssh.extraConfig" = get [ "services" "openssh" "extraConfig" ] (v: sshExtra v);
  "services.openssh.authorizedKeysFiles" = get [ "services" "openssh" "authorizedKeysFiles" ] (v: digest (builtins.concatStringsSep " " v));
  "services.openssh.authorizedKeysInHomedir" = get [ "services" "openssh" "authorizedKeysInHomedir" ] (v: v);
  "services.openssh.settings" = get [ "services" "openssh" "settings" ] (v: { PasswordAuthentication = v.PasswordAuthentication or null; KbdInteractiveAuthentication = v.KbdInteractiveAuthentication or null; PermitRootLogin = v.PermitRootLogin or null; PubkeyAuthentication = v.PubkeyAuthentication or null; AuthenticationMethods = v.AuthenticationMethods or null; AuthorizedKeysFile = v.AuthorizedKeysFile or null; AllowUsers = v.AllowUsers or null; DenyUsers = v.DenyUsers or null; AllowGroups = v.AllowGroups or null; DenyGroups = v.DenyGroups or null; });
  "networking.firewall.enable" = get [ "networking" "firewall" "enable" ] (v: v);
  "networking.firewall.allowedTCPPorts" = get [ "networking" "firewall" "allowedTCPPorts" ] (v: v);
  "networking.firewall.allowedTCPPortRanges" = get [ "networking" "firewall" "allowedTCPPortRanges" ] (v: map range v);
  "networking.firewall.allowedUDPPorts" = get [ "networking" "firewall" "allowedUDPPorts" ] (v: v);
  "networking.firewall.allowedUDPPortRanges" = get [ "networking" "firewall" "allowedUDPPortRanges" ] (v: map range v);
  "networking.firewall.trustedInterfaces" = get [ "networking" "firewall" "trustedInterfaces" ] (v: v);
  "networking.firewall.interfaces" = get [ "networking" "firewall" "interfaces" ] (v: builtins.mapAttrs (_: i: { tcp = i.allowedTCPPorts or []; tcpRanges = map range (i.allowedTCPPortRanges or []); udp = i.allowedUDPPorts or []; udpRanges = map range (i.allowedUDPPortRanges or []); }) v);
  "networking.firewall.extraCommands" = get [ "networking" "firewall" "extraCommands" ] (v: rules v);
  "networking.firewall.extraInputRules" = get [ "networking" "firewall" "extraInputRules" ] (v: rules v);
  "networking.nftables.enable" = get [ "networking" "nftables" "enable" ] (v: v);
  "networking.nftables.ruleset" = get [ "networking" "nftables" "ruleset" ] (v: digest v);
  "networking.nftables.tables" = get [ "networking" "nftables" "tables" ] (v: builtins.mapAttrs (_: t: { enable = t.enable or null; family = t.family or null; content = digest (t.content or ""); }) (builtins.removeAttrs v (builtins.filter (n: builtins.substring 0 6 n == "nixos-") (builtins.attrNames v))));
  "networking.interfaces" = get [ "networking" "interfaces" ] (v: builtins.mapAttrs (_: i: { useDHCP = i.useDHCP or null; ipv4 = map address (i.ipv4.addresses or []); ipv6 = map address (i.ipv6.addresses or []); routes = map route (i.ipv4.routes or [] ++ i.ipv6.routes or []); }) v);
  "networking.defaultGateway" = get [ "networking" "defaultGateway" ] (v: gateway v);
  "networking.defaultGateway6" = get [ "networking" "defaultGateway6" ] (v: gateway v);
  "networking.nameservers" = get [ "networking" "nameservers" ] (v: v);
  "networking.useDHCP" = get [ "networking" "useDHCP" ] (v: v);
  "networking.networkmanager.enable" = get [ "networking" "networkmanager" "enable" ] (v: v);
  "systemd.network.enable" = get [ "systemd" "network" "enable" ] (v: v);
  "systemd.network.networks" = get [ "systemd" "network" "networks" ] (v: builtins.mapAttrs (_: n: { enable = n.enable or null; name = n.matchConfig.Name or null; mac = n.matchConfig.MACAddress or null; dhcp = n.networkConfig.DHCP or n.DHCP or null; address = n.address or []; networkAddress = n.networkConfig.Address or null; addresses = map (a: a.Address or a.addressConfig.Address or null) (n.addresses or []); gateway = n.gateway or []; networkGateway = n.networkConfig.Gateway or null; routes = map (r: { via = r.Gateway or r.routeConfig.Gateway or null; to = r.Destination or r.routeConfig.Destination or null; }) (n.routes or []); bridge = n.networkConfig.Bridge or null; vlan = n.networkConfig.VLAN or null; vlans = n.vlan or []; dns = n.dns or []; }) v);
  "systemd.network.netdevs" = get [ "systemd" "network" "netdevs" ] (v: builtins.mapAttrs (_: n: { enable = n.enable or null; name = n.netdevConfig.Name or null; kind = n.netdevConfig.Kind or null; }) v);
  "users.mutableUsers" = get [ "users" "mutableUsers" ] (v: v);
  "users.users" = get [ "users" "users" ] (v: builtins.listToAttrs (builtins.concatMap (n: let a = v.${n}.openssh.authorizedKeys or {}; keys = a.keys or []; files = map keyFile (a.keyFiles or []); in if keys == [] && files == [] then [] else [ { name = n; value = { inherit keys files; }; } ]) (builtins.attrNames v)));
  "services.tailscale.enable" = get [ "services" "tailscale" "enable" ] (v: v);
  "services.zerotierone.enable" = get [ "services" "zerotierone" "enable" ] (v: v);
  "services.zerotierone.joinNetworks" = get [ "services" "zerotierone" "joinNetworks" ] (v: v);
  "networking.wireguard.interfaces" = get [ "networking" "wireguard" "interfaces" ] (v: builtins.mapAttrs (_: i: { ips = i.ips or []; listenPort = i.listenPort or null; peers = map peer (i.peers or []); }) v);
  "networking.wg-quick.interfaces" = get [ "networking" "wg-quick" "interfaces" ] (v: builtins.mapAttrs (_: i: { address = i.address or []; listenPort = i.listenPort or null; autostart = i.autostart or null; peers = map peer (i.peers or []); }) v);
}
