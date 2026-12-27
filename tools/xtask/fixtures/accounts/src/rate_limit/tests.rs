use std::time::{Duration, Instant};

use super::*;

fn email(raw: &str) -> crate::email::CanonicalEmail {
    crate::email::canonicalize(raw).unwrap()
}

/// Limits whose buckets cannot refill during this test.
///
/// Every test here that asserts exhaustion counts on the burst it configured: a refill is a
/// wall-clock event, and a loaded runner is enough to produce one. Production keeps the real
/// periods; this is the same knob `accounts::testing::rate_limit()` uses.
fn no_refill(config: &Config) -> Config {
    Config {
        period_multiplier: 86_400,
        ..config.clone()
    }
}

#[test]
fn admission_operations_and_axes_are_independent() {
    let config = Config {
        login_ip: 1,
        register_ip: 1,
        register_email: 1,
        verify_ip: 1,
        verify_email: 1,
        refresh_ip: 1,
        replace_email: 1,
        notice_email: 1,
        change_password_ip: 1,
        reset_request_ip: 1,
        reset_request_email: 1,
        reset_ip: 1,
        reset_email: 1,
        ..Config::default()
    };
    let limiter = Limiter::new(&no_refill(&config)).unwrap();
    let ip = "192.0.2.1".parse().unwrap();
    for operation in [
        Operation::Login,
        Operation::Register,
        Operation::VerifyEmail,
        Operation::Refresh,
        Operation::ChangePassword,
        Operation::ResetRequest,
        Operation::ResetPassword,
    ] {
        assert!(limiter.check_ip(operation, ip));
        assert!(!limiter.check_ip(operation, ip));
        assert!(limiter.check_ip(operation, "192.0.2.2".parse().unwrap()));
    }
    for operation in [
        Operation::Register,
        Operation::VerifyEmail,
        Operation::Notice,
        Operation::ResetRequest,
        Operation::ResetPassword,
    ] {
        assert!(limiter.check_email(operation, &email(" Owner@Example.COM ")));
        assert!(!limiter.check_email(operation, &email("owner@example.com")));
        assert!(limiter.check_email(operation, &email("other@example.com")));
    }
    let user = uuid::Uuid::now_v7();
    assert!(limiter.check_replacement(user));
    assert!(!limiter.check_replacement(user));
    assert!(limiter.check_replacement(uuid::Uuid::now_v7()));
}

fn forwarded(headers: &[&str], hops: usize) -> Result<IpAddr, InvalidForwardedFor> {
    client_ip(
        "192.0.2.1".parse().unwrap(),
        headers.iter().map(|value| value.as_bytes()),
        hops,
    )
}

#[test]
fn only_the_trusted_suffix_is_parsed_across_header_lines() {
    assert_eq!(
        forwarded(&["garbage"], 0).unwrap(),
        "192.0.2.1".parse::<IpAddr>().unwrap()
    );
    for headers in [
        vec!["junk, 198.51.100.1, 203.0.113.2"],
        vec!["junk", "198.51.100.1", "203.0.113.2"],
    ] {
        assert_eq!(
            forwarded(&headers, 1).unwrap(),
            "203.0.113.2".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            forwarded(&headers, 2).unwrap(),
            "198.51.100.1".parse::<IpAddr>().unwrap()
        );
        assert!(forwarded(&headers, 3).is_err());
    }
    for headers in [
        vec![],
        vec![""],
        vec!["203.0.113.2,"],
        vec!["fe80::1%eth0"],
        vec!["001.002.003.004"],
    ] {
        assert!(forwarded(&headers, 1).is_err());
    }
    assert!(forwarded(&["203.0.113.2"], 2).is_err());
    assert_eq!(
        forwarded(&["[2001:db8::8]"], 1).unwrap(),
        "2001:db8::8".parse::<IpAddr>().unwrap()
    );
    assert_eq!(
        forwarded(&["[2001:db8::8]:443"], 1).unwrap(),
        "2001:db8::8".parse::<IpAddr>().unwrap()
    );
    assert_eq!(
        forwarded(&["198.51.100.61:443"], 1).unwrap(),
        "198.51.100.61".parse::<IpAddr>().unwrap()
    );
    let invalid_prefix = b"\xff, 203.0.113.2";
    assert!(
        client_ip(
            "192.0.2.1".parse().unwrap(),
            [invalid_prefix.as_slice()].into_iter(),
            1
        )
        .is_ok()
    );
}

#[test]
fn ipv6_networks_and_ipv4_mapped_addresses_share_every_ip_budget() {
    let config = Config {
        login_ip: 1,
        register_ip: 1,
        verify_ip: 1,
        refresh_ip: 1,
        ..Config::default()
    };
    let limiter = Limiter::new(&no_refill(&config)).unwrap();
    for operation in [
        Operation::Login,
        Operation::Register,
        Operation::VerifyEmail,
        Operation::Refresh,
    ] {
        assert!(limiter.check_ip(operation, "2001:db8:1:2::1".parse().unwrap()));
        assert!(!limiter.check_ip(operation, "2001:db8:1:2::ffff".parse().unwrap()));
        assert!(limiter.check_ip(operation, "2001:db8:1:3::1".parse().unwrap()));
        assert!(limiter.check_ip(operation, "::ffff:192.0.2.1".parse().unwrap()));
        assert!(!limiter.check_ip(operation, "192.0.2.1".parse().unwrap()));
    }
    let wide = Limiter::new(&no_refill(&Config {
        register_ip: 1,
        ipv6_prefix_length: 48,
        ..Config::default()
    }))
    .unwrap();
    assert!(wide.check_ip(Operation::Register, "2001:db8:1:2::1".parse().unwrap()));
    assert!(!wide.check_ip(Operation::Register, "2001:db8:1:3::1".parse().unwrap()));
}

#[test]
fn flooding_keys_is_bounded_and_preserves_active_debt() {
    let config = Config {
        max_keys: 2,
        register_email: 1,
        register_overflow: 2,
        ..Config::default()
    };
    let limiter = Limiter::new(&no_refill(&config)).unwrap();
    for name in ["first", "second", "overflow1", "overflow2"] {
        assert!(limiter.check_email(Operation::Register, &email(&format!("{name}@example.com"))));
    }
    for n in 0..10_000 {
        assert!(!limiter.check_email(
            Operation::Register,
            &email(&format!("flood{n}@example.com"))
        ));
    }
    let budget = limiter.budgets[Operation::Register.index()].lock().unwrap();
    let bucket = budget.email.as_ref().unwrap();
    assert_eq!(bucket.slots.len(), 2);
    assert_eq!(bucket.debt_keys(), 2);
    drop(budget);
    assert!(!limiter.check_email(Operation::Register, &email("first@example.com")));
    assert!(limiter.check_email(Operation::VerifyEmail, &email("first@example.com")));
}

#[test]
fn fully_refilled_slots_are_reclaimed_before_overflow_and_periodically() {
    let mut bucket = Bucket::new(1000, Duration::from_secs(60), 1);
    let overflow = RateLimiter::direct(quota(1, Duration::from_secs(60)));
    assert!(bucket.check(crate::sha256(b"first"), &overflow));
    assert!(overflow.check().is_ok());
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        bucket.check(crate::sha256(b"second"), &overflow),
        "full slot reclaimed before overflow"
    );
    assert_eq!(bucket.slots.len(), 1);
    std::thread::sleep(Duration::from_millis(100));
    bucket.swept = Instant::now().checked_sub(Duration::from_secs(61)).unwrap();
    assert!(bucket.check(crate::sha256(b"third"), &overflow));
    assert_eq!(bucket.slots.len(), 1);
    assert_eq!(bucket.debt_keys(), 1);
}

#[test]
fn refused_logins_are_network_scoped_with_an_hourly_backstop() {
    let limiter = Limiter::new(&no_refill(&Config {
        login_failed_email: 6,
        ..Config::default()
    }))
    .unwrap();
    let address = email("owner@example.com");
    let attacker = "2001:db8:1:2::1".parse().unwrap();
    for _ in 0..10 {
        limiter
            .begin_login(&address, attacker)
            .unwrap()
            .session_issued();
    }
    for _ in 0..5 {
        drop(limiter.begin_login(&address, attacker).unwrap());
    }
    assert!(
        limiter
            .begin_login(&address, "2001:db8:1:2::2".parse().unwrap())
            .is_none()
    );
    let owner = "198.51.100.1".parse().unwrap();
    limiter
        .begin_login(&address, owner)
        .unwrap()
        .session_issued();
    drop(limiter.begin_login(&address, owner).unwrap());
    assert!(
        limiter
            .begin_login(&address, "192.0.2.99".parse().unwrap())
            .is_none()
    );
    assert!(
        limiter
            .begin_login(&email("someone-else@example.com"), owner)
            .is_some()
    );
}

#[test]
fn in_flight_guesses_reserve_both_budgets_and_only_sessions_release_them() {
    let limiter = Limiter::new(&no_refill(&Config {
        login_failed_network: 2,
        login_failed_email: 3,
        ..Config::default()
    }))
    .unwrap();
    let address = email("owner@example.com");
    let ip = "192.0.2.1".parse().unwrap();
    let first = limiter.begin_login(&address, ip).unwrap();
    let second = limiter.begin_login(&address, ip).unwrap();
    assert!(limiter.begin_login(&address, ip).is_none());
    drop(first);
    assert!(
        limiter.begin_login(&address, ip).is_none(),
        "cancellation spends capacity"
    );
    second.session_issued();
    limiter.begin_login(&address, ip).unwrap().session_issued();
    drop(limiter.begin_login(&address, ip).unwrap());
    assert!(limiter.begin_login(&address, ip).is_none());
    let other = "192.0.2.2".parse().unwrap();
    let last = limiter.begin_login(&address, other).unwrap();
    assert!(
        limiter
            .begin_login(&address, "192.0.2.3".parse().unwrap())
            .is_none()
    );
    last.session_issued();
    drop(limiter.begin_login(&address, other).unwrap());
    assert!(
        limiter
            .begin_login(&address, "192.0.2.3".parse().unwrap())
            .is_none()
    );
}

#[test]
fn failure_budget_overflow_is_bounded_without_resetting_existing_failures() {
    let limiter = Limiter::new(&no_refill(&Config {
        max_keys: 2,
        login_failed_network: 1,
        login_failed_email: 1,
        login_failed_network_overflow: 1,
        login_failed_email_overflow: 1,
        ..Config::default()
    }))
    .unwrap();
    let ip = "192.0.2.1".parse().unwrap();
    for name in ["first", "second", "overflow"] {
        drop(
            limiter
                .begin_login(&email(&format!("{name}@example.com")), ip)
                .unwrap(),
        );
    }
    for n in 0..100 {
        assert!(
            limiter
                .begin_login(&email(&format!("flood{n}@example.com")), ip)
                .is_none()
        );
    }
    assert!(
        limiter
            .begin_login(&email("first@example.com"), ip)
            .is_none()
    );
}

#[test]
fn config_rejects_unknown_fields_zero_quotas_and_invalid_prefixes() {
    assert!(serde_json::from_value::<Config>(serde_json::json!({"login_unknown": 1})).is_err());
    assert!(serde_json::from_value::<Config>(serde_json::json!({"login_email": 1})).is_err());
    // A test knob, not a setting: a configuration file naming it is unknown, not ignored.
    assert!(
        serde_json::from_value::<Config>(serde_json::json!({"period_multiplier": 2})).is_err(),
        "a deployment must not be able to stretch its own rate-limit periods"
    );
    assert_eq!(Config::default().period_multiplier, 1);
    for config in [
        Config {
            period_multiplier: 0,
            ..Config::default()
        },
        Config {
            period_multiplier: 86_401,
            ..Config::default()
        },
        Config {
            trusted_proxy_hops: 17,
            ..Config::default()
        },
        Config {
            ipv6_prefix_length: 129,
            ..Config::default()
        },
        Config {
            max_keys: 0,
            ..Config::default()
        },
        Config {
            max_keys: 10_001,
            ..Config::default()
        },
        Config {
            login_failed_network: 0,
            ..Config::default()
        },
        Config {
            login_failed_email: 0,
            ..Config::default()
        },
        Config {
            notice_email: 0,
            ..Config::default()
        },
        Config {
            change_password_ip: 0,
            ..Config::default()
        },
        Config {
            change_password_ip: 60_001,
            ..Config::default()
        },
        Config {
            change_password_overflow: 0,
            ..Config::default()
        },
        Config {
            change_password_overflow: 60_001,
            ..Config::default()
        },
    ] {
        assert!(config.validate().is_err());
    }
}

#[test]
fn the_change_password_fields_are_bounded_named_and_default_to_ten_a_minute() {
    let defaults = Config::default();
    assert_eq!(
        (
            defaults.change_password_ip,
            defaults.change_password_overflow
        ),
        (10, 10)
    );
    for (field, value, accepted) in [
        ("change_password_ip", 1, true),
        ("change_password_ip", 60_000, true),
        ("change_password_ip", 60_001, false),
        ("change_password_overflow", 1, true),
        ("change_password_overflow", 60_000, true),
        ("change_password_overflow", 0, false),
    ] {
        let config: Config =
            serde_json::from_value(serde_json::json!({ field: value })).expect("a known field");
        let checked = config.validate();
        assert_eq!(checked.is_ok(), accepted, "{field} = {value}");
        if let Err(error) = checked {
            assert!(
                error
                    .to_string()
                    .contains(&format!("auth.rate_limit.{field}")),
                "{error}"
            );
        }
    }
    assert!(
        serde_json::from_value::<Config>(serde_json::json!({"change_password_email": 1})).is_err(),
        "the email side of a change is the login failure pair, not a field of its own"
    );
}

#[test]
fn change_password_admission_is_by_network_only() {
    // Its password guesses are charged to the login failure pair (`begin_login`); there is no
    // email axis of its own to fill.
    let limiter = Limiter::new(&Config {
        change_password_ip: 1,
        ..Config::default()
    })
    .unwrap();
    assert!(!limiter.check_email(Operation::ChangePassword, &email("owner@example.com")));
    assert!(limiter.check_ip(
        Operation::ChangePassword,
        "2001:db8:1:2::1".parse().unwrap()
    ));
    assert!(
        !limiter.check_ip(
            Operation::ChangePassword,
            "2001:db8:1:2::2".parse().unwrap()
        ),
        "one /64, one budget"
    );
    assert!(limiter.check_ip(Operation::Login, "2001:db8:1:2::1".parse().unwrap()));
}

#[test]
fn the_default_hourly_backstop_caps_one_hundred_distributed_failures() {
    let limiter = Limiter::new(&no_refill(&Config::default())).unwrap();
    let address = email("owner@example.test");
    for host in 1..=100 {
        let ip = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, host));
        drop(limiter.begin_login(&address, ip).unwrap());
    }
    assert!(
        limiter
            .begin_login(&address, "203.0.113.200".parse().unwrap())
            .is_none()
    );
}

#[test]
fn a_repeating_overflow_network_does_not_rescan_a_saturated_table() {
    let mut bucket = Bucket::new(1, Duration::from_secs(3600), 10_000);
    let overflow = RateLimiter::direct(quota(1, Duration::from_secs(3600)));
    for network in 0_u32..10_000 {
        assert!(bucket.check(crate::sha256(&network.to_be_bytes()), &overflow));
    }
    let outside = crate::sha256(b"outside-network");
    assert!(bucket.check(outside, &overflow));
    assert_eq!(bucket.reclaim_scans, 1);
    // Even a due periodic sweep must respect the cached full-refill deadline.
    bucket.swept = Instant::now().checked_sub(Duration::from_secs(61)).unwrap();
    for _ in 0..128 {
        assert!(!bucket.check(outside, &overflow));
    }
    assert_eq!(
        bucket.reclaim_scans, 1,
        "no bucket can have fully refilled yet"
    );
    assert_eq!(bucket.slots.len(), 10_000);
    assert_eq!(bucket.debt_keys(), 10_000);
}

#[test]
fn unpinning_a_full_slot_rearms_reclamation_without_a_periodic_sweep() {
    let mut bucket = Bucket::new(1, Duration::from_secs(3600), 1);
    let first = crate::sha256(b"first");
    let outside = crate::sha256(b"outside");
    assert!(bucket.locate(first));
    bucket.reserve(first);
    assert!(!bucket.locate(outside));
    assert_eq!(bucket.reclaim_scans, 1);
    assert!(!bucket.locate(outside));
    assert_eq!(bucket.reclaim_scans, 1);
    bucket.finish(first, false);
    assert!(bucket.locate(outside));
    assert_eq!(bucket.reclaim_scans, 2);
}

#[test]
fn the_reset_fields_are_bounded_named_and_default_as_designed() {
    let defaults = Config::default();
    assert_eq!(
        (
            defaults.reset_request_ip,
            defaults.reset_request_email,
            defaults.reset_request_overflow,
        ),
        (10, 5, 10)
    );
    assert_eq!(defaults.reset_mail, 3);
    assert_eq!(
        (
            defaults.reset_ip,
            defaults.reset_email,
            defaults.reset_overflow
        ),
        (10, 5, 10)
    );
    for field in [
        "reset_request_ip",
        "reset_request_email",
        "reset_request_overflow",
        "reset_mail",
        "reset_ip",
        "reset_email",
        "reset_overflow",
    ] {
        for (value, accepted) in [(0, false), (1, true), (60_000, true), (60_001, false)] {
            let config: Config =
                serde_json::from_value(serde_json::json!({ field: value })).expect("a known field");
            let checked = config.validate();
            assert_eq!(checked.is_ok(), accepted, "{field} = {value}");
            if let Err(error) = checked {
                assert!(
                    error
                        .to_string()
                        .contains(&format!("auth.rate_limit.{field} must be in 1..=60000")),
                    "{error}"
                );
            }
        }
    }
    for unknown in [
        // The reset-mail limit is counted in the database (MEDIUM-1): no overflow to configure.
        "reset_mail_overflow",
        "reset_mail_ip",
        "reset_password_ip",
        "reset_request",
        "forgot_ip",
    ] {
        assert!(
            serde_json::from_value::<Config>(serde_json::json!({ unknown: 1 })).is_err(),
            "{unknown} is not a field"
        );
    }
}
