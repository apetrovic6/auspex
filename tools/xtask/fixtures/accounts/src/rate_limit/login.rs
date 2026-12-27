use std::net::IpAddr;
use std::sync::PoisonError;
use std::time::Duration;

use super::bucket::{Bucket, Key};
use super::{Config, Limiter};
use crate::email::CanonicalEmail;

#[derive(Debug, Clone, Copy)]
struct Slot {
    key: Key,
    overflow: bool,
}

#[derive(Debug)]
struct Side {
    keyed: Bucket,
    overflow: Bucket,
}

impl Side {
    fn new(quota: u32, overflow: u32, period: Duration, cap: usize) -> Self {
        Self {
            keyed: Bucket::new(quota, period, cap),
            overflow: Bucket::new(overflow, period, 1),
        }
    }

    fn locate(&mut self, key: Key) -> Slot {
        if self.keyed.locate(key) {
            Slot {
                key,
                overflow: false,
            }
        } else {
            let key = [0; 32];
            self.overflow.locate(key);
            Slot {
                key,
                overflow: true,
            }
        }
    }

    const fn bucket(&mut self, slot: Slot) -> &mut Bucket {
        if slot.overflow {
            &mut self.overflow
        } else {
            &mut self.keyed
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Pair {
    network: Slot,
    email: Slot,
}

#[derive(Debug)]
pub(super) struct FailedLogins {
    network: Side,
    email: Side,
}

impl FailedLogins {
    pub(super) fn new(config: &Config) -> Self {
        Self {
            network: Side::new(
                config.login_failed_network,
                config.login_failed_network_overflow,
                config.period(60),
                config.max_keys,
            ),
            email: Side::new(
                config.login_failed_email,
                config.login_failed_email_overflow,
                config.period(3600),
                config.max_keys,
            ),
        }
    }

    fn begin(&mut self, email: Key, network: Key) -> Option<Pair> {
        // Fixed-size digests make the pair unambiguous without retaining request strings.
        let mut pair_key = [0; 64];
        pair_key[..32].copy_from_slice(&email);
        pair_key[32..].copy_from_slice(&network);
        let pair = Pair {
            network: self.network.locate(crate::sha256(&pair_key)),
            email: self.email.locate(email),
        };
        if !self.network.bucket(pair.network).ready(pair.network.key)
            || !self.email.bucket(pair.email).ready(pair.email.key)
        {
            return None;
        }
        self.network.bucket(pair.network).reserve(pair.network.key);
        self.email.bucket(pair.email).reserve(pair.email.key);
        Some(pair)
    }

    fn finish(&mut self, pair: Pair, refused: bool) {
        self.network
            .bucket(pair.network)
            .finish(pair.network.key, refused);
        self.email
            .bucket(pair.email)
            .finish(pair.email.key, refused);
    }
}

/// A pair of in-flight failure-budget reservations. No mutex is held during password work.
/// Only an issued session releases capacity; refusal, errors and cancellation spend it.
#[must_use]
pub struct LoginAttempt<'a> {
    limiter: &'a Limiter,
    pair: Option<Pair>,
}

impl LoginAttempt<'_> {
    /// Release both reservations only after a session has actually been issued.
    ///
    /// # Panics
    /// If the internal reservation invariant is broken. Consuming the guard prevents a caller
    /// from finishing it twice.
    pub fn session_issued(mut self) {
        let pair = self.pair.take().expect("a live reservation");
        self.limiter
            .failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finish(pair, false);
    }
}

impl Drop for LoginAttempt<'_> {
    fn drop(&mut self) {
        if let Some(pair) = self.pair.take() {
            self.limiter
                .failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .finish(pair, true);
        }
    }
}

impl Limiter {
    /// Check both failure budgets before argon2, reserving capacity against concurrent guesses.
    /// Returns `None` if either is empty, independently of account existence or password.
    pub fn begin_login(&self, email: &CanonicalEmail, ip: IpAddr) -> Option<LoginAttempt<'_>> {
        let network = self.network_key(ip);
        let email = crate::sha256(email.as_str().as_bytes());
        let pair = self
            .failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .begin(email, network)?;
        Some(LoginAttempt {
            limiter: self,
            pair: Some(pair),
        })
    }
}
