//! Per-replica authentication budgets. No account state is stored here.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use governor::{DefaultDirectRateLimiter, RateLimiter};
use serde::Deserialize;

mod bucket;
mod login;
use bucket::{Bucket, Key, quota};
use login::FailedLogins;
pub use login::LoginAttempt;

/// Independent admission/notification namespaces. Login failures use [`Limiter::begin_login`].
#[derive(Debug, Clone, Copy)]
pub enum Operation {
    Login,
    Register,
    VerifyEmail,
    Refresh,
    Replace,
    Notice,
    /// `ChangePassword`'s client-network admission. Its password guesses are charged to the login
    /// failure budgets ([`Limiter::begin_login`]), so a stolen access token buys no extra guessing.
    ChangePassword,
    /// `RequestPasswordReset`'s admission: the client network and the canonical address *as
    /// typed*, both before any database work, so its 429 is the same for every account state.
    ResetRequest,
    /// `ResetPassword`'s admission: the client network before the token is looked up, then the
    /// address of the live token's row (reachable only with a live link).
    ResetPassword,
}

impl Operation {
    const fn index(self) -> usize {
        match self {
            Self::Login => 0,
            Self::Register => 1,
            Self::VerifyEmail => 2,
            Self::Refresh => 3,
            Self::Replace => 4,
            Self::Notice => 5,
            Self::ChangePassword => 6,
            Self::ResetRequest => 7,
            Self::ResetPassword => 8,
        }
    }
}

/// `[auth.rate_limit]`: bursts replenished evenly over each operation's period.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub trusted_proxy_hops: usize,
    pub ipv6_prefix_length: u8,
    pub max_keys: usize,
    pub login_ip: u32,
    /// Refused logins per (canonical email, client network) per minute.
    pub login_failed_network: u32,
    /// Refused logins per canonical email per hour, across all networks.
    pub login_failed_email: u32,
    pub register_ip: u32,
    pub register_email: u32,
    pub verify_ip: u32,
    pub verify_email: u32,
    pub refresh_ip: u32,
    /// Replacement burst per resolved account per ten minutes; silent suppression.
    pub replace_email: u32,
    /// Already-registered notices per address per hour; silently skipped on exhaustion.
    pub notice_email: u32,
    /// `ChangePassword` calls per client network per minute, before any password work.
    pub change_password_ip: u32,
    /// `RequestPasswordReset` calls per client network per minute.
    pub reset_request_ip: u32,
    /// `RequestPasswordReset` calls per canonical address (as typed) per minute.
    pub reset_request_email: u32,
    /// Reset mails per account per HOUR; further requests are dropped silently by the sender.
    ///
    /// Not a bucket in this limiter: the sender counts the account's reset links minted in the
    /// last hour in the database. An in-memory table keyed by account can be filled with
    /// accounts an attacker registers, after which every other account shares one overflow
    /// bucket that the attacker can aim at a victim and then drain (security review of #129,
    /// MEDIUM-1). The database count has no table to fill and holds across replicas.
    pub reset_mail: u32,
    /// `ResetPassword` calls per client network per minute, before the token is looked up.
    pub reset_ip: u32,
    /// `ResetPassword` calls per address of a live link per minute, before any password work.
    pub reset_email: u32,
    pub login_overflow: u32,
    pub login_failed_network_overflow: u32,
    pub login_failed_email_overflow: u32,
    pub register_overflow: u32,
    pub verify_overflow: u32,
    pub refresh_overflow: u32,
    pub replace_overflow: u32,
    pub notice_overflow: u32,
    pub change_password_overflow: u32,
    pub reset_request_overflow: u32,
    pub reset_overflow: u32,
    /// Multiplier on every bucket period, for tests that assert exhaustion.
    ///
    /// Not a setting: `serde(skip)` means `deny_unknown_fields` refuses the name, so no
    /// configuration file can stretch a deployment's budgets. Production leaves it at 1; a test
    /// that registers nine times with argon2 between requests needs periods longer than its own
    /// runtime, or the ninth attempt sees a refilled token on a loaded runner.
    #[doc(hidden)]
    #[serde(skip)]
    pub period_multiplier: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            trusted_proxy_hops: 0,
            ipv6_prefix_length: 64,
            max_keys: 10_000,
            login_ip: 30,
            login_failed_network: 5,
            login_failed_email: 100,
            register_ip: 10,
            register_email: 5,
            verify_ip: 10,
            verify_email: 5,
            refresh_ip: 60,
            replace_email: 1,
            notice_email: 1,
            change_password_ip: 10,
            reset_request_ip: 10,
            reset_request_email: 5,
            reset_mail: 3,
            reset_ip: 10,
            reset_email: 5,
            login_overflow: 30,
            login_failed_network_overflow: 5,
            login_failed_email_overflow: 100,
            register_overflow: 10,
            verify_overflow: 10,
            refresh_overflow: 60,
            replace_overflow: 1,
            notice_overflow: 1,
            change_password_overflow: 10,
            reset_request_overflow: 10,
            reset_overflow: 10,
            period_multiplier: 1,
        }
    }
}

impl Config {
    /// A bucket period, with the test-only [`Config::period_multiplier`] applied.
    pub(crate) const fn period(&self, seconds: u64) -> Duration {
        Duration::from_secs(seconds * self.period_multiplier as u64)
    }

    /// Reject unusable quotas, excessive proxy trust and invalid network prefixes.
    ///
    /// # Errors
    /// An invalid setting, named without any request data.
    pub fn validate(&self) -> Result<(), settings::Error> {
        if self.trusted_proxy_hops > 16 {
            return Err(crate::settings::invalid(
                "auth.rate_limit.trusted_proxy_hops must be at most 16".to_owned(),
            ));
        }
        if self.ipv6_prefix_length > 128 {
            return Err(crate::settings::invalid(
                "auth.rate_limit.ipv6_prefix_length must be in 0..=128".to_owned(),
            ));
        }
        if self.max_keys == 0 || self.max_keys > 10_000 {
            return Err(crate::settings::invalid(
                "auth.rate_limit.max_keys must be in 1..=10000".to_owned(),
            ));
        }
        if self.period_multiplier == 0 || self.period_multiplier > 86_400 {
            // Unreachable from a configuration file, but a Rust caller can construct this.
            return Err(crate::settings::invalid(
                "the test-only rate-limit period multiplier must be in 1..=86400".to_owned(),
            ));
        }
        for (name, value) in [
            ("login_ip", self.login_ip),
            ("login_failed_network", self.login_failed_network),
            ("login_failed_email", self.login_failed_email),
            ("register_ip", self.register_ip),
            ("register_email", self.register_email),
            ("verify_ip", self.verify_ip),
            ("verify_email", self.verify_email),
            ("refresh_ip", self.refresh_ip),
            ("replace_email", self.replace_email),
            ("notice_email", self.notice_email),
            ("change_password_ip", self.change_password_ip),
            ("reset_request_ip", self.reset_request_ip),
            ("reset_request_email", self.reset_request_email),
            ("reset_mail", self.reset_mail),
            ("reset_ip", self.reset_ip),
            ("reset_email", self.reset_email),
            ("login_overflow", self.login_overflow),
            (
                "login_failed_network_overflow",
                self.login_failed_network_overflow,
            ),
            (
                "login_failed_email_overflow",
                self.login_failed_email_overflow,
            ),
            ("register_overflow", self.register_overflow),
            ("verify_overflow", self.verify_overflow),
            ("refresh_overflow", self.refresh_overflow),
            ("replace_overflow", self.replace_overflow),
            ("notice_overflow", self.notice_overflow),
            ("change_password_overflow", self.change_password_overflow),
            ("reset_request_overflow", self.reset_request_overflow),
            ("reset_overflow", self.reset_overflow),
        ] {
            if value == 0 || value > 60_000 {
                return Err(crate::settings::invalid(format!(
                    "auth.rate_limit.{name} must be in 1..=60000"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Budget {
    ip: Option<Bucket>,
    email: Option<Bucket>,
    overflow: DefaultDirectRateLimiter,
}

/// Shared across all service instances/routers built from one issuer.
#[derive(Debug)]
pub struct Limiter {
    budgets: [Mutex<Budget>; 9],
    failed: Mutex<FailedLogins>,
    ipv6_prefix_length: u8,
}

impl Limiter {
    /// Build from validated configuration.
    ///
    /// # Errors
    /// Invalid quotas, key capacity, proxy hops or network prefix.
    pub fn new(config: &Config) -> Result<Self, settings::Error> {
        config.validate()?;
        let specs = [
            (Some(config.login_ip), None, config.login_overflow, 60),
            (
                Some(config.register_ip),
                Some(config.register_email),
                config.register_overflow,
                60,
            ),
            (
                Some(config.verify_ip),
                Some(config.verify_email),
                config.verify_overflow,
                60,
            ),
            (Some(config.refresh_ip), None, config.refresh_overflow, 60),
            (
                None,
                Some(config.replace_email),
                config.replace_overflow,
                600,
            ),
            (
                None,
                Some(config.notice_email),
                config.notice_overflow,
                3600,
            ),
            (
                Some(config.change_password_ip),
                None,
                config.change_password_overflow,
                60,
            ),
            (
                Some(config.reset_request_ip),
                Some(config.reset_request_email),
                config.reset_request_overflow,
                60,
            ),
            (
                Some(config.reset_ip),
                Some(config.reset_email),
                config.reset_overflow,
                60,
            ),
        ];
        Ok(Self {
            budgets: specs.map(|(ip, email, overflow, seconds)| {
                let period = config.period(seconds);
                Mutex::new(Budget {
                    ip: ip.map(|quota| Bucket::new(quota, period, config.max_keys)),
                    email: email.map(|quota| Bucket::new(quota, period, config.max_keys)),
                    overflow: RateLimiter::direct(quota(overflow, period)),
                })
            }),
            failed: Mutex::new(FailedLogins::new(config)),
            ipv6_prefix_length: config.ipv6_prefix_length,
        })
    }

    fn network_key(&self, ip: IpAddr) -> Key {
        let ip = match ip {
            IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4),
            ip @ IpAddr::V4(_) => ip,
        };
        let mut bytes = [0; 17];
        match ip {
            IpAddr::V4(ip) => {
                bytes[0] = 4;
                bytes[1..5].copy_from_slice(&ip.octets());
            }
            IpAddr::V6(ip) => {
                bytes[0] = 6;
                let mask = if self.ipv6_prefix_length == 0 {
                    0
                } else {
                    u128::MAX << (128 - self.ipv6_prefix_length)
                };
                let network = Ipv6Addr::from(u128::from(ip) & mask);
                bytes[1..].copy_from_slice(&network.octets());
            }
        }
        crate::sha256(&bytes)
    }

    /// Client-network admission before database or password work.
    pub fn check_ip(&self, operation: Operation, ip: IpAddr) -> bool {
        let key = self.network_key(ip);
        let mut budget = self.budgets[operation.index()]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Budget {
            ip: bucket,
            overflow,
            ..
        } = &mut *budget;
        let allowed = bucket
            .as_mut()
            .is_some_and(|bucket| bucket.check(key, overflow));
        drop(budget);
        allowed
    }

    /// Email admission uses the exact canonical value stored by the service.
    pub fn check_email(&self, operation: Operation, email: &crate::email::CanonicalEmail) -> bool {
        self.check_key(operation, crate::sha256(email.as_str().as_bytes()))
    }

    /// Replacement permission, keyed by the resolved user while its row lock is held.
    pub fn check_replacement(&self, user: uuid::Uuid) -> bool {
        self.check_key(Operation::Replace, crate::sha256(user.as_bytes()))
    }

    fn check_key(&self, operation: Operation, key: Key) -> bool {
        let mut budget = self.budgets[operation.index()]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Budget {
            email: bucket,
            overflow,
            ..
        } = &mut *budget;
        let allowed = bucket
            .as_mut()
            .is_some_and(|bucket| bucket.check(key, overflow));
        drop(budget);
        allowed
    }
}

/// The configured trusted proxy suffix is missing or malformed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid trusted X-Forwarded-For chain")]
pub struct InvalidForwardedFor;

/// Resolve exactly the N rightmost entries across all header lines, ignoring untrusted prefixes.
/// With zero trusted hops the socket peer is used regardless of headers.
///
/// # Errors
/// [`InvalidForwardedFor`] for a missing, short or malformed trusted suffix. Never falls back
/// to the proxy's bucket on bad trusted input. Bracketed IPv6 and socket IP:port are accepted.
pub fn client_ip<'a>(
    peer: IpAddr,
    forwarded: impl DoubleEndedIterator<Item = &'a [u8]>,
    hops: usize,
) -> Result<IpAddr, InvalidForwardedFor> {
    if hops == 0 {
        return Ok(peer);
    }
    if hops > 16 {
        return Err(InvalidForwardedFor);
    }
    let mut entries = forwarded
        .rev()
        .flat_map(|line| line.rsplit(|byte| *byte == b','));
    let mut selected = peer;
    for _ in 0..hops {
        let entry = entries
            .next()
            .filter(|entry| entry.len() <= 128)
            .ok_or(InvalidForwardedFor)?;
        let entry = std::str::from_utf8(entry)
            .map_err(|_| InvalidForwardedFor)?
            .trim();
        selected = parse_forwarded(entry).ok_or(InvalidForwardedFor)?;
    }
    Ok(selected)
}

fn parse_forwarded(entry: &str) -> Option<IpAddr> {
    entry
        .parse()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|socket| socket.ip()))
        .or_else(|| {
            entry
                .strip_prefix('[')?
                .strip_suffix(']')?
                .parse::<Ipv6Addr>()
                .ok()
                .map(IpAddr::V6)
        })
}

#[cfg(test)]
mod tests;
