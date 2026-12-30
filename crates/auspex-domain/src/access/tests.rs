#![expect(
    clippy::assert_is_empty,
    reason = "a failure's message is the input, not the empty list it should have been"
)]

use serde_json::{Value, json};

use super::*;

const LOGIN: Login<'static> = Login {
    user: "root",
    port: 22,
};
/// A real ed25519 public key shape; the blob is any base64.
const KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGZha2VrZXlmYWtla2V5ZmFrZWtleWZha2VrZXk= me@laptop";

/// A machine with ssh on 22, the firewall on and one key for root.
fn base() -> Value {
    let mut all = Map::new();
    for (name, _) in OPTIONS {
        all.insert((*name).to_owned(), json!({ "absent": true }));
    }
    let mut c = Value::Object(all);
    for (name, v) in [
        ("services.openssh.enable", json!(true)),
        ("services.openssh.ports", json!([22])),
        ("services.openssh.listenAddresses", json!([])),
        (
            "services.openssh.settings",
            json!({"PasswordAuthentication": true, "PermitRootLogin": "yes"}),
        ),
        ("networking.firewall.enable", json!(true)),
        ("networking.firewall.allowedTCPPorts", json!([22, 80])),
        ("networking.firewall.allowedTCPPortRanges", json!([])),
        ("networking.firewall.trustedInterfaces", json!(["lo"])),
        ("networking.firewall.interfaces", json!({})),
        ("networking.firewall.extraCommands", json!([])),
        ("networking.nameservers", json!(["9.9.9.9"])),
        ("networking.interfaces", json!({"eth0": {"useDHCP": true}})),
        ("networking.defaultGateway", Value::Null),
        ("users.users", json!({"root": {"keys": [KEY], "files": []}})),
        ("services.tailscale.enable", json!(true)),
        (
            "networking.wireguard.interfaces",
            json!({"wg0": {"ips": ["10.0.0.2/24"]}}),
        ),
    ] {
        c[name] = json!({ "v": v });
    }
    c
}

fn with(changes: &[(&str, Value)]) -> Value {
    let mut c = base();
    for (name, v) in changes {
        c[*name] = json!({ "v": v });
    }
    c
}

fn read(v: &Value) -> AccessConfig {
    parse_config(&v.to_string()).unwrap()
}

fn diff(old: &Value, new: &Value) -> AccessDiff {
    compare(&read(old), &read(new), LOGIN)
}

/// The lockouts of an update of [`base`] by `changes`.
fn lockouts(changes: &[(&str, Value)]) -> Vec<String> {
    diff(&base(), &with(changes)).lockouts
}

#[test]
fn nothing_changed_is_no_change_and_no_line() {
    let d = diff(&base(), &base());
    assert_eq!(d, AccessDiff::default());
    assert!(dialog_lines(State::Compared(&d)).is_empty());
    assert_eq!(
        texts(view_lines(State::Compared(&d))),
        ["no change in the compared options"]
    );
}

#[test]
fn ssh_turned_off_is_a_lockout() {
    assert_eq!(
        lockouts(&[("services.openssh.enable", json!(false))]),
        ["ssh is turned off"]
    );
}

#[test]
fn moving_the_ssh_port_is_a_lockout() {
    let l = lockouts(&[
        ("services.openssh.ports", json!([2222])),
        ("networking.firewall.allowedTCPPorts", json!([2222, 80])),
    ]);
    assert_eq!(l, ["ssh ports 22 → 2222"]);
    // Adding a port takes nothing away.
    assert!(lockouts(&[("services.openssh.ports", json!([22, 2222]))]).is_empty());
}

#[test]
fn a_port_the_firewall_closes_is_a_lockout_and_another_port_is_not() {
    assert_eq!(
        lockouts(&[("networking.firewall.allowedTCPPorts", json!([80]))]),
        ["the firewall no longer allows 22"]
    );
    assert!(lockouts(&[("networking.firewall.allowedTCPPorts", json!([22]))]).is_empty());
    // A range or an interface still counts as allowing it, as far as it goes.
    assert!(
        lockouts(&[
            ("networking.firewall.allowedTCPPorts", json!([80])),
            (
                "networking.firewall.allowedTCPPortRanges",
                json!([{"from": 20, "to": 30}])
            ),
        ])
        .is_empty()
    );
    assert_eq!(
        lockouts(&[
            ("networking.firewall.allowedTCPPorts", json!([80])),
            (
                "networking.firewall.interfaces",
                json!({"tailscale0": {"tcp": [22]}})
            ),
        ]),
        ["the firewall now allows 22 on some interfaces only"]
    );
}

#[test]
fn the_port_auspex_logs_in_on_counts_even_when_sshd_does_not_name_it() {
    // A login port that sshd and the firewall serve on the deployed side only.
    let old = with(&[
        ("services.openssh.ports", json!([22, 2022])),
        ("networking.firewall.allowedTCPPorts", json!([22, 2022])),
    ]);
    let new = with(&[]);
    let d = compare(
        &read(&old),
        &read(&new),
        Login {
            user: "root",
            port: 2022,
        },
    );
    assert_eq!(d.lockouts, ["ssh ports 22, 2022 → 22"]);
}

#[test]
fn turning_the_firewall_on_without_the_ssh_port_is_a_lockout() {
    let off = with(&[
        ("networking.firewall.enable", json!(false)),
        ("networking.firewall.allowedTCPPorts", json!([])),
    ]);
    let on = with(&[("networking.firewall.allowedTCPPorts", json!([]))]);
    assert_eq!(
        diff(&off, &on).lockouts,
        ["the firewall is turned on without ssh port 22"]
    );
    assert!(diff(&off, &base()).lockouts.is_empty());
}

#[test]
fn new_listen_addresses_are_a_lockout() {
    assert_eq!(
        lockouts(&[(
            "services.openssh.listenAddresses",
            json!([{"addr": "10.0.0.1", "port": null}])
        )]),
        ["sshd listens on other addresses"]
    );
}

#[test]
fn removing_the_last_key_of_the_login_user_is_a_lockout() {
    let none = json!({});
    assert_eq!(
        lockouts(&[("users.users", none)]),
        ["the last declared authorised key of root is removed \
             (one kept on the machine is not seen)"]
    );
    // A key file that was there before, unchanged, keeps root in.
    let file = json!({"path": "/nix/store/x-keys"});
    let both = with(&[(
        "users.users",
        json!({"root": {"keys": [KEY], "files": [file]}}),
    )]);
    let only = with(&[(
        "users.users",
        json!({"root": {"keys": [], "files": [file]}}),
    )]);
    assert!(diff(&both, &only).lockouts.is_empty());
    // Another user's key is not the login user's.
    let other = json!({"root": {"keys": [KEY]}, "ann": {"keys": [KEY]}});
    let d = diff(&with(&[("users.users", other)]), &base());
    assert!(d.lockouts.is_empty(), "{d:?}");
    assert_eq!(d.changes[0].option, "users.users.ann");
}

#[test]
fn password_login_off_with_no_key_is_a_lockout() {
    let no_keys = ("users.users", json!({}));
    let off = (
        "services.openssh.settings",
        json!({"PasswordAuthentication": false, "PermitRootLogin": "yes"}),
    );
    let old = with(std::slice::from_ref(&no_keys));
    let new = with(&[no_keys, off.clone()]);
    assert_eq!(
        diff(&old, &new).lockouts,
        [
            "password login is turned off and no authorised key of root is declared: \
             cannot tell whether one is on the machine"
        ]
    );
    // With a key it is only shown.
    assert!(lockouts(&[off]).is_empty());
}

#[test]
fn refusing_the_login_user_is_a_lockout() {
    let settings = |v: Value| [("services.openssh.settings", v)];
    assert_eq!(
        lockouts(&settings(
            json!({"PasswordAuthentication": true, "PermitRootLogin": "no"})
        )),
        ["root may no longer log in (PermitRootLogin no)"]
    );
    assert!(
        lockouts(&settings(
            json!({"PasswordAuthentication": true, "PermitRootLogin": "prohibit-password"})
        ))
        .is_empty()
    );
    assert_eq!(
        lockouts(&settings(
            json!({"PermitRootLogin": "yes", "PasswordAuthentication": true, "AllowUsers": ["ann"]})
        )),
        ["AllowUsers or DenyUsers now shuts out root"]
    );
    assert_eq!(
        lockouts(&settings(
            json!({"PermitRootLogin": "yes", "PasswordAuthentication": true, "AllowGroups": ["wheel"]})
        )),
        ["AllowGroups changes who may log in"]
    );
}

#[test]
fn a_changed_interface_or_gateway_is_a_lockout_and_a_name_server_is_not() {
    assert_eq!(
        lockouts(&[("networking.interfaces", json!({"eth1": {"useDHCP": true}}))]),
        ["the network changes: interfaces"]
    );
    assert_eq!(
        lockouts(&[("networking.defaultGateway", json!({"address": "10.0.0.1"}))]),
        ["the network changes: defaultGateway"]
    );
    let d = diff(
        &base(),
        &with(&[("networking.nameservers", json!(["1.1.1.1"]))]),
    );
    assert!(d.lockouts.is_empty());
    assert_eq!(d.changes[0].old, "[9.9.9.9]");
    assert_eq!(d.changes[0].new, "[1.1.1.1]");
    assert_eq!(
        dialog_lines(State::Compared(&d))[0].text,
        "1 access option changed (d shows them)"
    );
}

#[test]
fn losing_a_vpn_is_a_lockout() {
    assert_eq!(
        lockouts(&[("services.tailscale.enable", json!(false))]),
        ["tailscale is turned off"]
    );
    assert_eq!(
        lockouts(&[("networking.wireguard.interfaces", json!({}))]),
        ["the VPN wg0 changes or goes away"]
    );
    let more = json!({"wg0": {"ips": ["10.0.0.2/24"]}, "wg1": {"ips": []}});
    assert!(lockouts(&[("networking.wireguard.interfaces", more)]).is_empty());
}

#[test]
fn changed_firewall_rules_are_a_lockout() {
    let line = |sha: &str, accept: bool| json!({"sha": sha, "accept": accept});
    let rules =
        |lines: Vec<Value>| with(&[("networking.firewall.extraCommands", Value::Array(lines))]);
    let lockout = ["firewall rules change: extraCommands"];
    let old = rules(vec![line("a", false), line("b", true)]);
    // A rule that does not only accept is added, or a line is removed.
    let dropping = rules(vec![line("a", false), line("b", true), line("c", false)]);
    assert_eq!(diff(&old, &dropping).lockouts, lockout);
    assert_eq!(diff(&old, &rules(vec![line("a", false)])).lockouts, lockout);
    // Accept rules added among the others, as an exporter's `openFirewall` does.
    let added = diff(
        &old,
        &rules(vec![line("a", false), line("x", true), line("b", true)]),
    );
    assert!(added.lockouts.is_empty(), "{added:?}");
    assert_eq!(
        added.warnings,
        ["firewall accept rules are added: extraCommands"]
    );
    assert_eq!(added.changes[0].old, "2 lines");
    assert_eq!(added.changes[0].new, "3 lines");
}

#[test]
fn an_option_that_failed_is_never_no_change_and_fires_no_rule() {
    let mut new = base();
    new["services.openssh.enable"] = json!({ "failed": true });
    new["users.users"] = json!({ "failed": true });
    let d = diff(&base(), &new);
    assert_eq!(d.unreadable, ["services.openssh.enable", "users.users"]);
    assert!(d.lockouts.is_empty(), "{d:?}");
    let lines = dialog_lines(State::Compared(&d));
    assert_eq!(
        lines[0].text,
        "cannot compare services.openssh.enable, users.users: evaluating or reading it failed"
    );
    assert!(
        !texts(view_lines(State::Compared(&d)))
            .contains(&"no change in the compared options".to_owned())
    );
}

#[test]
fn an_option_that_does_not_exist_on_one_side_is_shown() {
    let mut new = base();
    new["services.tailscale.enable"] = json!({ "absent": true });
    let d = diff(&base(), &new);
    assert_eq!(d.changes[0].new, "not defined");
    assert_eq!(d.lockouts, ["tailscale is turned off"]);
}

#[test]
fn cannot_and_checking_are_plain_lines_and_never_a_lockout() {
    for state in [State::Checking, State::Cannot("why")] {
        assert!(!is_lockout(state));
        let lines = dialog_lines(state);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].lockout);
    }
}

#[test]
fn a_key_is_its_type_comment_and_fingerprint() {
    let shown = describe_key(KEY);
    assert!(
        shown.starts_with("ssh-ed25519 me@laptop SHA256:"),
        "{shown}"
    );
    assert!(!shown.contains("AAAAC3"), "{shown}");
    let restricted = describe_key(&format!("command=\"secret-thing\" {KEY}"));
    assert!(restricted.contains("(restricted)"), "{restricted}");
    assert!(!restricted.contains("secret-thing"), "{restricted}");
}

#[test]
fn a_private_key_pasted_where_a_key_belongs_is_not_shown() {
    let private = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n";
    let users = json!({"root": {"keys": [private], "files": []}});
    let d = diff(&base(), &with(&[("users.users", users)]));
    let text = format!("{d:?} {:?}", view_lines(State::Compared(&d)));
    assert!(!text.contains("b3Blbn"), "{text}");
    assert!(!text.contains("PRIVATE"), "{text}");
    assert!(text.contains("unrecognised key entry"), "{text}");
}

#[test]
fn hostile_values_are_sanitised_and_bounded() {
    let hostile = format!("\u{1b}[2J\n{}\u{202e}", "x".repeat(10_000));
    let d = diff(
        &base(),
        &with(&[
            ("networking.nameservers", json!([hostile])),
            (
                "networking.interfaces",
                json!({ hostile: {"useDHCP": true} }),
            ),
        ]),
    );
    for c in &d.changes {
        for text in [&c.option, &c.old, &c.new] {
            assert!(text.chars().count() <= 160, "{}", text.len());
            assert!(!text.contains(['\u{1b}', '\n', '\u{202e}']), "{text:?}");
        }
    }
}

#[test]
fn a_change_past_the_shown_length_is_still_a_change() {
    let long = "x".repeat(500);
    let old = with(&[("networking.nameservers", json!([format!("{long}a")]))]);
    let new = with(&[("networking.nameservers", json!([format!("{long}b")]))]);
    assert_eq!(diff(&old, &new).changes.len(), 1);
}

#[test]
fn an_answer_of_another_shape_is_refused_without_quoting_it() {
    for text in ["", "null", "{}", "[1]", "secret"] {
        let why = parse_config(text).unwrap_err();
        assert!(!why.contains("secret"));
    }
}

#[test]
fn the_nix_function_names_every_option_and_nothing_secret() {
    let apply = nix_apply();
    for (name, _) in OPTIONS {
        assert!(apply.contains(&format!("\"{name}\" = get")), "{name}");
    }
    for secret in [
        "privateKey",
        "password",
        "presharedKey",
        "passwordFile",
        "privateKeyFile",
        "hashedPassword",
    ] {
        assert!(!apply.contains(secret), "{secret}");
    }
}

const OTHER_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIG90aGVya2V5b3RoZXJrZXlvdGhlcmtleW90aGVyaw== you@desk";

fn root(keys: &[&str], files: &Value) -> Value {
    with(&[(
        "users.users",
        json!({"root": {"keys": keys, "files": files}}),
    )])
}

#[test]
fn a_replaced_key_is_a_lockout_and_one_of_several_is_a_warning() {
    let one = root(&[KEY], &json!([]));
    let d = diff(&one, &root(&[OTHER_KEY], &json!([])));
    assert_eq!(d.lockouts, ["none of root's old authorised keys is kept"]);
    let two = root(&[KEY, OTHER_KEY], &json!([]));
    let d = diff(&two, &one);
    assert!(d.lockouts.is_empty(), "{d:?}");
    assert_eq!(d.warnings, ["1 of root's 2 authorised keys removed"]);
    assert_eq!(dialog_lines(State::Compared(&d))[0].text, d.warnings[0]);
    // Another comment is the same key; a `command=` before it is not.
    let renamed = KEY.replace("me@laptop", "new-name");
    assert!(
        diff(&one, &root(&[&renamed], &json!([])))
            .lockouts
            .is_empty()
    );
    let forced = format!("command=\"/bin/false\" {KEY}");
    assert_eq!(diff(&one, &root(&[&forced], &json!([]))).lockouts.len(), 1);
}

#[test]
fn a_key_file_is_told_by_its_contents_and_one_not_read_is_unreadable() {
    let file = |id: &str| json!([{"keys": [id]}]);
    let d = diff(&root(&[], &file("aaaa")), &root(&[], &file("bbbb")));
    assert_eq!(d.lockouts, ["none of root's old authorised keys is kept"]);
    assert_eq!(d.changes[0].old, "{keys: [1 from key files]}");
    assert_eq!(d.changes[0].new, "changed ({keys: [1 from key files]})");
    // A key added to the only file takes nothing away.
    let more = root(&[], &json!([{"keys": ["aaaa", "bbbb"]}]));
    let d = diff(&root(&[], &file("aaaa")), &more);
    assert!(d.lockouts.is_empty() && d.warnings.is_empty(), "{d:?}");
    let unread = root(&[KEY], &json!([{"unread": "/etc/keys"}]));
    let d = diff(&unread, &unread);
    assert!(d.changes.is_empty());
    assert_eq!(d.unreadable, ["the key files of root"]);
    assert!(
        !texts(view_lines(State::Compared(&d)))
            .contains(&"no change in the compared options".to_owned())
    );
}

fn settings(v: &Value) -> Value {
    let mut all = json!({"PasswordAuthentication": true, "PermitRootLogin": "yes"});
    for (k, v) in v.as_object().unwrap() {
        all[k] = v.clone();
    }
    with(&[("services.openssh.settings", all)])
}

#[test]
fn what_sshd_does_with_keys_is_a_lockout() {
    let one = |new: Value| diff(&settings(&json!({})), &settings(&new)).lockouts;
    assert_eq!(
        one(json!({"PubkeyAuthentication": false})),
        ["public key login is turned off"]
    );
    assert_eq!(
        one(json!({"AuthenticationMethods": "publickey,password"})),
        ["AuthenticationMethods changes: cannot tell whether root may still log in"]
    );
    assert!(one(json!({"AuthenticationMethods": "any"})).is_empty());
    let looks = ["where sshd looks for authorised keys changes"];
    assert_eq!(one(json!({"AuthorizedKeysFile": "/nowhere"})), looks);
    assert_eq!(
        lockouts(&[(
            "services.openssh.authorizedKeysFiles",
            json!({"len": 3, "sha": "a"})
        )]),
        looks
    );
    assert_eq!(
        lockouts(&[(
            "services.openssh.extraConfig",
            json!({"rules": {"len": 40, "sha": "a"}, "banner": ""})
        )]),
        ["sshd's extraConfig changes: cannot tell whether root may still log in"]
    );
}

#[test]
fn either_way_of_taking_a_password_counts() {
    let keyless = |v: Value| {
        let mut c = settings(&v);
        c["users.users"] = json!({ "v": {} });
        c
    };
    let kbd = keyless(json!({"PasswordAuthentication": false}));
    let none =
        keyless(json!({"PasswordAuthentication": false, "KbdInteractiveAuthentication": false}));
    assert_eq!(
        diff(&kbd, &none).lockouts,
        [
            "password login is turned off and no authorised key of root is declared: \
             cannot tell whether one is on the machine"
        ]
    );
}

#[test]
fn a_pattern_in_who_may_log_in_is_not_guessed_at() {
    let may = |old: Value, new: Value| diff(&settings(&old), &settings(&new)).lockouts;
    let cannot =
        ["cannot tell whether root may still log in (AllowUsers or DenyUsers has a pattern)"];
    assert_eq!(
        may(
            json!({"AllowUsers": ["root@10.*"]}),
            json!({"AllowUsers": ["root@192.*"]})
        ),
        cannot
    );
    assert_eq!(may(json!({}), json!({"DenyUsers": ["ro?t"]})), cannot);
    assert!(
        may(
            json!({"AllowUsers": ["a*"]}),
            json!({"AllowUsers": ["root", "a*"]})
        )
        .is_empty()
    );
    assert_eq!(
        may(json!({}), json!({"DenyGroups": ["wheel"]})),
        ["DenyGroups changes who may log in"]
    );
}

/// The parts of the firewall's scope and of the network that no other test would miss.
#[test]
fn trusted_interfaces_ranges_and_every_network_option_count() {
    let closed = ("networking.firewall.allowedTCPPorts", json!([80]));
    let some = ["the firewall now allows 22 on some interfaces only"];
    assert_eq!(
        lockouts(&[
            closed.clone(),
            (
                "networking.firewall.trustedInterfaces",
                json!(["lo", "eth9"])
            )
        ]),
        some
    );
    assert_eq!(
        lockouts(&[
            closed,
            (
                "networking.firewall.interfaces",
                json!({"eth9": {"tcp": [], "tcpRanges": [{"from": 20, "to": 30}]}})
            )
        ]),
        some
    );
    for name in [
        "networking.defaultGateway6",
        "networking.useDHCP",
        "networking.networkmanager.enable",
        "systemd.network.enable",
        "systemd.network.networks",
        "systemd.network.netdevs",
    ] {
        assert_eq!(lockouts(&[(name, json!({"x": 1}))]).len(), 1, "{name}");
    }
}

#[test]
fn losing_any_of_the_vpns_is_a_lockout() {
    let tunnel = json!({"wg1": {"address": ["10.1.0.1/24"]}});
    let old = with(&[
        ("networking.wg-quick.interfaces", tunnel),
        ("services.zerotierone.enable", json!(true)),
        ("services.zerotierone.joinNetworks", json!(["abc"])),
    ]);
    let new = with(&[
        ("networking.wg-quick.interfaces", json!({})),
        ("services.zerotierone.enable", json!(false)),
        ("services.zerotierone.joinNetworks", json!([])),
    ]);
    assert_eq!(
        diff(&old, &new).lockouts,
        [
            "zerotier is turned off",
            "a zerotier network is left",
            "the VPN wg1 changes or goes away"
        ]
    );
}

#[test]
fn a_digest_is_never_shown() {
    let rules = |sha: &str| {
        with(&[(
            "networking.nftables.ruleset",
            json!({"len": 12, "sha": sha}),
        )])
    };
    let d = diff(&rules("deadbeef01"), &rules("cafebabe02"));
    let said = texts(view_lines(State::Compared(&d))).join("\n");
    assert!(
        said.contains("networking.nftables.ruleset: 12 characters → changed (12 characters)"),
        "{said}"
    );
    assert!(
        !said.contains("deadbeef") && !said.contains("cafebabe"),
        "{said}"
    );
    let odd = describe_key("command=\"x\" nonsense");
    assert_eq!(odd, "unrecognised key entry (20 characters)");
}

#[test]
fn a_side_without_the_ssh_option_cannot_be_compared() {
    let mut none = base();
    none["services.openssh.enable"] = json!({ "absent": true });
    assert!(read(&none).cannot().is_some());
    assert!(read(&base()).cannot().is_none());
}

#[test]
fn a_key_is_the_same_key_wherever_it_is_written() {
    let inline = root(&[KEY], &json!([]));
    let filed = root(&[], &json!([{"keys": [key_entry(KEY).0]}]));
    for (old, new) in [(&inline, &filed), (&filed, &inline)] {
        let d = diff(old, new);
        assert_eq!(d, AccessDiff::default());
    }
    // A comment that changes inline is shown and nothing more; one string may hold many lines.
    let renamed = KEY.replace("me@laptop", "new-name");
    let many = format!("# mine\n\n  {renamed}  \n");
    let d = diff(&inline, &root(&[&many], &json!([])));
    assert_eq!(d.changes[0].option, "users.users.root");
    assert!(d.lockouts.is_empty() && d.warnings.is_empty(), "{d:?}");
}

#[test]
fn a_banner_of_ones_own_is_only_shown() {
    let extra = |banner: &str| {
        let rules = json!({"len": 4, "sha": "a"});
        with(&[(
            "services.openssh.extraConfig",
            json!({"rules": rules, "banner": banner}),
        )])
    };
    let d = diff(&extra(""), &extra("b"));
    assert!(d.lockouts.is_empty(), "{d:?}");
    assert_eq!(d.changes.len(), 1);
}

fn accept(sha: &str, port: u64) -> Value {
    json!({"sha": sha, "accept": true, "from": port, "to": port})
}

#[test]
fn an_accept_rule_that_goes_is_a_warning_unless_its_port_is_a_way_in() {
    for name in [
        "networking.firewall.extraCommands",
        "networking.firewall.extraInputRules",
    ] {
        let rules = |lines: &[Value]| {
            let mut c = with(&[(name, json!(lines))]);
            c["networking.wireguard.interfaces"] = json!({"v": {"wg0": {"listenPort": 51820}}});
            c
        };
        let short = name.rsplit('.').next().unwrap();
        let drop = json!({"sha": "d", "accept": false});
        let old = rules(&[accept("e", 9100), drop.clone()]);
        // Turned off, or moved to another port.
        for new in [
            rules(std::slice::from_ref(&drop)),
            rules(&[accept("f", 9200), drop.clone()]),
        ] {
            let d = diff(&old, &new);
            assert!(d.lockouts.is_empty(), "{d:?}");
            assert_eq!(
                d.warnings,
                [format!("firewall accept rules change: {short}")]
            );
        }
        // sshd's port, the VPN's own, a range that holds one, and a rule that names none.
        for gone in [
            accept("e", 22),
            accept("e", 51820),
            json!({"sha": "e", "accept": true, "from": 20, "to": 30}),
            json!({"sha": "e", "accept": true}),
        ] {
            let d = diff(
                &rules(&[gone.clone(), drop.clone()]),
                &rules(std::slice::from_ref(&drop)),
            );
            assert_eq!(d.lockouts.len(), 1, "{gone}");
        }
        // Moved below the drop: not the same rules.
        let below = rules(&[drop, accept("e", 9100)]);
        assert_eq!(diff(&old, &below).lockouts.len(), 1);
    }
}

#[test]
fn a_reverse_path_filter_that_gets_strict_is_a_lockout() {
    let name = "networking.firewall.checkReversePath";
    let at = |v: Value| with(&[(name, v)]);
    for new in [json!(true), json!("strict")] {
        assert_eq!(
            diff(&at(json!(false)), &at(new)).lockouts,
            ["reverse path filtering becomes strict"]
        );
    }
    assert!(
        diff(&at(json!(false)), &at(json!("loose")))
            .lockouts
            .is_empty()
    );
    assert!(
        diff(&at(json!(true)), &at(json!("strict")))
            .lockouts
            .is_empty()
    );
    let name = "networking.firewall.extraReversePathFilterRules";
    let l = lockouts(&[(name, json!([{"sha": "a", "accept": false}]))]);
    assert_eq!(l, ["firewall rules change: extraReversePathFilterRules"]);
}

#[test]
fn a_way_in_that_is_forwarded_elsewhere_is_a_lockout() {
    let to = |port: Value, proto: &str| {
        let entry = json!({"sourcePort": port, "destination": "10.0.0.9:22", "proto": proto});
        with(&[("networking.nat.forwardPorts", json!([entry]))])
    };
    let none = with(&[("networking.nat.forwardPorts", json!([]))]);
    for port in [json!(22), json!("20:30"), json!("odd")] {
        assert_eq!(
            diff(&none, &to(port.clone(), "tcp")).lockouts,
            ["a port you may come in on is forwarded elsewhere"],
            "{port}"
        );
    }
    for new in [to(json!(8080), "tcp"), to(json!(22), "udp")] {
        let d = diff(&none, &new);
        assert!(d.lockouts.is_empty(), "{d:?}");
        assert_eq!(d.warnings, ["port forwarding changes"]);
    }
    // One that goes takes nothing away.
    assert!(diff(&to(json!(22), "tcp"), &none).lockouts.is_empty());
}

/// The port auspex logs in on may be another than sshd's (a forward, a `Match`).
#[test]
fn an_accept_rule_for_the_login_port_is_a_way_in() {
    let name = "networking.firewall.extraCommands";
    let old = with(&[(name, json!([accept("e", 2022)]))]);
    let new = with(&[(name, json!([]))]);
    let login = Login {
        user: "root",
        port: 2022,
    };
    assert_eq!(compare(&read(&old), &read(&new), login).lockouts.len(), 1);
    assert!(diff(&old, &new).lockouts.is_empty());
}

fn texts(lines: Vec<Notice>) -> Vec<String> {
    lines.into_iter().map(|n| n.text).collect()
}

#[test]
fn changes_past_the_cap_are_still_counted() {
    let users: serde_json::Map<String, Value> = (0..70)
        .map(|i| (format!("u{i:02}"), json!({"keys": [KEY]})))
        // Root keeps its key: the count is said only where nothing is a lockout.
        .chain([("root".to_owned(), json!({"keys": [KEY], "files": []}))])
        .collect();
    let d = diff(&base(), &with(&[("users.users", Value::Object(users))]));
    let total = d.changes.len() + d.more;
    assert_eq!((d.changes.len(), d.more > 0), (64, true));
    let dialog = texts(dialog_lines(State::Compared(&d)));
    let said = format!("{total} access options changed (d shows them)");
    assert!(dialog.contains(&said), "{dialog:?}");
    let view = texts(view_lines(State::Compared(&d)));
    assert!(view.contains(&format!("and {} more", d.more)), "{view:?}");
}

#[test]
fn a_key_that_may_be_on_the_machine_is_not_said_to_be_missing() {
    let old = with(&[(
        "services.openssh.settings",
        json!({"PermitRootLogin": "yes"}),
    )]);
    let new = with(&[
        (
            "services.openssh.settings",
            json!({"PermitRootLogin": "prohibit-password"}),
        ),
        ("users.users", json!({})),
    ]);
    let said = diff(&old, &new).lockouts.join("\n");
    assert!(
        said.contains("cannot tell whether root may still log in"),
        "{said}"
    );
}
