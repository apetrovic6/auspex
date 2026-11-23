//! Whether this machine is too busy for a wall clock bound to mean anything, and what a test
//! does about it: **the one copy** of that check (AUS-48, N3 of the PR #44 re-review: there were
//! three, in `tests/common`, in `src/patience.rs` and in the tui's `tests/common`, and they could
//! drift).
//!
//! This file is the home of it and is compiled as a module into each of its three users, by
//! path (`mod busy;` in this directory's `mod.rs`, `#[path]` from `src/patience.rs` and from the
//! tui's `tests/common/mod.rs`). Not a crate, and not an item in a production crate: a crate
//! would add a package to `Cargo.lock` and to the frozen dependency snapshot
//! (`nix/deps-base`) for forty lines of std-only test code, and a `pub` function in
//! `auspex-effects` that only tests call would be a test-only public API. So it depends on `std`
//! and nothing else.
//!
//! # The rule
//!
//! A bound on how long a call took is a claim about the product's clock, and on a machine that
//! takes seconds to start a process it is a claim about the scheduler. A test that makes such a
//! bound ([`assert_within`], or one that measures a window and opens with
//! [`too_slow_for_windows`]) therefore waves a **miss** through when the machine is busy
//! ([`overloaded_now`]: more runnable threads than two per core, or a process start of 400 ms),
//! and says so on the terminal, past the harness's capture, where it is seen on a passing test too.
//!
//! - **Never inside a Nix build** (`NIX_BUILD_TOP`): there every bound is enforced, and that
//!   is where the build is authoritative. A skip there would be a false green.
//! - `AUSPEX_TEST_WINDOWS_ALWAYS=1` enforces them anywhere, to see what a busy machine says.
//! - The question is asked **after** a miss, never before: on a machine that is not busy
//!   it is not asked at all, and a bound that is met is never doubted. What this lets through is
//!   a late answer on a busy machine on a local run, not on CI; the test names it when it does.

#![allow(dead_code, reason = "each user takes a different subset")]

use std::time::{Duration, Instant};

/// Inside a Nix build (`ci-pure`), where a skip would be a false green.
pub fn in_nix_build() -> bool {
    std::env::var_os("NIX_BUILD_TOP").is_some()
}

/// The largest [`scaled`] stretch. A test about a window that is stretched by this much and
/// still has the machine running behind it needs more time than a test is given.
const MAX_LOAD_FACTOR: u32 = 10;

/// How many times slower than an idle machine this one starts a process right now, from 1 to
/// 10: the worst of three spawns of `sh -c :`, per 100 ms. An idle machine, and one running the
/// whole suite at once, answers 1.
fn measure_load_factor() -> u32 {
    let worst = (0..3)
        .map(|_| {
            let began = Instant::now();
            let _ = std::process::Command::new("sh").args(["-c", ":"]).status();
            began.elapsed()
        })
        .max()
        .unwrap_or_default();
    u32::try_from(worst.as_millis() / 100)
        .unwrap_or(MAX_LOAD_FACTOR)
        .clamp(1, MAX_LOAD_FACTOR)
}

/// [`measure_load_factor`], measured once per test thread (the first call).
pub fn load_factor() -> u32 {
    thread_local! {
        static FACTOR: u32 = measure_load_factor();
    }
    FACTOR.with(|f| *f)
}

/// `d` stretched by how loaded the machine is ([`load_factor`]): for the windows of a test that
/// is *about* a window (an approval that must still fit at 2 s, a timeout that must not fire at
/// 1.5 s), where the margin that separates "right" from "wrong" is a few seconds of scheduling
/// and a load of seconds per process start eats it. Everything in such a test that is a time
/// (the product's windows, the fake's delays, the bounds) is scaled together, so the ratios the
/// test checks stay the same and only the time the run takes grows. On an idle machine it is `d`.
pub fn scaled(d: Duration) -> Duration {
    d * load_factor()
}

/// The slack an upper bound on a product's own deadline gets: 2 s, [`scaled`]. Not for the
/// deadline itself (the deadline is the product's and passes exactly), but for the time a loaded
/// machine takes to schedule the product's wake-up, the kill and the reap that follow it.
pub fn slack() -> Duration {
    scaled(Duration::from_secs(2))
}

/// Whether the machine is oversubscribed right now: more runnable threads than two per core
/// (`/proc/loadavg`, Linux only, for the other agents' builds and the CI neighbours that
/// [`measure_load_factor`]'s three process starts do not see), or a process start that takes
/// 400 ms or more.
pub fn overloaded_now() -> bool {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let queued = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok());
    // Casting a core count to f64 is exact for any real machine.
    #[expect(clippy::cast_precision_loss, reason = "a core count")]
    let crowded = queued.is_some_and(|q| q > 2.0 * cores as f64);
    crowded || load_factor() >= 4
}

/// Says `line` on the terminal's stderr, **not** through `eprintln!`: the harness captures that
/// of a passing test and drops it, which made a skipped bound invisible (PR #44 re-review, N1).
/// A direct write to the handle is not captured.
fn say(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// For a test that is *about* a wall clock window (a timeout that must fire between two and four
/// seconds from the start, an approval that must still fit in its window), asked at its opening:
/// `true`, saying so, when the machine is too busy for the window to tell the product's clock from
/// the scheduler's, so the test returns instead of failing; `false` on a machine where it can,
/// and always `false` inside a Nix build or with `AUSPEX_TEST_WINDOWS_ALWAYS` set.
///
/// A window of a few seconds is a claim about the product's clock. A process start that takes
/// seconds (AUS-47: one core, twelve busy loops, the test at `nice 19`; or sixteen cores and a
/// load average of 160 from everybody's builds) is not a machine on which that claim can be told
/// from scheduling, however the numbers are stretched: they would have to be stretched by a
/// hundred and the test would take an hour. The tests that ask this are the ones that measure a
/// window; the ones about what is killed, reaped, cancelled or ordered do not, and run at any
/// load.
pub fn too_slow_for_windows(test: &str) -> bool {
    if in_nix_build()
        || std::env::var_os("AUSPEX_TEST_WINDOWS_ALWAYS").is_some()
        || !overloaded_now()
    {
        return false;
    }
    say(&format!(
        "SKIPPED: {test} measures a wall clock window, and this machine is too busy to read it"
    ));
    true
}

/// Asserts that a call that took `took` took less than `bound`, unless the bound was missed on a
/// machine that is too busy for that to mean anything ([`overloaded_now`]; never inside a Nix
/// build), in which case it says `SKIPPED` on the terminal and returns.
///
/// This is the upper bound a test with a long deadline (`PATIENT`, or one that `grown` made
/// long) cannot make by comparing with the deadline: `took < PATIENT` says only that the product
/// did not wait for what the fake would do if the deadline were ignored, and a probe that ran
/// twenty times its deadline, or a pipe grace of thirty seconds, passes it. The bound here is
/// what the deadline, grace or cancel says (`deadline + slack()`, `slack()`), so a product that
/// is merely late fails, not only one that waits for the fake's child.
pub fn assert_within(took: Duration, bound: Duration, what: &str) {
    if took < bound {
        return;
    }
    assert!(
        too_slow_for_windows(what),
        "{what}: took {took:?}, which is not under {bound:?}"
    );
    say(&format!(
        "SKIPPED: {what} took {took:?}, not under {bound:?}, and was let through because this \
         machine is too busy to say whose clock that was"
    ));
}
