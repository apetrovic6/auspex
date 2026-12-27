use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use governor::clock::{Clock as _, DefaultClock};
use governor::nanos::Nanos;
use governor::state::StateStore;
use governor::state::keyed::ShrinkableKeyedStateStore;
use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};

pub(super) type Key = [u8; 32];

// A readiness probe and a charge address the same state, but only a charge changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Check {
    key: Key,
    charge: bool,
}

#[derive(Debug, Clone, Default)]
struct Store(Arc<Mutex<HashMap<Key, Nanos>>>);

impl StateStore for Store {
    type Key = Check;

    fn measure_and_replace<T, F, E>(&self, check: &Check, f: F) -> Result<T, E>
    where
        F: Fn(Option<Nanos>) -> Result<(T, Nanos), E>,
    {
        let mut rows = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (result, next) = f(rows.get(&check.key).copied())?;
        if check.charge {
            rows.insert(check.key, next);
        }
        drop(rows);
        Ok(result)
    }
}

impl ShrinkableKeyedStateStore<Check> for Store {
    fn retain_recent(&self, drop_below: Nanos) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, state| *state > drop_below);
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    fn is_empty(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

type Governor = RateLimiter<Check, Store, DefaultClock>;

pub(super) fn quota(burst: u32, period: Duration) -> Quota {
    let burst = NonZeroU32::new(burst).expect("validated quota");
    Quota::with_period(period / burst.get())
        .expect("validated positive refill period")
        .allow_burst(burst)
}

#[derive(Debug)]
pub(super) struct Bucket {
    limiter: Governor,
    store: Store,
    // In-flight reservations pin a slot until the password result or cancellation arrives.
    pub(super) slots: HashMap<Key, u32>,
    pub(super) swept: Instant,
    // None means all remaining slots are pinned; their completion re-arms reclamation.
    reclaim_after: Option<Instant>,
    #[cfg(test)]
    pub(super) reclaim_scans: usize,
    burst: NonZeroU32,
    cap: usize,
}

impl Bucket {
    pub(super) fn new(burst: u32, period: Duration, cap: usize) -> Self {
        let store = Store::default();
        Self {
            limiter: RateLimiter::new(quota(burst, period), store.clone(), DefaultClock::default()),
            store,
            slots: HashMap::new(),
            swept: Instant::now(),
            reclaim_after: Some(Instant::now()),
            #[cfg(test)]
            reclaim_scans: 0,
            burst: NonZeroU32::new(burst).expect("validated quota"),
            cap,
        }
    }

    fn refilled_at(limiter: &Governor, key: Key, burst: NonZeroU32) -> Option<Instant> {
        match limiter.check_key_n(&Check { key, charge: false }, burst) {
            Ok(Ok(())) => None,
            Ok(Err(wait)) => {
                let remaining = wait.wait_time_from(limiter.clock().now());
                Some(
                    Instant::now()
                        .checked_add(remaining)
                        .expect("bounded refill period"),
                )
            }
            Err(_) => unreachable!("full-burst probe fits the validated quota"),
        }
    }

    fn reclaim(&mut self) {
        #[cfg(test)]
        {
            self.reclaim_scans += 1;
        }
        self.limiter.retain_recent();
        let Self {
            slots,
            limiter,
            store,
            burst,
            ..
        } = self;
        let mut earliest: Option<Instant> = None;
        slots.retain(|key, pending| {
            if *pending != 0 {
                return true;
            }
            let full = Self::refilled_at(limiter, *key, *burst).is_none_or(|when| {
                earliest = Some(earliest.map_or(when, |previous| previous.min(when)));
                false
            });
            if full {
                store
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(key);
            }
            !full
        });
        self.swept = Instant::now();
        self.reclaim_after = earliest;
    }

    pub(super) fn locate(&mut self, key: Key) -> bool {
        let new_at_capacity = !self.slots.contains_key(&key) && self.slots.len() >= self.cap;
        let scan_requested = new_at_capacity || self.swept.elapsed() >= Duration::from_secs(60);
        if scan_requested
            && self
                .reclaim_after
                .is_some_and(|when| Instant::now() >= when)
        {
            // Full capacity is checked by governor, not guessed from last-use timestamps.
            self.reclaim();
        }
        if !self.slots.contains_key(&key) && self.slots.len() >= self.cap {
            return false;
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = self.slots.entry(key) {
            entry.insert(0);
            self.reclaim_after = Some(Instant::now());
        }
        true
    }

    pub(super) fn check(&mut self, key: Key, overflow: &DefaultDirectRateLimiter) -> bool {
        if !self.locate(key) {
            return overflow.check().is_ok();
        }
        self.charge(key)
    }

    pub(super) fn ready(&self, key: Key) -> bool {
        let pending = self.slots.get(&key).copied().unwrap_or(0);
        let cells = NonZeroU32::new(pending + 1).expect("one cell plus bounded reservations");
        matches!(
            self.limiter
                .check_key_n(&Check { key, charge: false }, cells),
            Ok(Ok(()))
        )
    }

    pub(super) fn reserve(&mut self, key: Key) {
        *self.slots.get_mut(&key).expect("located slot") += 1;
    }

    pub(super) fn finish(&mut self, key: Key, refused: bool) {
        let pending = self.slots.get_mut(&key).expect("reservation pins slot");
        *pending -= 1;
        let unpinned = *pending == 0;
        if refused {
            // Every admission reserved capacity, so concurrent refusals cannot overrun the quota.
            assert!(self.charge(key), "reserved failure capacity");
        }
        if unpinned {
            let when =
                Self::refilled_at(&self.limiter, key, self.burst).unwrap_or_else(Instant::now);
            self.reclaim_after = Some(
                self.reclaim_after
                    .map_or(when, |previous| previous.min(when)),
            );
        }
    }

    fn charge(&self, key: Key) -> bool {
        self.limiter.check_key(&Check { key, charge: true }).is_ok()
    }

    #[cfg(test)]
    pub(super) fn debt_keys(&self) -> usize {
        self.limiter.len()
    }
}
