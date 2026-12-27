//! The family state machine against [`MemoryStore`], which keeps the store's contract.
//!
//! The SQL store gets the same scenarios against Postgres in the service the generator converts;
//! these prove the rule, and that the rule holds whenever the store keeps its promise.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use super::*;
use crate::testing::MemoryStore;

const GRACE: i64 = 10;

fn lifetimes() -> Lifetimes {
    Lifetimes {
        access: Duration::seconds(900),
        refresh: Duration::days(30),
        grace: Duration::seconds(GRACE),
        reset: Duration::minutes(30),
    }
}

/// A clock a test can move.
#[derive(Clone)]
struct TestClock(Arc<Mutex<DateTime<Utc>>>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Utc::now())))
    }

    fn advance(&self, seconds: i64) {
        *self.0.lock().expect("clock") += Duration::seconds(seconds);
    }

    fn clock(&self) -> Clock {
        let shared = Arc::clone(&self.0);
        Arc::new(move || *shared.lock().expect("clock"))
    }
}

fn sessions(store: &MemoryStore, clock: &TestClock) -> Sessions<MemoryStore> {
    Sessions::with_clock(store.clone(), lifetimes(), clock.clock())
}

fn refused(result: Result<Session, RefreshError>) -> Refused {
    match result {
        Err(RefreshError::Refused(why)) => why,
        Err(RefreshError::Store(error)) => panic!("a store error: {error}"),
        Ok(session) => panic!("expected a refusal, got a session in {}", session.family_id),
    }
}

#[tokio::test]
async fn signing_in_starts_a_family_with_one_live_token_stored_as_its_hash() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let user = Uuid::now_v7();
    let session = sessions(&store, &clock)
        .start(user, Guard::Active)
        .await
        .expect("started");

    let rows = store.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].family_id, session.family_id);
    assert_eq!(rows[0].user_id, user);
    assert_eq!(rows[0].hash, TokenHash::of(session.refresh_token.as_str()));
    assert_eq!(rows[0].expires_at - rows[0].created_at, Duration::days(30));
    assert_eq!(
        session.refresh_token.as_str().len(),
        43,
        "32 bytes, base64url"
    );
    assert!(!format!("{session:?}").contains(session.refresh_token.as_str()));
}

#[tokio::test]
async fn rotation_spends_the_token_and_keeps_the_session_in_one_family() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let first = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");

    let second = sessions
        .refresh(first.refresh_token.as_str())
        .await
        .expect("rotated");
    assert_eq!(second.family_id, first.family_id);
    assert_ne!(second.refresh_token, first.refresh_token);

    let spent = store.row(first.refresh_token.as_str()).expect("a row");
    assert_eq!(spent.revoked_reason, Some(RevokedReason::Rotated));
    assert_eq!(store.live_in(first.family_id), 1);

    let third = sessions
        .refresh(second.refresh_token.as_str())
        .await
        .expect("the successor rotates too");
    assert_eq!(third.family_id, first.family_id);
}

#[tokio::test]
async fn an_unknown_token_is_refused() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    assert_eq!(
        refused(sessions(&store, &clock).refresh("never-issued").await),
        Refused::Unknown
    );
}

#[tokio::test]
async fn an_expired_token_is_refused_and_not_rotated() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let session = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    clock.advance(Duration::days(30).num_seconds());
    assert_eq!(
        refused(sessions.refresh(session.refresh_token.as_str()).await),
        Refused::Expired
    );
    assert_eq!(store.rows().len(), 1, "no successor");
}

#[tokio::test]
async fn a_spent_token_inside_the_window_gets_another_successor_in_the_family() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let first = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    sessions
        .refresh(first.refresh_token.as_str())
        .await
        .expect("rotated");

    clock.advance(GRACE);
    let again = sessions
        .refresh(first.refresh_token.as_str())
        .await
        .expect("the window is inclusive of its last second");
    assert_eq!(again.family_id, first.family_id);
    assert_eq!(store.live_in(first.family_id), 2);
}

#[tokio::test]
async fn a_spent_token_past_the_window_sweeps_the_family() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let first = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    let second = sessions
        .refresh(first.refresh_token.as_str())
        .await
        .expect("rotated");

    clock.advance(GRACE + 1);
    assert_eq!(
        refused(sessions.refresh(first.refresh_token.as_str()).await),
        Refused::Reuse
    );
    assert_eq!(store.live_in(first.family_id), 0);
    // Whoever held the live successor — the thief or the victim — has to sign in again.
    assert_eq!(
        refused(sessions.refresh(second.refresh_token.as_str()).await),
        Refused::Reuse
    );
    // The sweep marked only what was live; the spent row keeps its own time and reason.
    let spent = store.row(first.refresh_token.as_str()).expect("a row");
    assert_eq!(spent.revoked_reason, Some(RevokedReason::Rotated));
    let swept = store.row(second.refresh_token.as_str()).expect("a row");
    assert_eq!(swept.revoked_reason, Some(RevokedReason::Reuse));
}

#[tokio::test]
async fn a_swept_family_is_never_revived_by_the_grace_window() {
    // The case recency alone gets wrong: a token spent a moment ago, in a family a sweep has
    // just revoked, still looks recent.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let first = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    let second = sessions
        .refresh(first.refresh_token.as_str())
        .await
        .expect("rotated");
    let third = sessions
        .refresh(second.refresh_token.as_str())
        .await
        .expect("rotated");
    // `first` replayed outside the window: the family is swept.
    store.age_revocation(first.refresh_token.as_str(), GRACE + 1);
    assert_eq!(
        refused(sessions.refresh(first.refresh_token.as_str()).await),
        Refused::Reuse
    );
    // `second` was spent within the window, but its family has no live member now.
    assert_eq!(
        refused(sessions.refresh(second.refresh_token.as_str()).await),
        Refused::Reuse
    );
    assert_eq!(
        refused(sessions.refresh(third.refresh_token.as_str()).await),
        Refused::Reuse
    );
    assert_eq!(store.live_in(first.family_id), 0);
}

#[tokio::test]
async fn a_zero_window_is_strict_detection() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = Sessions::with_clock(
        store.clone(),
        Lifetimes {
            grace: Duration::zero(),
            ..lifetimes()
        },
        clock.clock(),
    );
    let first = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    sessions
        .refresh(first.refresh_token.as_str())
        .await
        .expect("rotated");
    clock.advance(1);
    assert_eq!(
        refused(sessions.refresh(first.refresh_token.as_str()).await),
        Refused::Reuse
    );
}

#[tokio::test]
async fn a_logged_out_token_is_never_inside_the_window() {
    // The window is for a rotation's losers. A token revoked by a logout is not one, even a
    // second later — and the family it belonged to is gone anyway.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let session = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    assert!(
        sessions
            .logout(session.refresh_token.as_str())
            .await
            .expect("ran")
    );
    assert_eq!(
        refused(sessions.refresh(session.refresh_token.as_str()).await),
        Refused::Ended
    );
}

#[tokio::test]
async fn logout_revokes_the_whole_family_and_nothing_else() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    let phone = sessions.start(user, Guard::Active).await.expect("started");
    let laptop = sessions.start(user, Guard::Active).await.expect("started");
    // Two rotations in the phone's family, so it has a chain, not a single row.
    let phone_2 = sessions
        .refresh(phone.refresh_token.as_str())
        .await
        .expect("rotated");

    // Signing out with the *older* token still ends the phone's session: it is the family.
    assert!(
        sessions
            .logout(phone.refresh_token.as_str())
            .await
            .expect("ran")
    );
    assert_eq!(store.live_in(phone.family_id), 0);
    assert_eq!(
        store
            .row(phone_2.refresh_token.as_str())
            .and_then(|row| row.revoked_reason),
        Some(RevokedReason::Logout)
    );
    // The laptop is another session, and is untouched.
    sessions
        .refresh(laptop.refresh_token.as_str())
        .await
        .expect("the other device still refreshes");
}

#[tokio::test]
async fn logout_of_an_unknown_token_succeeds_and_does_nothing() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    assert!(
        !sessions(&store, &clock)
            .logout("never-issued")
            .await
            .expect("ran")
    );
}

// -------------------------------------------------------------------------------------------------
// Defect 2 (ADR 0031): refresh never looked at the user
// -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_deactivated_user_cannot_refresh_and_loses_every_session() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    let other = Uuid::now_v7();
    let first = sessions.start(user, Guard::Active).await.expect("started");
    let second = sessions.start(user, Guard::Active).await.expect("started");
    let bystander = sessions.start(other, Guard::Active).await.expect("started");

    store.deactivate(user);
    assert_eq!(
        refused(sessions.refresh(first.refresh_token.as_str()).await),
        Refused::Deactivated
    );
    assert_eq!(store.live_in(first.family_id), 0);
    assert_eq!(
        store.live_in(second.family_id),
        0,
        "every family, not the presented one"
    );
    assert_eq!(
        store
            .row(second.refresh_token.as_str())
            .and_then(|row| row.revoked_reason),
        Some(RevokedReason::Deactivated)
    );
    assert_eq!(store.live_in(bystander.family_id), 1, "nobody else's");
}

#[tokio::test]
async fn a_spent_token_of_a_deactivated_user_is_refused_as_deactivated_not_as_reuse() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    let first = sessions.start(user, Guard::Active).await.expect("started");
    sessions
        .refresh(first.refresh_token.as_str())
        .await
        .expect("rotated");
    store.deactivate(user);
    // Inside the grace window, which must not hand a deactivated user a successor.
    assert_eq!(
        refused(sessions.refresh(first.refresh_token.as_str()).await),
        Refused::Deactivated
    );
    assert_eq!(store.live_in(first.family_id), 0);
}

#[tokio::test]
async fn a_deactivation_between_the_read_and_the_write_is_seen_by_the_write() {
    // `find` answers "active"; the user is deactivated before `rotate` runs. The store re-checks
    // inside the write, so no successor is minted for them.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    let session = sessions.start(user, Guard::Active).await.expect("started");

    store.deactivate_after_next_find(user);
    assert_eq!(
        refused(sessions.refresh(session.refresh_token.as_str()).await),
        Refused::Deactivated
    );
    assert_eq!(store.live_in(session.family_id), 0);
    assert_eq!(store.rows().len(), 1, "no successor was written");
}

#[tokio::test]
async fn a_sign_in_for_a_user_deactivated_before_the_insert_starts_no_family() {
    // Security review #110 F3: a sign-in read an active user, spent the hash's time, and a
    // deactivation (with its sweep) committed meanwhile. The insert is the write that re-checks,
    // so it starts nothing, and the caller is told so rather than handed a session.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    store.deactivate(user);

    assert_eq!(
        refused(sessions.start(user, Guard::Active).await),
        Refused::Deactivated
    );
    assert!(store.rows().is_empty(), "no family was started");
}

// -------------------------------------------------------------------------------------------------
// Security review #110 F4: requiring a verified address reaches sessions that already exist
// -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn requiring_verification_refuses_an_unverified_users_refresh_and_revokes_nothing() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let user = Uuid::now_v7();
    store.unverify(user);
    let strict = sessions(&store, &clock);
    let session = strict.start(user, Guard::Active).await.expect("started");

    assert_eq!(
        refused(strict.refresh(session.refresh_token.as_str()).await),
        Refused::Unverified
    );
    assert_eq!(store.live_in(session.family_id), 1, "nothing was revoked");
    assert_eq!(store.rows().len(), 1, "no successor was written");
}

#[tokio::test]
async fn switching_verification_on_ends_refreshes_that_ran_while_it_was_off() {
    // A product ran with `require_email_verification = false`, so an unverified user refreshed
    // freely, then turned it on. The same token, under the new setting, is refused at once.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let user = Uuid::now_v7();
    store.unverify(user);
    let permissive = sessions(&store, &clock).require_verified_email(false);
    let first = permissive
        .start(user, Guard::Active)
        .await
        .expect("started");
    let second = permissive
        .refresh(first.refresh_token.as_str())
        .await
        .expect("allowed while verification is optional");

    clock.advance(GRACE + 1);
    let strict = sessions(&store, &clock).require_verified_email(true);
    assert_eq!(
        refused(strict.refresh(second.refresh_token.as_str()).await),
        Refused::Unverified
    );
    // A verified user is unaffected by the same switch.
    let verified = Uuid::now_v7();
    let theirs = permissive
        .start(verified, Guard::Active)
        .await
        .expect("started");
    strict
        .refresh(theirs.refresh_token.as_str())
        .await
        .expect("a verified user keeps refreshing");
}

#[test]
fn verification_is_required_by_default() {
    // The stricter answer for a caller that forgets to say, as `[auth]`'s default is.
    let sessions = Sessions::new(MemoryStore::new(), lifetimes());
    assert!(format!("{sessions:?}").contains("require_verified_email: true"));
}

// -------------------------------------------------------------------------------------------------
// Defect 1 (ADR 0031): rotation was a read followed by an unconditional update
// -------------------------------------------------------------------------------------------------

/// Run `parties` refreshes of one token, all of which have read it before any of them writes.
async fn race(
    sessions: &Arc<Sessions<MemoryStore>>,
    store: &MemoryStore,
    token: &str,
    parties: usize,
) -> Vec<Result<Session, RefreshError>> {
    store.line_up_finds(parties);
    let handles: Vec<_> = (0..parties)
        .map(|_| {
            let sessions = Arc::clone(sessions);
            let token = token.to_owned();
            tokio::spawn(async move { sessions.refresh(&token).await })
        })
        .collect();
    let mut results = Vec::with_capacity(parties);
    for handle in handles {
        results.push(handle.await.expect("joined"));
    }
    store.stop_lining_up();
    results
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_refreshes_spend_the_token_once_and_the_losers_land_in_the_window() {
    // Every party reads the token as live. In fishing, every one of them then wrote an
    // unconditional "revoked" and minted a live successor: N live lineages, no reuse seen.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = Arc::new(sessions(&store, &clock));
    let first = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");

    let results = race(&sessions, &store, first.refresh_token.as_str(), 8).await;

    assert_eq!(
        store.rotations_won(),
        1,
        "exactly one caller spent the token"
    );
    let issued: Vec<Session> = results
        .into_iter()
        .map(|result| result.expect("every racer is inside the grace window"))
        .collect();
    assert!(
        issued
            .iter()
            .all(|session| session.family_id == first.family_id),
        "every successor is in the one family, so a later reuse sweep reaches all of them"
    );
    // The presented row, spent once, plus one successor per caller.
    assert_eq!(store.rows().len(), 1 + 8);
    let spent = store.row(first.refresh_token.as_str()).expect("a row");
    assert_eq!(spent.revoked_reason, Some(RevokedReason::Rotated));
    // Eight live lineages, but only for one window. The client keeps one of them (a browser
    // keeps the last `Set-Cookie`), and its next refresh, an access TTL later, supersedes the
    // other seven, so a copy of any of them that comes back is reuse.
    assert_eq!(store.live_in(first.family_id), 8, "inside the window");
    let kept = issued.last().expect("eight sessions");
    clock.advance(ACCESS_TTL);
    let next = sessions
        .refresh(kept.refresh_token.as_str())
        .await
        .expect("the kept token refreshes");
    assert_eq!(store.live_in(first.family_id), 1, "one lineage survives");
    let superseded = issued[..7]
        .iter()
        .filter(|session| {
            store
                .row(session.refresh_token.as_str())
                .and_then(|row| row.revoked_reason)
                == Some(RevokedReason::Superseded)
        })
        .count();
    assert_eq!(superseded, 7);
    assert_eq!(
        refused(sessions.refresh(issued[0].refresh_token.as_str()).await),
        Refused::Reuse,
        "an orphaned racer's token, presented again, sweeps the family"
    );
    assert_eq!(
        refused(sessions.refresh(next.refresh_token.as_str()).await),
        Refused::Reuse
    );
}

// -------------------------------------------------------------------------------------------------
// The slice 1 security review's F1: one lineage outside the grace window
// -------------------------------------------------------------------------------------------------

/// A client in normal use: holds one token, the last one it was handed.
struct Client(String);

impl Client {
    fn holding(session: &Session) -> Self {
        Self(session.refresh_token.as_str().to_owned())
    }

    async fn refresh(&mut self, sessions: &Sessions<MemoryStore>) -> Result<Session, RefreshError> {
        let session = sessions.refresh(&self.0).await?;
        session.refresh_token.as_str().clone_into(&mut self.0);
        Ok(session)
    }
}

/// An SPA's refresh interval: a minute before its 15-minute access token runs out.
const REFRESH_EVERY: i64 = 14 * 60;
/// The access TTL [`lifetimes`] sets.
const ACCESS_TTL: i64 = 900;

/// Both parties refresh every [`REFRESH_EVERY`] for 29 days, `first` going first each round.
/// Returns the round (from 1) at which either of them was refused, or `None`.
async fn keep_refreshing(
    sessions: &Sessions<MemoryStore>,
    clock: &TestClock,
    first: &mut Client,
    second: &mut Client,
) -> Option<usize> {
    let rounds = usize::try_from(29 * 24 * 60 * 60 / REFRESH_EVERY).expect("fits");
    for round in 1..=rounds {
        clock.advance(REFRESH_EVERY);
        if first.refresh(sessions).await.is_err() || second.refresh(sessions).await.is_err() {
            return Some(round);
        }
    }
    None
}

#[tokio::test]
async fn a_thiefs_replay_just_after_the_victims_refresh_is_detected_after_the_window() {
    // The review's attack 1, inverted. The victim rotates A → B; nine seconds later, inside the
    // window, the thief replays a copy of A and gets C. Before the fix B and C were two
    // permanent lineages: 29 days of refreshing on both sides, no refusal, no `reuse` row.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let a = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    let stolen = a.refresh_token.as_str().to_owned();

    let mut victim = Client::holding(&a);
    victim.refresh(&sessions).await.expect("the victim rotates");
    clock.advance(9);
    let mut thief = Client::holding(
        &sessions
            .refresh(&stolen)
            .await
            .expect("the replay is inside the window"),
    );
    assert_eq!(
        store.live_in(a.family_id),
        2,
        "two lineages, for one window"
    );

    // Whichever of them refreshes first after the window supersedes the other, whose next
    // refresh is reuse: detected in the first round.
    assert_eq!(
        keep_refreshing(&sessions, &clock, &mut victim, &mut thief).await,
        Some(1)
    );
    assert_eq!(store.live_in(a.family_id), 0, "the family is swept");
    assert!(
        store
            .rows()
            .iter()
            .any(|row| row.revoked_reason == Some(RevokedReason::Reuse)),
        "a reuse sweep happened"
    );
    // Only the password holder gets back in.
    assert_eq!(refused(thief.refresh(&sessions).await), Refused::Reuse);
    assert_eq!(refused(victim.refresh(&sessions).await), Refused::Reuse);
}

#[tokio::test]
async fn a_thief_going_first_with_the_victim_inside_the_window_is_detected_after_it() {
    // The review's attack 2, inverted. The thief uses a stolen A just before the victim's
    // scheduled refresh, so the victim's own A lands in the window three seconds later. Before
    // the fix neither was ever refused.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let a = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");

    let mut thief = Client::holding(&a);
    let mut victim = Client::holding(&a);
    thief.refresh(&sessions).await.expect("the thief rotates");
    clock.advance(3);
    victim
        .refresh(&sessions)
        .await
        .expect("the victim is inside the window");
    assert_eq!(store.live_in(a.family_id), 2);

    // And the other order of refreshing, so neither party's position decides it.
    assert_eq!(
        keep_refreshing(&sessions, &clock, &mut thief, &mut victim).await,
        Some(1)
    );
    assert_eq!(store.live_in(a.family_id), 0);
}

#[tokio::test]
async fn after_any_grace_event_at_most_one_lineage_survives_one_access_ttl_of_normal_use() {
    // A legitimate client racing itself, with 1 to 8 losers, each landing anywhere in the
    // window. It keeps one token and refreshes on schedule: after one access TTL exactly one
    // lineage is live, and the client goes on refreshing with no false reuse.
    for losers in 1..=8_i64 {
        for kept in 0..=losers {
            let (store, clock) = (MemoryStore::new(), TestClock::new());
            let sessions = sessions(&store, &clock);
            let a = sessions
                .start(Uuid::now_v7(), Guard::Active)
                .await
                .expect("started");
            let mut issued = vec![
                sessions
                    .refresh(a.refresh_token.as_str())
                    .await
                    .expect("rotated"),
            ];
            for loser in 0..losers {
                // Spread across the window.
                clock.advance(if loser == 0 { 0 } else { GRACE / losers });
                issued.push(
                    sessions
                        .refresh(a.refresh_token.as_str())
                        .await
                        .expect("inside the window"),
                );
            }
            let kept = usize::try_from(kept).expect("small");
            let mut client = Client::holding(&issued[kept]);

            clock.advance(ACCESS_TTL);
            client
                .refresh(&sessions)
                .await
                .expect("the kept token refreshes");
            assert_eq!(
                store.live_in(a.family_id),
                1,
                "{losers} losers, kept #{kept}: one lineage after one access TTL"
            );
            for _ in 0..12 {
                clock.advance(REFRESH_EVERY);
                client
                    .refresh(&sessions)
                    .await
                    .expect("never a false reuse");
                assert_eq!(store.live_in(a.family_id), 1);
            }
        }
    }
}

#[tokio::test]
async fn grace_successors_live_for_exactly_one_window() {
    // A rotation *inside* the window leaves the window's other successors alone: they are the
    // losers of the race the window is for. The first rotation after it supersedes them.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let a = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    let b = sessions
        .refresh(a.refresh_token.as_str())
        .await
        .expect("rotated");
    clock.advance(1);
    let c = sessions
        .refresh(a.refresh_token.as_str())
        .await
        .expect("inside the window");
    clock.advance(1);
    let b2 = sessions
        .refresh(b.refresh_token.as_str())
        .await
        .expect("rotated inside the window");
    assert!(
        store
            .row(c.refresh_token.as_str())
            .is_some_and(|row| row.revoked_at.is_none()),
        "C is one second old: still inside its window"
    );

    // C's own window (from its creation) is GRACE seconds; one past it, a rotation supersedes.
    clock.advance(GRACE);
    let b3 = sessions
        .refresh(b2.refresh_token.as_str())
        .await
        .expect("rotated after the window");
    assert_eq!(
        store
            .row(c.refresh_token.as_str())
            .and_then(|row| row.revoked_reason),
        Some(RevokedReason::Superseded)
    );
    assert_eq!(store.live_in(a.family_id), 1);
    assert_eq!(
        refused(sessions.refresh(c.refresh_token.as_str()).await),
        Refused::Reuse,
        "a superseded token is never inside the window, however recent"
    );
    assert_eq!(
        refused(sessions.refresh(b3.refresh_token.as_str()).await),
        Refused::Reuse
    );
}

#[tokio::test]
async fn superseding_touches_only_the_rotating_family() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    let phone = sessions.start(user, Guard::Active).await.expect("started");
    let laptop = sessions.start(user, Guard::Active).await.expect("started");
    clock.advance(ACCESS_TTL);
    sessions
        .refresh(phone.refresh_token.as_str())
        .await
        .expect("rotated");
    assert_eq!(
        store.live_in(laptop.family_id),
        1,
        "another device is another family"
    );
    sessions
        .refresh(laptop.refresh_token.as_str())
        .await
        .expect("the laptop still refreshes");
}

// -------------------------------------------------------------------------------------------------
// The slice 1 security review's F2: every write serialized per user
// -------------------------------------------------------------------------------------------------

/// Pause a rotation of `presented` between its spend and its insert, run `revoke_all(user,
/// reason)` against it, and return whether the revoke finished while the rotation was paused.
async fn revoke_during_a_paused_rotation(
    store: &MemoryStore,
    sessions: &Arc<Sessions<MemoryStore>>,
    presented: &str,
    user: Uuid,
    reason: RevokedReason,
) -> (bool, Session) {
    let mut pause = store.pause_next_rotation();
    let rotating = {
        let sessions = Arc::clone(sessions);
        let presented = presented.to_owned();
        tokio::spawn(async move { sessions.refresh(&presented).await })
    };
    pause.spent().await;
    let mut revoking = {
        let sessions = Arc::clone(sessions);
        tokio::spawn(async move { sessions.revoke_all(user, reason).await })
    };
    // Under the contract the revoke cannot finish while the rotation holds the user: give it
    // ample time to prove it waits. Under per-family locking it takes no lock and finishes.
    let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut revoking).await;
    let finished_during_pause = early.is_ok();
    pause.resume();
    let rotated = rotating
        .await
        .expect("joined")
        .expect("the rotation won before the revoke");
    match early {
        Ok(revoked) => revoked.expect("joined").expect("revoked"),
        Err(_) => revoking.await.expect("joined").expect("revoked"),
    };
    (finished_during_pause, rotated)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_or_sign_out_everywhere_racing_a_rotation_leaves_no_live_token() {
    for reason in [RevokedReason::Reset, RevokedReason::SignoutAll] {
        let (store, clock) = (MemoryStore::new(), TestClock::new());
        let sessions = Arc::new(sessions(&store, &clock));
        let user = Uuid::now_v7();
        let attacker = sessions.start(user, Guard::Active).await.expect("started");
        let _other_device = sessions.start(user, Guard::Active).await.expect("started");

        let (finished_during_pause, rotated) = revoke_during_a_paused_rotation(
            &store,
            &sessions,
            attacker.refresh_token.as_str(),
            user,
            reason,
        )
        .await;
        assert!(
            !finished_during_pause,
            "{reason:?}: revoke_user ran between a rotation's spend and its insert"
        );
        assert_eq!(
            store.live_for_user(user),
            0,
            "{reason:?}: no token of the user is live"
        );
        assert_eq!(
            store
                .row(rotated.refresh_token.as_str())
                .and_then(|row| row.revoked_reason),
            Some(reason),
            "the racing rotation's successor was reached"
        );
        assert_eq!(
            refused(sessions.refresh(rotated.refresh_token.as_str()).await),
            Refused::Ended
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_family_serialization_leaves_a_live_token_which_is_why_the_contract_is_per_user() {
    // The negative control: the same race against a store locking per family (the shape the
    // review rejected) leaves the successor live. It proves the test above drives the real
    // interleaving rather than passing because nothing raced.
    let store = MemoryStore::with_serialization(crate::testing::Serialization::PerFamily);
    let clock = TestClock::new();
    let sessions = Arc::new(sessions(&store, &clock));
    let user = Uuid::now_v7();
    let attacker = sessions.start(user, Guard::Active).await.expect("started");

    let (finished_during_pause, rotated) = revoke_during_a_paused_rotation(
        &store,
        &sessions,
        attacker.refresh_token.as_str(),
        user,
        RevokedReason::Reset,
    )
    .await;
    assert!(finished_during_pause);
    assert_eq!(
        store.live_for_user(user),
        1,
        "the attacker's successor survived"
    );
    assert!(
        store
            .row(rotated.refresh_token.as_str())
            .is_some_and(|row| row.revoked_at.is_none())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_logout_racing_a_rotation_waits_for_it_and_revokes_the_successor() {
    // `revoke_family` is a write of the user too, so it is serialized the same way.
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = Arc::new(sessions(&store, &clock));
    let session = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");

    let mut pause = store.pause_next_rotation();
    let rotating = {
        let sessions = Arc::clone(&sessions);
        let token = session.refresh_token.as_str().to_owned();
        tokio::spawn(async move { sessions.refresh(&token).await })
    };
    pause.spent().await;
    let mut logging_out = {
        let sessions = Arc::clone(&sessions);
        let token = session.refresh_token.as_str().to_owned();
        tokio::spawn(async move { sessions.logout(&token).await })
    };
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), &mut logging_out)
            .await
            .is_err(),
        "the logout waited for the rotation"
    );
    pause.resume();
    rotating.await.expect("joined").expect("rotated");
    assert!(logging_out.await.expect("joined").expect("ran"));
    assert_eq!(store.live_in(session.family_id), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_racing_a_sweep_never_leaves_a_live_token_in_the_swept_family() {
    // A thief replays a long-spent token (a sweep) while the victim's tab refreshes inside the
    // window (an extension). Whichever order the store serialises them in, the family ends dead
    // or the extension was refused: never a live member in a family that was swept.
    for _ in 0..20 {
        let (store, clock) = (MemoryStore::new(), TestClock::new());
        let sessions = Arc::new(sessions(&store, &clock));
        let first = sessions
            .start(Uuid::now_v7(), Guard::Active)
            .await
            .expect("started");
        let second = sessions
            .refresh(first.refresh_token.as_str())
            .await
            .expect("rotated");
        // `third` is the family's live member, which is what admits `second` to the window.
        let _third = sessions
            .refresh(second.refresh_token.as_str())
            .await
            .expect("rotated");
        // `first` is long spent; `second` was spent just now.
        store.age_revocation(first.refresh_token.as_str(), GRACE * 10);

        let thief = {
            let sessions = Arc::clone(&sessions);
            let token = first.refresh_token.as_str().to_owned();
            tokio::spawn(async move { sessions.refresh(&token).await })
        };
        let victim = {
            let sessions = Arc::clone(&sessions);
            let token = second.refresh_token.as_str().to_owned();
            tokio::spawn(async move { sessions.refresh(&token).await })
        };
        assert_eq!(refused(thief.await.expect("joined")), Refused::Reuse);
        let victim = victim.await.expect("joined");
        // Either the extension landed before the sweep, and the sweep then revoked it too, or it
        // came after and was refused. Never a live member after.
        if victim.is_err() {
            assert_eq!(refused(victim), Refused::Reuse);
        }
        assert_eq!(store.live_in(first.family_id), 0);
    }
}

#[tokio::test]
async fn revoke_all_ends_every_family_with_the_reason_given() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    let a = sessions.start(user, Guard::Active).await.expect("started");
    let b = sessions.start(user, Guard::Active).await.expect("started");
    assert_eq!(
        sessions
            .revoke_all(user, RevokedReason::SignoutAll)
            .await
            .expect("ran"),
        2
    );
    for session in [a, b] {
        assert_eq!(
            refused(sessions.refresh(session.refresh_token.as_str()).await),
            Refused::Ended
        );
    }
}

#[test]
fn revoked_reasons_round_trip_their_column_spelling() {
    for reason in [
        RevokedReason::Rotated,
        RevokedReason::Logout,
        RevokedReason::Reuse,
        RevokedReason::Reset,
        RevokedReason::SignoutAll,
        RevokedReason::Deactivated,
        RevokedReason::Superseded,
        RevokedReason::PasswordChange,
    ] {
        assert_eq!(RevokedReason::parse(reason.as_str()), Some(reason));
    }
    assert_eq!(
        RevokedReason::PasswordChange.as_str(),
        "password_change",
        "ADR 0031's column spelling"
    );
    assert_eq!(RevokedReason::parse("stolen"), None);
}

// -------------------------------------------------------------------------------------------------
// The credential guard (RT-64 slice 4 §6.1): a sign-in's insert re-checks the password it checked
// -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_credential_guard_refuses_an_insert_after_the_credential_changed() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    store.set_credential(user, Some("$argon2id$old"));

    let checked = Guard::Credential(Some("$argon2id$old".to_owned()));
    sessions
        .start(user, checked.clone())
        .await
        .expect("the credential is the one checked");

    // A change (or reset) commits between the check and the insert.
    store.set_credential(user, Some("$argon2id$new"));
    assert_eq!(
        refused(sessions.start(user, checked).await),
        Refused::Deactivated,
        "a session started from the old password must not exist"
    );
    assert_eq!(store.live_for_user(user), 1, "only the first family");

    // `Active` does not look at the credential: registration without verification.
    sessions
        .start(user, Guard::Active)
        .await
        .expect("no credential was checked");
}

#[tokio::test]
async fn a_credential_guard_of_none_means_no_password_identity() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();

    sessions
        .start(user, Guard::Credential(None))
        .await
        .expect("no identity, as checked");
    assert_eq!(
        refused(
            sessions
                .start(user, Guard::Credential(Some("$argon2id$x".to_owned())))
                .await
        ),
        Refused::Deactivated,
        "a credential was checked, and the account has none"
    );

    store.set_credential(user, Some("$argon2id$x"));
    assert_eq!(
        refused(sessions.start(user, Guard::Credential(None)).await),
        Refused::Deactivated,
        "a password identity appeared after the caller saw none"
    );
    sessions
        .start(user, Guard::Credential(Some("$argon2id$x".to_owned())))
        .await
        .expect("the credential that is there");
}

#[tokio::test]
async fn a_credential_guard_still_refuses_a_deactivated_user() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    store.set_credential(user, Some("$argon2id$c"));
    store.deactivate(user);
    assert_eq!(
        refused(
            sessions
                .start(user, Guard::Credential(Some("$argon2id$c".to_owned())))
                .await
        ),
        Refused::Deactivated
    );
    assert!(store.rows().is_empty());
}

#[test]
fn a_guard_never_prints_the_credential() {
    let guard = Guard::Credential(Some("$argon2id$v=19$secret-looking".to_owned()));
    assert!(!format!("{guard:?}").contains("secret-looking"));
}

#[tokio::test]
async fn mint_stores_nothing_and_hands_back_the_row_it_describes() {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let user = Uuid::now_v7();
    let (row, session) = sessions.mint(user);

    assert!(
        store.rows().is_empty(),
        "the caller's transaction inserts it"
    );
    assert_eq!(row.user_id, user);
    assert_eq!(session.user_id, user);
    assert_eq!(row.family_id, session.family_id);
    assert_eq!(row.hash, TokenHash::of(session.refresh_token.as_str()));
    assert_eq!(row.expires_at, session.expires_at);
    assert_eq!(row.expires_at - row.created_at, Duration::days(30));
    let (other, _) = sessions.mint(user);
    assert_ne!(other.family_id, row.family_id, "a fresh family each time");

    // Inserted the way a store transaction would, it is an ordinary session.
    assert!(store.insert(row, Guard::Active).await.expect("inserted"));
    sessions
        .refresh(session.refresh_token.as_str())
        .await
        .expect("it refreshes");
}

// -------------------------------------------------------------------------------------------------
// Quieter logs (§6.5): a token a terminal write revoked is a device that was not told yet
// -------------------------------------------------------------------------------------------------

/// Every event's level and message on this thread, while installed, and every
/// `revoked_seconds_ago` field.
#[derive(Clone, Default)]
struct Events {
    events: Arc<Mutex<Vec<(tracing::Level, String)>>>,
    ages: Arc<Mutex<Vec<i64>>>,
}

impl Events {
    fn take(&self) -> Vec<(tracing::Level, String)> {
        std::mem::take(&mut *self.events.lock().expect("events"))
    }

    fn ages(&self) -> Vec<i64> {
        std::mem::take(&mut *self.ages.lock().expect("ages"))
    }
}

struct MessageOf(String, Option<i64>);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        if field.name() == "revoked_seconds_ago" {
            self.1 = Some(value);
        }
    }
}

impl tracing::Subscriber for Events {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = MessageOf(String::new(), None);
        event.record(&mut message);
        if let Some(age) = message.1 {
            self.ages.lock().expect("ages").push(age);
        }
        self.events
            .lock()
            .expect("events")
            .push((*event.metadata().level(), message.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Start a family, rotate it once, revoke the spent token's row as `reason` says, and present
/// it again — outside the window, so the grace path never applies. The refusal, what was
/// logged (and every `revoked_seconds_ago`), how many family sweeps ran, and how many tokens of
/// the family are live.
async fn present_a_token_revoked_as(
    reason: Option<RevokedReason>,
) -> (
    Refused,
    Vec<(tracing::Level, String)>,
    Vec<i64>,
    usize,
    usize,
) {
    let (store, clock) = (MemoryStore::new(), TestClock::new());
    let sessions = sessions(&store, &clock);
    let first = sessions
        .start(Uuid::now_v7(), Guard::Active)
        .await
        .expect("started");
    let second = sessions
        .refresh(first.refresh_token.as_str())
        .await
        .expect("rotated");
    store.set_revoked_reason(first.refresh_token.as_str(), reason);
    clock.advance(GRACE + 1);

    let events = Events::default();
    let sweeps_before = store.family_revocations();
    let refusal = {
        let _installed = tracing::subscriber::set_default(events.clone());
        refused(sessions.refresh(first.refresh_token.as_str()).await)
    };
    let sweeps = store.family_revocations() - sweeps_before;
    (
        refusal,
        events.take(),
        events.ages(),
        sweeps,
        store.live_in(second.family_id),
    )
}

#[tokio::test]
async fn a_token_a_terminal_write_revoked_is_refused_as_ended_without_a_sweep() {
    // Reset and deactivation end every device at once: `info`, or every device would page
    // someone. Sign-out, sign out everywhere and a change are what a user does to cut off a
    // thief: a replay of those stays a `warn`, under a message of its own (review of #125,
    // LOW-4). Neither sweeps: the family has no live member left.
    for (reason, level, message) in [
        (
            RevokedReason::Reset,
            tracing::Level::INFO,
            "session ended: reset",
        ),
        (
            RevokedReason::Deactivated,
            tracing::Level::INFO,
            "session ended: deactivated",
        ),
        (
            RevokedReason::Logout,
            tracing::Level::WARN,
            "refresh token replayed after the session was ended: logout",
        ),
        (
            RevokedReason::SignoutAll,
            tracing::Level::WARN,
            "refresh token replayed after the session was ended: signout_all",
        ),
        (
            RevokedReason::PasswordChange,
            tracing::Level::WARN,
            "refresh token replayed after the session was ended: password_change",
        ),
    ] {
        assert!(reason.ends_the_family(), "{reason:?}");
        assert_eq!(
            reason.is_a_theft_signal_when_replayed(),
            level == tracing::Level::WARN,
            "{reason:?}"
        );
        let (refusal, events, ages, sweeps, _) = present_a_token_revoked_as(Some(reason)).await;
        assert_eq!(refusal, Refused::Ended, "{reason:?}");
        assert_eq!(sweeps, 0, "{reason:?}: the family sweep is skipped");
        assert_eq!(
            events,
            vec![(level, message.to_owned())],
            "{reason:?}: exactly one event, at its level, never the reuse message"
        );
        // How long after the revocation it came back, for alerting that keys on a replay
        // arriving well after the session ended (review of #125, NEW-3).
        assert_eq!(ages, vec![GRACE + 1], "{reason:?}: revoked_seconds_ago");
    }
    for reason in [
        RevokedReason::Rotated,
        RevokedReason::Reuse,
        RevokedReason::Superseded,
    ] {
        assert!(!reason.is_a_theft_signal_when_replayed(), "{reason:?}");
    }
}

#[tokio::test]
async fn rotated_superseded_reuse_and_unknown_reasons_still_warn_and_sweep() {
    for reason in [
        Some(RevokedReason::Rotated),
        Some(RevokedReason::Superseded),
        Some(RevokedReason::Reuse),
        // A spelling this build cannot read: a newer replica's. Not known to be terminal, so
        // the safe answer — the sweep — stands.
        None,
    ] {
        if let Some(reason) = reason {
            assert!(!reason.ends_the_family(), "{reason:?}");
        }
        let (refusal, events, _, sweeps, live) = present_a_token_revoked_as(reason).await;
        assert_eq!(refusal, Refused::Reuse, "{reason:?}");
        assert_eq!(sweeps, 1, "{reason:?}: the family is swept");
        assert_eq!(live, 0, "{reason:?}: the live successor went with it");
        assert!(
            events
                .iter()
                .any(|(level, message)| *level == tracing::Level::WARN
                    && message == "refresh token reuse detected; revoking the family"),
            "{reason:?}: {events:?}"
        );
    }
}
