//! Whether an update could lock the operator out: the option values that matter, compared
//! between the deployed and the pending configuration (AUS-22).
//!
//! Pure. An adapter evaluates [`nix_apply`] for each side and hands the JSON here.
//!
//! # What is read
//!
//! Only [`OPTIONS`], and inside each of those only the fields its selector names. It is an
//! **allow list**: nothing is read and then removed, so a `privateKey`, a `password*`, a
//! `presharedKey` or the contents of a `*File` option never leaves nix. Text that could hold a
//! secret anyway (firewall rules, an nftables ruleset, sshd's `extraConfig`) is turned into a
//! length and a digest inside nix, a key file into the digest of its contents, and an authorised
//! key into its type, comment and a short fingerprint as it is parsed here. No digest is shown.
//!
//! # Which way it fails
//!
//! An option that throws is [`Item::Failed`], is listed as unreadable, and no rule reads it:
//! "could not compare" is never "no change". An option nixpkgs does not define is
//! [`Item::Absent`]. Equality is judged on the values as evaluated, never on the cut-down
//! text that is shown.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::text::sanitize_line;

/// The NixOS options compared: `(option path, nix function that selects what is read of it)`.
///
/// Chosen by reading nixpkgs' `services/networking/ssh/sshd.nix`, `firewall*.nix`,
/// `nftables.nix`, the `network-interfaces` and `networkd` modules and the VPN modules.
pub const OPTIONS: &[(&str, &str)] = &[
    // Off means there is no ssh to come back in through.
    ("services.openssh.enable", "v: v"),
    // What sshd listens on.
    ("services.openssh.ports", "v: v"),
    // Whether the module opens those ports itself.
    ("services.openssh.openFirewall", "v: v"),
    // A listen address narrows where sshd answers; an entry may carry its own port.
    (
        "services.openssh.listenAddresses",
        "v: map (a: { addr = a.addr or null; port = a.port or null; }) v",
    ),
    // Text added to sshd_config by hand can shut anybody out (`Match` blocks).
    ("services.openssh.extraConfig", "v: sshExtra v"),
    // Where sshd looks for keys.
    (
        "services.openssh.authorizedKeysFiles",
        "v: digest (builtins.concatStringsSep \" \" v)",
    ),
    ("services.openssh.authorizedKeysInHomedir", "v: v"),
    // Who may log in and how. The other settings are not read: they are freeform.
    (
        "services.openssh.settings",
        "v: { PasswordAuthentication = v.PasswordAuthentication or null; \
         KbdInteractiveAuthentication = v.KbdInteractiveAuthentication or null; \
         PermitRootLogin = v.PermitRootLogin or null; \
         PubkeyAuthentication = v.PubkeyAuthentication or null; \
         AuthenticationMethods = v.AuthenticationMethods or null; \
         AuthorizedKeysFile = v.AuthorizedKeysFile or null; \
         AllowUsers = v.AllowUsers or null; DenyUsers = v.DenyUsers or null; \
         AllowGroups = v.AllowGroups or null; DenyGroups = v.DenyGroups or null; }",
    ),
    // The firewall as a whole, and what it lets in everywhere.
    ("networking.firewall.enable", "v: v"),
    ("networking.firewall.allowedTCPPorts", "v: v"),
    ("networking.firewall.allowedTCPPortRanges", "v: map range v"),
    ("networking.firewall.allowedUDPPorts", "v: v"),
    ("networking.firewall.allowedUDPPortRanges", "v: map range v"),
    // Everything on these interfaces is accepted.
    ("networking.firewall.trustedInterfaces", "v: v"),
    // Ports allowed on one interface only.
    (
        "networking.firewall.interfaces",
        "v: builtins.mapAttrs (_: i: { tcp = i.allowedTCPPorts or []; \
         tcpRanges = map range (i.allowedTCPPortRanges or []); udp = i.allowedUDPPorts or []; \
         udpRanges = map range (i.allowedUDPPortRanges or []); }) v",
    ),
    // Added rules can drop anything; a digest per line leaves nix, and whether it only accepts.
    (
        "networking.firewall.extraCommands",
        "v: rules iptablesAccept v",
    ),
    (
        "networking.firewall.extraInputRules",
        "v: rules nftAccept v",
    ),
    // What drops a packet before any of the above sees it.
    ("networking.firewall.checkReversePath", "v: v"),
    (
        "networking.firewall.extraReversePathFilterRules",
        "v: rules nftAccept v",
    ),
    // A forwarded port goes to another host instead of to sshd.
    (
        "networking.nat.forwardPorts",
        "v: if c.config.networking.nat.enable or false then map forward v else []",
    ),
    // The other firewall backend.
    ("networking.nftables.enable", "v: v"),
    ("networking.nftables.ruleset", "v: digest v"),
    // `nixos-fw` and `nixos-nat*` are written by the firewall and NAT modules from options read
    // above. A chain added to one of them by hand is not seen.
    (
        "networking.nftables.tables",
        "v: builtins.mapAttrs (_: t: { enable = t.enable or null; family = t.family or null; \
         content = digest (t.content or \"\"); }) (builtins.removeAttrs v (builtins.filter \
         (n: n == \"nixos-fw\" || builtins.substring 0 9 n == \"nixos-nat\") \
         (builtins.attrNames v)))",
    ),
    // Static addresses and per-interface DHCP.
    (
        "networking.interfaces",
        "v: builtins.mapAttrs (_: i: { useDHCP = i.useDHCP or null; \
         ipv4 = map address (i.ipv4.addresses or []); \
         ipv6 = map address (i.ipv6.addresses or []); \
         routes = map route (i.ipv4.routes or [] ++ i.ipv6.routes or []); }) v",
    ),
    // The way out, and so the way back.
    ("networking.defaultGateway", "v: gateway v"),
    ("networking.defaultGateway6", "v: gateway v"),
    // Name resolution: shown only.
    ("networking.nameservers", "v: v"),
    ("networking.useDHCP", "v: v"),
    ("networking.networkmanager.enable", "v: v"),
    // systemd-networkd, the other way to configure the same.
    ("systemd.network.enable", "v: v"),
    (
        "systemd.network.networks",
        "v: builtins.mapAttrs (_: n: { enable = n.enable or null; \
         name = n.matchConfig.Name or null; mac = n.matchConfig.MACAddress or null; \
         dhcp = n.networkConfig.DHCP or n.DHCP or null; address = n.address or []; \
         networkAddress = n.networkConfig.Address or null; \
         addresses = map (a: a.Address or a.addressConfig.Address or null) (n.addresses or []); \
         gateway = n.gateway or []; networkGateway = n.networkConfig.Gateway or null; \
         routes = map (r: { via = r.Gateway or r.routeConfig.Gateway or null; \
         to = r.Destination or r.routeConfig.Destination or null; }) (n.routes or []); \
         bridge = n.networkConfig.Bridge or null; vlan = n.networkConfig.VLAN or null; \
         vlans = n.vlan or []; \
         dns = n.dns or []; }) v",
    ),
    // Virtual devices. `Name` and `Kind` only: the other sections hold private keys.
    (
        "systemd.network.netdevs",
        "v: builtins.mapAttrs (_: n: { enable = n.enable or null; \
         name = n.netdevConfig.Name or null; kind = n.netdevConfig.Kind or null; }) v",
    ),
    // Whether passwords and keys set by hand on the machine survive.
    ("users.mutableUsers", "v: v"),
    // Who holds a key. A key file leaves nix as a digest per key (`keyFile`, `keyId`).
    (
        "users.users",
        "v: builtins.listToAttrs (builtins.concatMap (n: let \
         a = v.${n}.openssh.authorizedKeys or {}; keys = map noStore (a.keys or []); \
         files = map keyFile (a.keyFiles or []); in \
         if keys == [] && files == [] then [] else \
         [ { name = n; value = { inherit keys files; }; } ]) (builtins.attrNames v))",
    ),
    // VPNs the operator may come in through.
    ("services.tailscale.enable", "v: v"),
    ("services.zerotierone.enable", "v: v"),
    ("services.zerotierone.joinNetworks", "v: v"),
    (
        "networking.wireguard.interfaces",
        "v: builtins.mapAttrs (_: i: { ips = i.ips or []; listenPort = i.listenPort or null; \
         peers = map peer (i.peers or []); }) v",
    ),
    (
        "networking.wg-quick.interfaces",
        "v: builtins.mapAttrs (_: i: { address = i.address or []; \
         listenPort = i.listenPort or null; autostart = i.autostart or null; \
         peers = map peer (i.peers or []); }) v",
    ),
];

const SSH_ENABLE: &str = "services.openssh.enable";

/// The option that holds authorised keys, whose values are reduced as they are parsed.
const USERS: &str = "users.users";
const SETTINGS: &str = "services.openssh.settings";

/// Options whose value is a set by name, compared one name at a time.
const BY_NAME: &[&str] = &[
    "networking.firewall.interfaces",
    "networking.nftables.tables",
    "networking.interfaces",
    "systemd.network.networks",
    "systemd.network.netdevs",
    USERS,
    "networking.wireguard.interfaces",
    "networking.wg-quick.interfaces",
];

/// Helpers the selectors use.
///
/// Store paths are cut out of free text, so that a new package version is not a change. A key
/// file is read only when it is in the store (which is where a flake's own files are) and is
/// not a derivation's output; reading one of those would build it, so its path is compared.
/// `keyId` is [`key_entry`]'s identity, computed here so that a key file's text stays in nix.
const HELPERS: &str = r#"
  range = r: { from = r.from; to = r.to; };
  address = a: "${a.address}/${toString a.prefixLength}";
  route = r: "${r.address}/${toString r.prefixLength} via ${toString (r.via or null)}";
  gateway = g: if g == null then null else
    { address = g.address or null; interface = g.interface or null; metric = g.metric or null; };
  peer = p: { publicKey = p.publicKey or null; endpoint = p.endpoint or null;
    allowedIPs = p.allowedIPs or []; };
  forward = f: { sourcePort = f.sourcePort; destination = f.destination or null;
    proto = f.proto or "tcp"; };
  hash = builtins.hashString "sha256";
  noStore = s: builtins.concatStringsSep "<store>" (builtins.filter builtins.isString
    (builtins.split "${builtins.storeDir}/[^[:space:]\"']*"
      (builtins.unsafeDiscardStringContext (if s == null then "" else s))));
  digest = s: let t = noStore s; in
    if t == "" then "" else { len = builtins.stringLength t; sha = hash t; };
  lines = s: builtins.filter
    (l: builtins.isString l && builtins.match "[[:space:]]*(#.*)?" l == null)
    (builtins.split "\n" (noStore s));
  trim = s: let m = builtins.match "[[:space:]]*(.*[^[:space:]])[[:space:]]*" s; in
    if m == null then "" else builtins.head m;
  keyId = line: let
    t = trim line;
    parts = builtins.split "([[:space:]]+)" t;
    word = i: builtins.elemAt parts (2 * i);
    words = (builtins.length parts + 1) / 2;
    kind = w: builtins.stringLength w <= 64 && builtins.match
      "(ssh-ed25519|ssh-rsa|ssh-dss|ecdsa-sha2-[!-~]*|sk-ssh-[!-~]*|sk-ecdsa-[!-~]*)" w != null;
    blob = w: builtins.stringLength w / 4 * 4 == builtins.stringLength w
      && builtins.match "[A-Za-z0-9+/]+={0,2}" w != null;
    found = builtins.filter (i: kind (word i) && blob (word (i + 1)))
      (builtins.genList (i: i) (words - 1));
    at = builtins.head found;
    before = builtins.concatStringsSep "" (builtins.genList (j:
      let p = builtins.elemAt parts j; in if builtins.isString p then p else builtins.head p)
      (2 * at));
  in if found == [] then hash "other\n${t}"
    else hash "${trim before}\n${word at} ${word (at + 1)}";
  iptablesAccept =
    "[[:space:]]*ip(6|46)?tables -A nixos-fw [^;&|`$#]*-j nixos-fw-accept[[:space:]]*";
  nftAccept =
    "[^#;]*[[:space:]]accept([[:space:]]+comment[[:space:]]+\"[^\"]*\")?[[:space:]]*";
  number = s: builtins.fromJSON (builtins.head (builtins.match "0*([0-9]+)" s));
  dports = l: let m = builtins.match "[^!]*dport ([0-9]+)([:-]([0-9]+))? [^!]*" l; in
    if m == null || builtins.length (builtins.split "dport" l) != 3 then {}
    else let from = number (builtins.head m); last = builtins.elemAt m 2; in
      { inherit from; to = if last == null then from else number last; };
  rules = pattern: s: map (l: let accept = builtins.match pattern l != null; in
    { sha = hash l; inherit accept; } // (if accept then dports l else {})) (lines s);
  sshExtra = s: let
    own = map (p: "Port ${toString p}") (c.config.services.openssh.ports or [])
      ++ map (a: "ListenAddress ${a.addr}${if (a.port or null) == null then "" else ":${toString a.port}"}")
        (c.config.services.openssh.listenAddresses or []);
    all = lines s;
    at = builtins.elemAt all;
    matches = builtins.filter (i:
      builtins.match "[[:space:]]*[Mm][Aa][Tt][Cc][Hh]([[:space:]=].*)?" (at i) != null)
      (builtins.genList (i: i) (builtins.length all));
    first = if matches == [] then builtins.length all else builtins.head matches;
    global = builtins.genList at first;
    matched = builtins.genList (i: at (first + i)) (builtins.length all - first);
    # What the module writes there itself, and changes from one release to the next.
    written = l: builtins.elem l own || builtins.match
      "[[:space:]]*(HostKey|Subsystem|XAuthLocation|AddressFamily)[[:space:]].*" l != null;
    banner = l: builtins.match "[[:space:]]*Banner[[:space:]].*" l != null;
    join = builtins.concatStringsSep "\n";
    in {
      rules = digest (join
        (builtins.filter (l: !(written l) && !(banner l)) global ++ matched));
      banner = digest (join (builtins.filter
        (l: banner l && builtins.match "[[:space:]]*Banner[[:space:]]+none[[:space:]]*" l == null)
        global));
    };
  keyFile = f: let
    s = toString f;
    p = builtins.unsafeDiscardStringContext s;
    built = builtins.any (x: x ? outputs || x ? allOutputs)
      (builtins.attrValues (builtins.getContext s));
    store = "${builtins.storeDir}/";
    inStore = builtins.substring 0 (builtins.stringLength store) p == store
      && builtins.match ".*/[.][.](/.*)?" p == null;
    in if built then { path = p; }
    else if inStore && builtins.pathExists s then
      { keys = map keyId (lines (builtins.unsafeDiscardStringContext (builtins.readFile s))); }
    else { unread = p; };
"#;

/// The function `nix eval --apply` runs on `nixosConfigurations.<machine>`: one entry per
/// [`OPTIONS`], each `{v}`, `{absent}` or `{failed}`, so one option that throws or does not
/// exist does not fail the rest.
#[must_use]
pub fn nix_apply() -> String {
    let mut out = String::from(
        "c:\nlet\n  has = p: o: p == [] || (o ? ${builtins.head p} && \
         has (builtins.tail p) o.${builtins.head p});\n  get = p: f:\n    \
         if !(has p c.options) then { absent = true; }\n    else let r = builtins.tryEval (let \
         v = f (builtins.foldl' (a: n: a.${n}) c.config p); in builtins.deepSeq v v);\n    \
         in if r.success then { v = r.value; } else { failed = true; };",
    );
    out.push_str(HELPERS);
    out.push_str("in {\n");
    for (name, select) in OPTIONS {
        let path: Vec<String> = name.split('.').map(|p| format!("\"{p}\"")).collect();
        let _ = writeln!(out, "  \"{name}\" = get [ {} ] ({select});", path.join(" "));
    }
    out.push('}');
    out
}

/// What one option evaluated to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Value(Value),
    /// The configuration defines no such option.
    Absent,
    /// Evaluating it threw.
    Failed,
}

/// The compared options of one configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccessConfig {
    items: BTreeMap<&'static str, Item>,
    /// What is shown of each inline key, by user and identity. Not part of what is compared:
    /// a key moved into a key file, where only its identity is known, is the same key.
    shown: Shown,
    /// The fleet could not be looked at again after this side was read from it.
    pub tree_unsure: bool,
}

type Shown = BTreeMap<String, BTreeMap<String, String>>;

/// Reads what [`nix_apply`] printed. Only the names in [`OPTIONS`] are taken.
///
/// # Errors
///
/// One line, when the text is not that shape. It never quotes the text.
pub fn parse_config(json: &str) -> Result<AccessConfig, String> {
    let bad = || "nix eval did not answer with the options asked for".to_owned();
    let Ok(Value::Object(mut all)) = serde_json::from_str::<Value>(json) else {
        return Err(bad());
    };
    let mut items = BTreeMap::new();
    let mut shown = Shown::new();
    for (name, _) in OPTIONS {
        let Some(Value::Object(mut entry)) = all.remove(*name) else {
            return Err(bad());
        };
        let item = match entry.remove("v") {
            Some(v) => Item::Value(if *name == USERS {
                reduce_keys(&v, &mut shown)
            } else {
                v
            }),
            None if entry.contains_key("absent") => Item::Absent,
            None => Item::Failed,
        };
        items.insert(*name, item);
    }
    Ok(AccessConfig {
        items,
        shown,
        tree_unsure: false,
    })
}

/// Each user's keys as `{keys: [identity], files: [what was not read into identities]}`,
/// wherever the key is written. What is shown of the inline ones goes to `shown`.
fn reduce_keys(users: &Value, shown: &mut Shown) -> Value {
    let Value::Object(users) = users else {
        return Value::Null;
    };
    let mut out = Map::new();
    for (name, user) in users {
        let list = |k: &str| user.get(k).and_then(Value::as_array).into_iter().flatten();
        let mut ids = BTreeSet::new();
        let inline = list("keys")
            .filter_map(Value::as_str)
            .flat_map(|k| k.split('\n'))
            .map(|l| l.trim_matches(is_space))
            .filter(|l| !l.is_empty() && !l.starts_with('#'));
        for line in inline {
            let (id, text) = key_entry(line);
            shown
                .entry(name.clone())
                .or_default()
                .insert(id.clone(), text);
            ids.insert(id);
        }
        let mut files = Vec::new();
        for file in list("files") {
            match file.get("keys").and_then(Value::as_array) {
                Some(keys) => ids.extend(keys.iter().filter_map(Value::as_str).map(str::to_owned)),
                None => files.push(file.clone()),
            }
        }
        if !ids.is_empty() || !files.is_empty() {
            out.insert(
                name.clone(),
                serde_json::json!({ "keys": ids, "files": files }),
            );
        }
    }
    Value::Object(out)
}

/// The most of a key's comment that is kept.
const COMMENT_CHARS: usize = 40;

/// The white space of an `authorized_keys` line, as nix's `[[:space:]]` has it.
const fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

fn is_key_type(word: &str) -> bool {
    word.len() <= 64
        && word.bytes().all(|b| b.is_ascii_graphic())
        && (["ssh-ed25519", "ssh-rsa", "ssh-dss"].contains(&word)
            || ["ecdsa-sha2-", "sk-ssh-", "sk-ecdsa-"]
                .iter()
                .any(|p| word.starts_with(p)))
}

fn is_blob(word: &str) -> bool {
    let data = word.trim_end_matches('=');
    word.len().is_multiple_of(4)
        && word.len() - data.len() <= 2
        && !data.is_empty()
        && data
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

/// An `authorized_keys` line as what tells it apart and what is shown of it: its type,
/// comment and short fingerprint. The comment is not part of the identity; the options before
/// the key (`command=…`) are, since they change what the key may do. A line that is not a public
/// key is told apart by a digest of it: nothing of it is shown, whatever it holds.
///
/// The selectors' `keyId` computes the same identity, so the two have to change together.
fn key_entry(line: &str) -> (String, String) {
    let line = line.trim_matches(is_space);
    let words: Vec<(usize, &str)> = line
        .split(is_space)
        .scan(0, |at, word| {
            let start = *at;
            // Every white space character is one byte.
            *at += word.len() + 1;
            Some((start, word))
        })
        .filter(|(_, word)| !word.is_empty())
        .collect();
    for (i, pair) in words.windows(2).enumerate() {
        let ((start, kind), (_, blob)) = (pair[0], pair[1]);
        if !is_key_type(kind) || !is_blob(blob) {
            continue;
        }
        let options = line[..start].trim_matches(is_space);
        let print: String = STANDARD.decode(blob).map_or_else(
            |_| "?".to_owned(),
            |blob| {
                let print = STANDARD_NO_PAD.encode(Sha256::digest(blob));
                print.chars().take(16).collect()
            },
        );
        let comment: Vec<&str> = words[i + 2..].iter().map(|(_, w)| *w).collect();
        let comment: String = sanitize_line(&comment.join(" "))
            .chars()
            .take(COMMENT_CHARS)
            .collect();
        let restricted = if i > 0 { " (restricted)" } else { "" };
        return (
            digest(&format!("{options}\n{kind} {blob}")),
            format!("{kind} {comment} SHA256:{print}{restricted}"),
        );
    }
    (
        digest(&format!("other\n{line}")),
        format!(
            "unrecognised key entry ({} characters)",
            line.chars().count()
        ),
    )
}

/// What is shown of one `authorized_keys` line.
#[must_use]
pub fn describe_key(line: &str) -> String {
    key_entry(line).1
}

fn digest(text: &str) -> String {
    let mut out = String::new();
    for b in Sha256::digest(text.as_bytes()) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Who auspex logs in as, and where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Login<'a> {
    pub user: &'a str,
    pub port: u16,
}

/// One option that differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub option: String,
    pub old: String,
    pub new: String,
}

impl AccessConfig {
    /// Why this side cannot be compared at all: an option every NixOS defines is not there, so
    /// the option names read are not this configuration's, and "no change" would mean nothing.
    #[must_use]
    pub fn cannot(&self) -> Option<&'static str> {
        (self.items.get(SSH_ENABLE) == Some(&Item::Absent)).then_some(
            "it defines no services.openssh.enable, so the option names auspex reads do not fit it",
        )
    }
}

/// What differs, and what of it could lock the operator out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccessDiff {
    pub changes: Vec<Change>,
    /// How many further changes there are than `changes` keeps.
    pub more: usize,
    /// One sentence each, naming what changes.
    pub lockouts: Vec<String>,
    /// What should be read but locks nobody out.
    pub warnings: Vec<String>,
    /// Options that could not be evaluated on a side.
    pub unreadable: Vec<String>,
    /// The tree may have changed while the pending side was read.
    pub tree_unsure: bool,
}

/// The most changes kept for the view.
const MAX_CHANGES: usize = 64;
/// The most characters of one shown value.
const MAX_SHOWN: usize = 160;

/// Every difference between `old` (deployed) and `new` (pending), and the lockout rules.
#[must_use]
pub fn compare(old: &AccessConfig, new: &AccessConfig, login: Login<'_>) -> AccessDiff {
    let mut out = AccessDiff {
        tree_unsure: new.tree_unsure,
        ..AccessDiff::default()
    };
    for (name, _) in OPTIONS {
        let (a, b) = (old.items.get(name), new.items.get(name));
        if a == Some(&Item::Failed) || b == Some(&Item::Failed) {
            out.unreadable.push((*name).to_owned());
            continue;
        }
        if a == b && (*name != USERS || old.shown == new.shown) {
            continue;
        }
        if BY_NAME.contains(name) {
            let empty = Map::new();
            let set = |i: Option<&Item>| match i {
                Some(Item::Value(Value::Object(m))) => m.clone(),
                _ => empty.clone(),
            };
            let (a, b) = (set(a), set(b));
            let names: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for n in names {
                let users = *name == USERS;
                if a.get(n) != b.get(n) || (users && renamed(old, new, n)) {
                    let side = |c, v: Option<&Value>| {
                        v.map_or_else(
                            || "none".to_owned(),
                            |v| if users { show_user(c, n, v) } else { show(v) },
                        )
                    };
                    out.changes.push(change(
                        clip(&format!("{name}.{n}")),
                        side(old, a.get(n)),
                        side(new, b.get(n)),
                    ));
                }
            }
        } else {
            let side = |i: Option<&Item>| match i {
                Some(Item::Value(v)) => show(v),
                _ => "not defined".to_owned(),
            };
            out.changes
                .push(change((*name).to_owned(), side(a), side(b)));
        }
    }
    let sides = Sides { old, new };
    unread_key_files(&sides, &mut out.unreadable);
    ssh_off(&sides, &mut out.lockouts);
    port_closed(&sides, login, &mut out.lockouts);
    listen_narrowed(&sides, &mut out.lockouts);
    keys_removed(&sides, login, &mut out.lockouts, &mut out.warnings);
    sshd_rules_changed(&sides, login, &mut out.lockouts);
    password_off_without_keys(&sides, login, &mut out.lockouts);
    login_refused(&sides, login, &mut out.lockouts);
    network_changed(&sides, &mut out.lockouts);
    vpn_changed(&sides, &mut out.lockouts);
    rules_changed(&sides, login, &mut out.lockouts, &mut out.warnings);
    reverse_path_stricter(&sides, &mut out.lockouts);
    ports_forwarded(&sides, login, &mut out.lockouts, &mut out.warnings);
    out.more = out.changes.len().saturating_sub(MAX_CHANGES);
    out.changes.truncate(MAX_CHANGES);
    out
}

/// Whether a key that is written inline on both sides reads differently: its comment.
fn renamed(old: &AccessConfig, new: &AccessConfig, user: &str) -> bool {
    let (Some(a), Some(b)) = (old.shown.get(user), new.shown.get(user)) else {
        return false;
    };
    a.iter()
        .any(|(id, was)| b.get(id).is_some_and(|now| now != was))
}

/// A user's keys, without their identities: a key known only from a file has no other text.
fn show_user(c: &AccessConfig, user: &str, value: &Value) -> String {
    let inline = c.shown.get(user);
    let mut unnamed = 0;
    let mut keys = Vec::new();
    for id in names(value.get("keys")) {
        match inline.and_then(|m| m.get(id)) {
            Some(text) => keys.push(text.clone()),
            None => unnamed += 1,
        }
    }
    if unnamed > 0 {
        keys.push(format!("{unnamed} from key files"));
    }
    let mut out = serde_json::json!({ "keys": keys });
    if let Some(files) = value
        .get("files")
        .filter(|f| f.as_array().is_some_and(|f| !f.is_empty()))
    {
        out["files"] = files.clone();
    }
    show(&out)
}

/// Two values that differ and read the same (a digest) say so.
fn change(option: String, old: String, new: String) -> Change {
    let new = if old == new {
        format!("changed ({new})")
    } else {
        new
    };
    Change { option, old, new }
}

fn clip(text: &str) -> String {
    let clean = sanitize_line(text);
    if clean.chars().count() <= MAX_SHOWN {
        return clean;
    }
    let mut cut: String = clean.chars().take(MAX_SHOWN - 1).collect();
    cut.push('…');
    cut
}

fn show(v: &Value) -> String {
    fn walk(v: &Value, out: &mut String) {
        if out.len() > 4 * MAX_SHOWN {
            return;
        }
        match v {
            Value::Null => out.push_str("unset"),
            Value::String(s) if s.is_empty() => out.push_str("empty"),
            Value::String(s) => out.push_str(s),
            // Firewall rules are a digest per line.
            Value::Array(a) if a.first().is_some_and(|v| v.get("accept").is_some()) => {
                let _ = write!(out, "{} lines", a.len());
            }
            Value::Array(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    walk(v, out);
                }
                out.push(']');
            }
            Value::Object(m) if m.contains_key("sha") => {
                if let Some(len) = m.get("len") {
                    let _ = write!(out, "{len} characters");
                }
            }
            Value::Object(m) => {
                out.push('{');
                let mut first = true;
                for (k, v) in m.iter().filter(|(_, v)| !v.is_null()) {
                    if !first {
                        out.push_str(", ");
                    }
                    first = false;
                    out.push_str(k);
                    out.push_str(": ");
                    walk(v, out);
                }
                out.push('}');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    walk(v, &mut out);
    clip(&out)
}

struct Sides<'a> {
    old: &'a AccessConfig,
    new: &'a AccessConfig,
}

fn value<'a>(c: &'a AccessConfig, name: &str) -> Option<&'a Value> {
    match c.items.get(name) {
        Some(Item::Value(v)) => Some(v),
        _ => None,
    }
}

fn flag(c: &AccessConfig, name: &str) -> Option<bool> {
    value(c, name)?.as_bool()
}

fn ports_in(v: Option<&Value>) -> BTreeSet<u64> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .collect()
}

fn in_ranges(v: Option<&Value>, port: u64) -> bool {
    v.and_then(Value::as_array).into_iter().flatten().any(|r| {
        let end = |k| r.get(k).and_then(Value::as_u64);
        matches!((end("from"), end("to")), (Some(f), Some(t)) if f <= port && port <= t)
    })
}

fn listen(c: &AccessConfig) -> Vec<(String, Option<u64>)> {
    value(c, "services.openssh.listenAddresses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|a| {
            (
                a.get("addr")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                a.get("port").and_then(Value::as_u64),
            )
        })
        .collect()
}

/// The ports sshd answers on, or `None` when that cannot be told.
fn sshd_ports(c: &AccessConfig) -> Option<BTreeSet<u64>> {
    let ports = ports_in(Some(value(c, "services.openssh.ports")?));
    let listen = listen(c);
    if listen.is_empty() {
        return Some(ports);
    }
    Some(
        listen
            .into_iter()
            .flat_map(|(_, port)| port.map_or_else(|| ports.clone(), |p| BTreeSet::from([p])))
            .collect(),
    )
}

/// Where the firewall lets `port` in from.
#[derive(Debug, PartialEq, Eq)]
enum Scope {
    Everywhere,
    /// Only through these interfaces; none means the port is closed.
    Only(BTreeSet<String>),
}

impl Scope {
    const fn closed() -> Self {
        Self::Only(BTreeSet::new())
    }

    fn lost(&self, now: &Self) -> bool {
        match (self, now) {
            (_, Self::Everywhere) => false,
            (Self::Everywhere, Self::Only(_)) => true,
            (Self::Only(a), Self::Only(b)) => !a.is_subset(b),
        }
    }
}

fn scope(c: &AccessConfig, port: u64) -> Option<Scope> {
    if !flag(c, "networking.firewall.enable")? {
        return Some(Scope::Everywhere);
    }
    let tcp = value(c, "networking.firewall.allowedTCPPorts")?;
    if ports_in(Some(tcp)).contains(&port)
        || in_ranges(value(c, "networking.firewall.allowedTCPPortRanges"), port)
    {
        return Some(Scope::Everywhere);
    }
    let mut through: BTreeSet<String> = value(c, "networking.firewall.trustedInterfaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|i| *i != "lo")
        .map(str::to_owned)
        .collect();
    if let Some(Value::Object(per)) = value(c, "networking.firewall.interfaces") {
        for (name, i) in per {
            if ports_in(i.get("tcp")).contains(&port) || in_ranges(i.get("tcpRanges"), port) {
                through.insert(name.clone());
            }
        }
    }
    Some(Scope::Only(through))
}

/// Where `port` can be reached by ssh; `None` when that cannot be told.
fn reach(c: &AccessConfig, port: u64) -> Option<Scope> {
    if !flag(c, "services.openssh.enable")? || !sshd_ports(c)?.contains(&port) {
        return Some(Scope::closed());
    }
    scope(c, port)
}

fn list(ports: &BTreeSet<u64>) -> String {
    if ports.is_empty() {
        return "none".to_owned();
    }
    ports
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn ssh_off(s: &Sides<'_>, out: &mut Vec<String>) {
    let name = SSH_ENABLE;
    if flag(s.old, name) == Some(true) && flag(s.new, name) != Some(true) {
        // An option that threw is listed as unreadable, not as turned off.
        if s.new.items.get(name) != Some(&Item::Failed) {
            out.push("ssh is turned off".to_owned());
        }
    }
}

/// A port in use (the one auspex logs in on, or one sshd answered on) is reachable from
/// fewer places.
fn port_closed(s: &Sides<'_>, login: Login<'_>, out: &mut Vec<String>) {
    if flag(s.new, "services.openssh.enable") != Some(true) {
        return;
    }
    let (Some(before), Some(after)) = (sshd_ports(s.old), sshd_ports(s.new)) else {
        return;
    };
    let mut used = before.clone();
    used.insert(u64::from(login.port));
    let turned_on = flag(s.old, "networking.firewall.enable") == Some(false)
        && flag(s.new, "networking.firewall.enable") == Some(true);
    for port in used {
        let (Some(was), Some(now)) = (reach(s.old, port), reach(s.new, port)) else {
            continue;
        };
        if !was.lost(&now) {
            continue;
        }
        out.push(if !after.contains(&port) {
            format!("ssh ports {} → {}", list(&before), list(&after))
        } else if turned_on {
            format!("the firewall is turned on without ssh port {port}")
        } else if now == Scope::closed() {
            format!("the firewall no longer allows {port}")
        } else {
            format!("the firewall now allows {port} on some interfaces only")
        });
    }
    out.dedup();
}

fn listen_narrowed(s: &Sides<'_>, out: &mut Vec<String>) {
    let name = "services.openssh.listenAddresses";
    if value(s.old, name).is_none() || value(s.new, name).is_none() {
        return;
    }
    let (old, new) = (listen(s.old), listen(s.new));
    if !new.is_empty() && (old.is_empty() || old.iter().any(|a| !new.contains(a))) {
        out.push("sshd listens on other addresses".to_owned());
    }
}

/// What `user` can log in with: each key, and each key file by its contents (or, unread, by
/// its path). `None` when the users could not be read.
fn keys_of(c: &AccessConfig, user: &str) -> Option<BTreeSet<String>> {
    let users = value(c, USERS)?;
    let Some(u) = users.get(user) else {
        return Some(BTreeSet::new());
    };
    let list = |k: &str| u.get(k).and_then(Value::as_array).into_iter().flatten();
    Some(
        list("keys")
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .chain(list("files").map(ToString::to_string))
            .collect(),
    )
}

fn keyless(c: &AccessConfig, user: &str) -> bool {
    keys_of(c, user).is_some_and(|k| k.is_empty())
}

fn keys_removed(
    s: &Sides<'_>,
    login: Login<'_>,
    lockouts: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let (Some(old), Some(new)) = (keys_of(s.old, login.user), keys_of(s.new, login.user)) else {
        return;
    };
    let lost = old.difference(&new).count();
    let user = clip(login.user);
    if lost == 0 {
    } else if new.is_empty() {
        lockouts.push(format!(
            "the last declared authorised key of {user} is removed \
             (one kept on the machine is not seen)"
        ));
    } else if lost == old.len() {
        lockouts.push(format!("none of {user}'s old authorised keys is kept"));
    } else {
        warnings.push(format!(
            "{lost} of {user}'s {} authorised keys removed",
            old.len()
        ));
    }
}

/// A key file that was not read cannot be said to be unchanged.
fn unread_key_files(s: &Sides<'_>, out: &mut Vec<String>) {
    let mut unread = BTreeSet::new();
    for side in [s.old, s.new] {
        let Some(Value::Object(users)) = value(side, USERS) else {
            continue;
        };
        for (name, user) in users {
            let files = user.get("files").and_then(Value::as_array);
            if files
                .into_iter()
                .flatten()
                .any(|f| f.get("unread").is_some())
            {
                unread.insert(clip(&format!("the key files of {name}")));
            }
        }
    }
    out.extend(unread);
}

fn setting<'a>(c: &'a AccessConfig, key: &str) -> Option<&'a Value> {
    value(c, SETTINGS)?.get(key)
}

/// Whether sshd takes a password, by either of its two ways. Unset is sshd's yes.
fn password_login(c: &AccessConfig) -> bool {
    ["PasswordAuthentication", "KbdInteractiveAuthentication"]
        .iter()
        .any(|k| setting(c, k).and_then(Value::as_bool) != Some(false))
}

fn password_off_without_keys(s: &Sides<'_>, login: Login<'_>, out: &mut Vec<String>) {
    let off = |c| setting(c, "PasswordAuthentication").and_then(Value::as_bool) == Some(false);
    if value(s.old, SETTINGS).is_some()
        && value(s.new, SETTINGS).is_some()
        && ((!off(s.old) && off(s.new)) || (password_login(s.old) && !password_login(s.new)))
        && keyless(s.new, login.user)
    {
        out.push(format!(
            "password login is turned off and no authorised key of {} is declared: \
             cannot tell whether one is on the machine",
            clip(login.user)
        ));
    }
}

/// What auspex cannot judge the effect of: it says so, as a lockout.
fn sshd_rules_changed(s: &Sides<'_>, login: Login<'_>, out: &mut Vec<String>) {
    let user = clip(login.user);
    let off = |c| {
        setting(c, "PubkeyAuthentication")
            .is_some_and(|v| v.as_bool() == Some(false) || v.as_str() == Some("no"))
    };
    if !off(s.old) && off(s.new) {
        out.push("public key login is turned off".to_owned());
    }
    let methods = |c| setting(c, "AuthenticationMethods").filter(|v| !v.is_null());
    if value(s.old, SETTINGS).is_some()
        && value(s.new, SETTINGS).is_some()
        && methods(s.old) != methods(s.new)
        && methods(s.new).is_some_and(|v| v.as_str() != Some("any"))
    {
        out.push(format!(
            "AuthenticationMethods changes: cannot tell whether {user} may still log in"
        ));
    }
    let file = |c| setting(c, "AuthorizedKeysFile");
    if (value(s.old, SETTINGS).is_some()
        && value(s.new, SETTINGS).is_some()
        && file(s.old) != file(s.new))
        || !differing(
            s,
            &[
                "services.openssh.authorizedKeysFiles",
                "services.openssh.authorizedKeysInHomedir",
            ],
        )
        .is_empty()
    {
        out.push("where sshd looks for authorised keys changes".to_owned());
    }
    // A `Banner` of the operator's own is only shown.
    let name = "services.openssh.extraConfig";
    let text = |c| value(c, name).map(|v| v.get("rules"));
    if !differing(s, &[name]).is_empty() && text(s.old) != text(s.new) {
        out.push(format!(
            "sshd's extraConfig changes: cannot tell whether {user} may still log in"
        ));
    }
}

fn names(v: Option<&Value>) -> Vec<&str> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// sshd's own say on who may log in.
fn login_refused(s: &Sides<'_>, login: Login<'_>, out: &mut Vec<String>) {
    if value(s.old, SETTINGS).is_none() || value(s.new, SETTINGS).is_none() {
        return;
    }
    let user = clip(login.user);
    if login.user == "root" {
        let root = |c| setting(c, "PermitRootLogin").and_then(Value::as_str);
        let (was, now) = (root(s.old), root(s.new));
        let shut = matches!(now, Some("no" | "forced-commands-only"));
        let keyless = matches!(now, Some("prohibit-password" | "without-password"))
            && was == Some("yes")
            && keyless(s.new, login.user);
        let now_said = now.unwrap_or_default();
        if was != now && shut {
            out.push(format!(
                "root may no longer log in (PermitRootLogin {now_said})"
            ));
        } else if was != now && keyless {
            out.push(format!(
                "cannot tell whether root may still log in (PermitRootLogin {now_said}, \
                 and no authorised key of root is declared)"
            ));
        }
    }
    let allowed = |c| {
        let allow = names(setting(c, "AllowUsers"));
        (allow.is_empty() || allow.contains(&login.user) || allow.contains(&"*"))
            && !names(setting(c, "DenyUsers")).contains(&login.user)
    };
    let pattern = |u: &&str| *u != "*" && u.contains(['*', '?', '@', '!']);
    let surely = |c| {
        let allow = names(setting(c, "AllowUsers"));
        let deny = names(setting(c, "DenyUsers"));
        (allow.is_empty() || allow.contains(&login.user) || allow.contains(&"*"))
            && !deny
                .iter()
                .any(|d| *d == login.user || *d == "*" || pattern(d))
    };
    let lists = ["AllowUsers", "DenyUsers"];
    let changed = lists
        .iter()
        .any(|k| names(setting(s.old, k)) != names(setting(s.new, k)));
    let patterned = lists.iter().any(|k| {
        names(setting(s.old, k)).iter().any(pattern) || names(setting(s.new, k)).iter().any(pattern)
    });
    if changed && patterned && !surely(s.new) {
        out.push(format!(
            "cannot tell whether {user} may still log in (AllowUsers or DenyUsers has a pattern)"
        ));
    } else if allowed(s.old) && !allowed(s.new) {
        out.push(format!("AllowUsers or DenyUsers now shuts out {user}"));
    }
    // Which groups the user is in is not read, so any change to these may shut them out.
    for key in ["AllowGroups", "DenyGroups"] {
        let now = names(setting(s.new, key));
        if names(setting(s.old, key)) != now && !now.is_empty() {
            out.push(format!("{key} changes who may log in"));
        }
    }
}

/// Which of `options` differ, both sides read.
fn differing<'a>(s: &Sides<'_>, options: &[&'a str]) -> Vec<&'a str> {
    options
        .iter()
        .copied()
        .filter(|name| {
            let (a, b) = (s.old.items.get(name), s.new.items.get(name));
            a != b && a != Some(&Item::Failed) && b != Some(&Item::Failed)
        })
        .collect()
}

fn network_changed(s: &Sides<'_>, out: &mut Vec<String>) {
    let changed = differing(
        s,
        &[
            "networking.interfaces",
            "networking.defaultGateway",
            "networking.defaultGateway6",
            "networking.useDHCP",
            "networking.networkmanager.enable",
            "systemd.network.enable",
            "systemd.network.networks",
            "systemd.network.netdevs",
        ],
    );
    if !changed.is_empty() {
        // Short names: a small dialog has to fit the sentence.
        let short: Vec<&str> = changed
            .iter()
            .map(|n| {
                n.trim_start_matches("networking.")
                    .trim_start_matches("systemd.")
            })
            .collect();
        out.push(format!("the network changes: {}", short.join(", ")));
    }
}

fn vpn_changed(s: &Sides<'_>, out: &mut Vec<String>) {
    let name = "services.tailscale.enable";
    if flag(s.old, name) == Some(true) && !differing(s, &[name]).is_empty() {
        out.push("tailscale is turned off".to_owned());
    }
    let name = "services.zerotierone.enable";
    if flag(s.old, name) == Some(true) && !differing(s, &[name]).is_empty() {
        out.push("zerotier is turned off".to_owned());
    }
    let name = "services.zerotierone.joinNetworks";
    if !differing(s, &[name]).is_empty() {
        let new = names(value(s.new, name));
        if names(value(s.old, name)).iter().any(|n| !new.contains(n)) {
            out.push("a zerotier network is left".to_owned());
        }
    }
    for name in [
        "networking.wireguard.interfaces",
        "networking.wg-quick.interfaces",
    ] {
        // A tunnel that is only added takes nothing away.
        let Some(Value::Object(old)) = value(s.old, name) else {
            continue;
        };
        if differing(s, &[name]).is_empty() {
            continue;
        }
        let new = value(s.new, name);
        for (tunnel, was) in old {
            if new.and_then(|n| n.get(tunnel)) != Some(was) {
                out.push(format!("the VPN {} changes or goes away", clip(tunnel)));
            }
        }
    }
}

/// The ports whose closing takes a way in away: sshd's, the login port, and a VPN's own.
/// `None` when sshd's cannot be told.
fn ports_needed(s: &Sides<'_>, login: Login<'_>) -> Option<BTreeSet<u64>> {
    let mut out = sshd_ports(s.old)?;
    out.extend(sshd_ports(s.new)?);
    out.insert(u64::from(login.port));
    for c in [s.old, s.new] {
        for name in [
            "networking.wireguard.interfaces",
            "networking.wg-quick.interfaces",
        ] {
            let tunnels = value(c, name).and_then(Value::as_object);
            out.extend(
                tunnels
                    .into_iter()
                    .flat_map(Map::values)
                    .filter_map(|t| t.get("listenPort").and_then(Value::as_u64)),
            );
        }
        // Their default ports: the options that change them are not read.
        for (name, port) in [
            ("services.tailscale.enable", 41641),
            ("services.zerotierone.enable", 9993),
        ] {
            if flag(c, name) == Some(true) {
                out.insert(port);
            }
        }
    }
    Some(out)
}

/// How a changed list of rules differs, when all that differs is which ports are accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quiet {
    Added,
    Changed,
}

/// `Some` when the change takes no way in away: accept rules are added, or accept rules for one
/// range of ports that holds none of `needed` are removed. What both sides have is in the same
/// order. Anything else is `None`.
fn only_accepts(
    old: Option<&Value>,
    new: Option<&Value>,
    needed: Option<&BTreeSet<u64>>,
) -> Option<Quiet> {
    let (Some(Value::Array(old)), Some(Value::Array(new))) = (old, new) else {
        return None;
    };
    let accept = |l: &Value| l.get("accept") == Some(&Value::Bool(true));
    let spare = |l: &Value| {
        let end = |k| l.get(k).and_then(Value::as_u64);
        let (Some(from), Some(to), Some(needed)) = (end("from"), end("to"), needed) else {
            return false;
        };
        accept(l) && needed.range(from..).next().is_none_or(|p| *p > to)
    };
    let kept = old.iter().filter(|l| new.contains(l) || !spare(l));
    let still = new.iter().filter(|l| old.contains(l) || !accept(l));
    if !kept.eq(still) {
        return None;
    }
    Some(if old.iter().all(|l| new.contains(l)) {
        Quiet::Added
    } else {
        Quiet::Changed
    })
}

fn rules_changed(
    s: &Sides<'_>,
    login: Login<'_>,
    lockouts: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let changed = differing(
        s,
        &[
            "networking.firewall.extraCommands",
            "networking.firewall.extraInputRules",
            "networking.firewall.extraReversePathFilterRules",
            "networking.nftables.enable",
            "networking.nftables.ruleset",
            "networking.nftables.tables",
        ],
    );
    let needed = ports_needed(s, login);
    let (mut shut, mut added, mut moved) = (Vec::new(), Vec::new(), Vec::new());
    for name in changed {
        let short = name
            .trim_start_matches("networking.")
            .trim_start_matches("firewall.");
        match only_accepts(value(s.old, name), value(s.new, name), needed.as_ref()) {
            Some(Quiet::Added) => added.push(short),
            Some(Quiet::Changed) => moved.push(short),
            None => shut.push(short),
        }
    }
    if !shut.is_empty() {
        lockouts.push(format!("firewall rules change: {}", shut.join(", ")));
    }
    if !added.is_empty() {
        warnings.push(format!(
            "firewall accept rules are added: {}",
            added.join(", ")
        ));
    }
    if !moved.is_empty() {
        warnings.push(format!(
            "firewall accept rules change: {}",
            moved.join(", ")
        ));
    }
}

/// Strict filtering drops what arrives on another interface than the answer leaves by.
fn reverse_path_stricter(s: &Sides<'_>, out: &mut Vec<String>) {
    let name = "networking.firewall.checkReversePath";
    let strict = |c| {
        value(c, name).is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("strict"))
    };
    if flag(s.new, "networking.firewall.enable") == Some(true)
        && !differing(s, &[name]).is_empty()
        && !strict(s.old)
        && strict(s.new)
    {
        out.push("reverse path filtering becomes strict".to_owned());
    }
}

/// The ports a `sourcePort` names: a number, or `from:to`.
fn source_ports(v: Option<&Value>) -> Option<(u64, u64)> {
    let v = v?;
    if let Some(port) = v.as_u64() {
        return Some((port, port));
    }
    let text = v.as_str()?;
    let (from, to) = text.split_once([':', '-']).unwrap_or((text, text));
    Some((from.parse().ok()?, to.parse().ok()?))
}

fn ports_forwarded(
    s: &Sides<'_>,
    login: Login<'_>,
    lockouts: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let name = "networking.nat.forwardPorts";
    if differing(s, &[name]).is_empty() {
        return;
    }
    let list = |c| value(c, name).and_then(Value::as_array);
    let old = list(s.old);
    let needed = ports_needed(s, login);
    let takes = list(s.new).into_iter().flatten().any(|f| {
        if old.is_some_and(|old| old.contains(f)) {
            return false;
        }
        if f.get("proto").and_then(Value::as_str) == Some("udp") {
            return false;
        }
        // What cannot be told is taken to be one of them.
        match (source_ports(f.get("sourcePort")), &needed) {
            (Some((from, to)), Some(needed)) => needed.iter().any(|p| (from..=to).contains(p)),
            _ => true,
        }
    });
    if takes {
        lockouts.push("a port you may come in on is forwarded elsewhere".to_owned());
    } else {
        warnings.push("port forwarding changes".to_owned());
    }
}

/// Where the comparison of one machine stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State<'a> {
    /// Asked, or about to be.
    Checking,
    /// Why there is nothing to compare.
    Cannot(&'a str),
    Compared(&'a AccessDiff),
}

/// One line of the update dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    /// It is a lockout-class change.
    pub lockout: bool,
    /// The comparison has not answered yet.
    pub checking: bool,
}

/// Whether the state holds a lockout-class change: only a comparison can say so, and it only
/// ever adds a requirement.
#[must_use]
pub const fn is_lockout(state: State<'_>) -> bool {
    matches!(state, State::Compared(d) if !d.lockouts.is_empty())
}

fn unreadable_line(diff: &AccessDiff) -> String {
    format!(
        "cannot compare {}: evaluating or reading it failed",
        diff.unreadable.join(", ")
    )
}

const UNSURE_LINE: &str = "the tree may have changed (it could not be looked at again)";

const fn plain(text: String) -> Notice {
    Notice {
        text,
        lockout: false,
        checking: false,
    }
}

fn risk(lockout: &str) -> Notice {
    Notice {
        lockout: true,
        ..plain(format!("lockout risk: {lockout}"))
    }
}

/// What the update dialog says. Nothing only when everything was compared and nothing differs.
#[must_use]
pub fn dialog_lines(state: State<'_>) -> Vec<Notice> {
    match state {
        State::Checking => vec![Notice {
            checking: true,
            ..plain("checking the access options (ssh, firewall, network)…".to_owned())
        }],
        State::Cannot(why) => vec![plain(format!("cannot compare the access options: {why}"))],
        State::Compared(diff) => {
            let mut out: Vec<Notice> = diff.lockouts.iter().map(|l| risk(l)).collect();
            out.extend(diff.warnings.iter().cloned().map(plain));
            if !diff.unreadable.is_empty() {
                out.push(plain(unreadable_line(diff)));
            }
            if diff.lockouts.is_empty() && !diff.changes.is_empty() {
                let count = diff.changes.len() + diff.more;
                out.push(plain(format!(
                    "{count} access option{} changed (d shows them)",
                    if count == 1 { "" } else { "s" }
                )));
            }
            if diff.tree_unsure {
                out.push(plain(UNSURE_LINE.to_owned()));
            }
            out
        }
    }
}

/// The lines of the diff view's "access" section.
#[must_use]
pub fn view_lines(state: State<'_>) -> Vec<Notice> {
    let State::Compared(diff) = state else {
        return dialog_lines(state);
    };
    let mut out: Vec<Notice> = diff.lockouts.iter().map(|l| risk(l)).collect();
    out.extend(diff.warnings.iter().cloned().map(plain));
    out.extend(
        diff.changes
            .iter()
            .map(|c| plain(format!("{}: {} → {}", c.option, c.old, c.new))),
    );
    if diff.more > 0 {
        out.push(plain(format!("and {} more", diff.more)));
    }
    if !diff.unreadable.is_empty() {
        out.push(plain(unreadable_line(diff)));
    }
    if diff.tree_unsure {
        out.push(plain(UNSURE_LINE.to_owned()));
    }
    if out.is_empty() {
        out.push(plain("no change in the compared options".to_owned()));
    }
    out
}

#[cfg(test)]
mod tests;
