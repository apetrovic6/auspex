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
//! secret anyway (custom firewall rules, an nftables ruleset) is turned into a length and a
//! digest inside nix, and an authorised key into its type, comment and a short fingerprint
//! as it is parsed here.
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
    // Who may log in and how. The other settings are not read: they are freeform.
    (
        "services.openssh.settings",
        "v: { PasswordAuthentication = v.PasswordAuthentication or null; \
         KbdInteractiveAuthentication = v.KbdInteractiveAuthentication or null; \
         PermitRootLogin = v.PermitRootLogin or null; \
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
    // Hand-written rules can drop anything; only a digest leaves nix.
    ("networking.firewall.extraCommands", "v: digest v"),
    ("networking.firewall.extraInputRules", "v: digest v"),
    // The other firewall backend.
    ("networking.nftables.enable", "v: v"),
    ("networking.nftables.ruleset", "v: digest v"),
    (
        "networking.nftables.tables",
        "v: builtins.mapAttrs (_: t: { enable = t.enable or null; family = t.family or null; \
         content = digest (t.content or \"\"); }) v",
    ),
    // Static addresses and per-interface DHCP.
    (
        "networking.interfaces",
        "v: builtins.mapAttrs (_: i: { useDHCP = i.useDHCP or null; \
         ipv4 = map address (i.ipv4.addresses or []); \
         ipv6 = map address (i.ipv6.addresses or []); }) v",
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
         routes = map (r: r.Gateway or r.routeConfig.Gateway or null) (n.routes or []); \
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
    // Who holds a key. `keyFiles` are counted, never read.
    (
        "users.users",
        "v: builtins.listToAttrs (builtins.concatMap (n: let \
         a = v.${n}.openssh.authorizedKeys or {}; keys = a.keys or []; \
         files = builtins.length (a.keyFiles or []); in \
         if keys == [] && files == 0 then [] else \
         [ { name = n; value = { inherit keys; keyFiles = files; }; } ]) (builtins.attrNames v))",
    ),
    // VPNs the operator may come in through.
    ("services.tailscale.enable", "v: v"),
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

/// The option that holds authorised keys, whose values are reduced as they are parsed.
const USERS: &str = "users.users";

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
const HELPERS: &str = r#"
  range = r: { from = r.from; to = r.to; };
  address = a: "${a.address}/${toString a.prefixLength}";
  gateway = g: if g == null then null else
    { address = g.address or null; interface = g.interface or null; metric = g.metric or null; };
  peer = p: { publicKey = p.publicKey or null; endpoint = p.endpoint or null;
    allowedIPs = p.allowedIPs or []; };
  digest = s: if s == null || s == "" then "" else
    "${toString (builtins.stringLength s)} characters, sha256 ${
      builtins.substring 0 12 (builtins.hashString "sha256" s)}";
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
}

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
    for (name, _) in OPTIONS {
        let Some(Value::Object(mut entry)) = all.remove(*name) else {
            return Err(bad());
        };
        let item = match entry.remove("v") {
            Some(v) => Item::Value(if *name == USERS { reduce_keys(&v) } else { v }),
            None if entry.contains_key("absent") => Item::Absent,
            None => Item::Failed,
        };
        items.insert(*name, item);
    }
    Ok(AccessConfig { items })
}

/// Every authorised key line as [`describe_key`] says it.
fn reduce_keys(users: &Value) -> Value {
    let Value::Object(users) = users else {
        return Value::Null;
    };
    let mut out = Map::new();
    for (name, user) in users {
        let keys: Vec<Value> = user
            .get("keys")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|k| Value::String(describe_key(k.as_str().unwrap_or_default())))
            .collect();
        let files = user.get("keyFiles").and_then(Value::as_u64).unwrap_or(0);
        out.insert(
            name.clone(),
            serde_json::json!({ "keys": keys, "keyFiles": files }),
        );
    }
    Value::Object(out)
}

/// The most of a key's comment that is kept.
const COMMENT_CHARS: usize = 40;

/// An `authorized_keys` line as its type, comment and short fingerprint. A line that is not
/// a public key is described by a digest alone: nothing of it is shown, whatever it holds.
#[must_use]
pub fn describe_key(line: &str) -> String {
    let words: Vec<&str> = line.split_ascii_whitespace().collect();
    for (i, pair) in words.windows(2).enumerate() {
        let kind = pair[0];
        let known = ["ssh-ed25519", "ssh-rsa", "ssh-dss"].contains(&kind)
            || kind.starts_with("ecdsa-sha2-")
            || kind.starts_with("sk-ssh-")
            || kind.starts_with("sk-ecdsa-");
        if !known || !kind.bytes().all(|b| b.is_ascii_graphic()) || kind.len() > 64 {
            continue;
        }
        let Ok(blob) = STANDARD.decode(pair[1]) else {
            continue;
        };
        let print: String = STANDARD_NO_PAD
            .encode(Sha256::digest(blob))
            .chars()
            .take(16)
            .collect();
        let comment: String = sanitize_line(&words[i + 2..].join(" "))
            .chars()
            .take(COMMENT_CHARS)
            .collect();
        let options = if i > 0 { " (restricted)" } else { "" };
        // The options before the key (`command=…`) change what it may do, so a change of
        // them must show: by digest, since they may hold anything.
        let prefix = if i > 0 {
            format!(" {}", short_digest(&words[..i].join(" ")))
        } else {
            String::new()
        };
        return format!("{kind} {comment} SHA256:{print}{options}{prefix}");
    }
    format!("unrecognised key entry {}", short_digest(line))
}

fn short_digest(text: &str) -> String {
    let mut out = String::new();
    for b in Sha256::digest(text.as_bytes()).iter().take(6) {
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

/// What differs, and what of it could lock the operator out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccessDiff {
    pub changes: Vec<Change>,
    /// One sentence each, naming what changes.
    pub lockouts: Vec<String>,
    /// Options that could not be evaluated on a side.
    pub unreadable: Vec<String>,
}

/// The most changes kept for the view.
const MAX_CHANGES: usize = 64;
/// The most characters of one shown value.
const MAX_SHOWN: usize = 160;

/// Every difference between `old` (deployed) and `new` (pending), and the lockout rules.
#[must_use]
pub fn compare(old: &AccessConfig, new: &AccessConfig, login: Login<'_>) -> AccessDiff {
    let mut out = AccessDiff::default();
    for (name, _) in OPTIONS {
        let (a, b) = (old.items.get(name), new.items.get(name));
        if a == Some(&Item::Failed) || b == Some(&Item::Failed) {
            out.unreadable.push((*name).to_owned());
            continue;
        }
        if a == b {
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
                if a.get(n) != b.get(n) {
                    out.changes.push(Change {
                        option: clip(&format!("{name}.{n}")),
                        old: a.get(n).map_or_else(|| "none".to_owned(), show),
                        new: b.get(n).map_or_else(|| "none".to_owned(), show),
                    });
                }
            }
        } else {
            let side = |i: Option<&Item>| match i {
                Some(Item::Value(v)) => show(v),
                _ => "not defined".to_owned(),
            };
            out.changes.push(Change {
                option: (*name).to_owned(),
                old: side(a),
                new: side(b),
            });
        }
    }
    let sides = Sides { old, new };
    ssh_off(&sides, &mut out.lockouts);
    port_closed(&sides, login, &mut out.lockouts);
    listen_narrowed(&sides, &mut out.lockouts);
    last_key_removed(&sides, login, &mut out.lockouts);
    password_off_without_keys(&sides, login, &mut out.lockouts);
    login_refused(&sides, login, &mut out.lockouts);
    network_changed(&sides, &mut out.lockouts);
    vpn_changed(&sides, &mut out.lockouts);
    rules_changed(&sides, &mut out.lockouts);
    out.changes.truncate(MAX_CHANGES);
    out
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
    let name = "services.openssh.enable";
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

/// How many keys and key files `user` has; `None` when the users could not be read.
fn keys_of(c: &AccessConfig, user: &str) -> Option<u64> {
    let users = value(c, USERS)?;
    Some(users.get(user).map_or(0, |u| {
        u.get("keys")
            .and_then(Value::as_array)
            .map_or(0, |k| k.len() as u64)
            + u.get("keyFiles").and_then(Value::as_u64).unwrap_or(0)
    }))
}

fn last_key_removed(s: &Sides<'_>, login: Login<'_>, out: &mut Vec<String>) {
    if keys_of(s.old, login.user).is_some_and(|n| n > 0) && keys_of(s.new, login.user) == Some(0) {
        out.push(format!(
            "the last authorised key of {} is removed",
            clip(login.user)
        ));
    }
}

fn setting<'a>(c: &'a AccessConfig, key: &str) -> Option<&'a Value> {
    value(c, "services.openssh.settings")?.get(key)
}

fn password_off_without_keys(s: &Sides<'_>, login: Login<'_>, out: &mut Vec<String>) {
    let off = |c| setting(c, "PasswordAuthentication").and_then(Value::as_bool) == Some(false);
    if setting(s.old, "PasswordAuthentication").is_some()
        && !off(s.old)
        && off(s.new)
        && keys_of(s.new, login.user) == Some(0)
    {
        out.push(format!(
            "password login is turned off and {} has no authorised key",
            clip(login.user)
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
    if value(s.old, "services.openssh.settings").is_none()
        || value(s.new, "services.openssh.settings").is_none()
    {
        return;
    }
    let user = clip(login.user);
    if login.user == "root" {
        let root = |c| setting(c, "PermitRootLogin").and_then(Value::as_str);
        let (was, now) = (root(s.old), root(s.new));
        let shut = matches!(now, Some("no" | "forced-commands-only"));
        let keyless = matches!(now, Some("prohibit-password" | "without-password"))
            && was == Some("yes")
            && keys_of(s.new, login.user) == Some(0);
        if was != now && (shut || keyless) {
            out.push(format!(
                "root may no longer log in (PermitRootLogin {})",
                now.unwrap_or_default()
            ));
        }
    }
    let allowed = |c| {
        let allow = names(setting(c, "AllowUsers"));
        (allow.is_empty() || allow.contains(&login.user) || allow.contains(&"*"))
            && !names(setting(c, "DenyUsers")).contains(&login.user)
    };
    if allowed(s.old) && !allowed(s.new) {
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
        out.push(format!("the network changes: {}", changed.join(", ")));
    }
}

fn vpn_changed(s: &Sides<'_>, out: &mut Vec<String>) {
    let name = "services.tailscale.enable";
    if flag(s.old, name) == Some(true) && !differing(s, &[name]).is_empty() {
        out.push("tailscale is turned off".to_owned());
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

fn rules_changed(s: &Sides<'_>, out: &mut Vec<String>) {
    let changed = differing(
        s,
        &[
            "networking.firewall.extraCommands",
            "networking.firewall.extraInputRules",
            "networking.nftables.enable",
            "networking.nftables.ruleset",
            "networking.nftables.tables",
        ],
    );
    if !changed.is_empty() {
        out.push(format!(
            "hand-written firewall rules change: {}",
            changed.join(", ")
        ));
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
}

/// Whether the state holds a lockout-class change: only a comparison can say so, and it only
/// ever adds a requirement.
#[must_use]
pub const fn is_lockout(state: State<'_>) -> bool {
    matches!(state, State::Compared(d) if !d.lockouts.is_empty())
}

fn unreadable_line(diff: &AccessDiff) -> String {
    format!(
        "cannot compare {}: evaluating it failed",
        diff.unreadable.join(", ")
    )
}

/// What the update dialog says. Nothing only when everything was compared and nothing differs.
#[must_use]
pub fn dialog_lines(state: State<'_>) -> Vec<Notice> {
    let plain = |text| Notice {
        text,
        lockout: false,
    };
    match state {
        State::Checking => vec![plain(
            "checking the access options (ssh, firewall, network)…".to_owned(),
        )],
        State::Cannot(why) => vec![plain(format!("cannot compare the access options: {why}"))],
        State::Compared(diff) => {
            let mut out: Vec<Notice> = diff
                .lockouts
                .iter()
                .map(|l| Notice {
                    text: format!("lockout risk: {l}"),
                    lockout: true,
                })
                .collect();
            if !diff.unreadable.is_empty() {
                out.push(plain(unreadable_line(diff)));
            }
            if diff.lockouts.is_empty() && !diff.changes.is_empty() {
                out.push(plain(format!(
                    "{} access option{} changed (d shows them)",
                    diff.changes.len(),
                    if diff.changes.len() == 1 { "" } else { "s" }
                )));
            }
            out
        }
    }
}

/// The lines of the diff view's "access" section.
#[must_use]
pub fn view_lines(state: State<'_>) -> Vec<String> {
    let State::Compared(diff) = state else {
        return dialog_lines(state).into_iter().map(|n| n.text).collect();
    };
    let mut out: Vec<String> = diff
        .lockouts
        .iter()
        .map(|l| format!("lockout risk: {l}"))
        .collect();
    out.extend(
        diff.changes
            .iter()
            .map(|c| format!("{}: {} → {}", c.option, c.old, c.new)),
    );
    if !diff.unreadable.is_empty() {
        out.push(unreadable_line(diff));
    }
    if out.is_empty() {
        out.push("no change in the compared options".to_owned());
    }
    out
}

#[cfg(test)]
mod tests;
