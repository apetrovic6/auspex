//! The sweeper: expired rows leave the database (`docs/adr/0031`, RT-125).
//!
//! fishing never deleted a refresh token, and an issuer that never deletes one grows by a row per
//! refresh per user for as long as it runs. [`spawn_sweeper`] runs [`sweep_once`] every
//! `[auth.sweeper] interval_seconds` for the life of the process.
//!
//! # What goes, and when
//!
//! `R` is `[auth.sweeper] retention_seconds` (a week by default, never under a day), the cutoff is
//! `now - R`, and a refresh token's family is **live** while it has a member with `revoked_at IS
//! NULL` and `expires_at > cutoff`: a family counts as live until `R` after its last unrevoked
//! member expires. (Judged against `now` instead, a rotation that found its token live just
//! before expiry could commit its successor after the sweep had judged the family dead, and the
//! victim's old row would go. `R >= 1 day` covers a rotation's latency and any clock skew.)
//!
//! - **`refresh_tokens`:** `expires_at < cutoff`, `revoked_at` null or before the cutoff, **and
//!   its family is not live.** A row therefore goes at the latest of its expiry plus `R`, its
//!   revocation plus `R`, and its family's death (its last unrevoked member's expiry plus `R`).
//! - **`one_time_tokens`:** `expires_at < cutoff` or `used_at < cutoff`.
//! - **`outbound_email`:** not here. The sender deletes a sent or given-up row [`super::mail::RETENTION`]
//!   after it was queued, in every pass it makes (RT-90), so a second deleter would only race it.
//!
//! # Why that cannot cost reuse detection
//!
//! Reuse detection reads a **spent** row: a presented token found revoked is either inside the
//! grace window (a race the client ran with itself) or reuse, and reuse revokes the family. The
//! check for revocation runs *before* the check for expiry, so a spent token presented after its
//! own expiry is still reuse. Deleting a row turns that token into an *unknown* one, which is
//! refused with the same answer on the wire and revokes nothing. So the question is what a
//! deleted row was still protecting.
//!
//! - **No live token is ever touched.** A live member has `revoked_at IS NULL` and
//!   `expires_at > now`, and `now` is after the cutoff.
//! - **The grace window cannot reach a deleted row.** It needs a `rotated` row spent within
//!   `refresh_grace_seconds` (under the access TTL, at most an hour) of now. A row `R >= 1 day`
//!   past *both* its expiry and its revocation was spent far outside it. `R`'s floor
//!   (`MIN_SWEEP_RETENTION_SECONDS`) is what makes this true under any clock skew.
//! - **While a family is live, none of its rows is deleted, however old.** A rotation expires
//!   its predecessor's lifetime in the past but the family goes on: a thief who rotates a stolen
//!   token keeps the family alive, and the victim's copy is a spent row of it. If that row were
//!   swept, the victim returning after its expiry plus `R` would present an *unknown* token,
//!   revoke nothing, and leave the thief signed in. Kept, the same return is reuse and signs the
//!   thief out (the supersede rule's promise). So a spent row is deleted only once nothing of
//!   its family can be rotated any more.
//! - **A dead family's rows hold nothing.** A family is dead once its last unrevoked member expired
//!   more than `R` ago. A rotation needs a token it finds unrevoked and unexpired, and `R >= 1
//!   day` is far longer than a rotation takes, so a dead family stays dead. Replaying one of its
//!   rows revokes nothing either way: the sweep of the family is a no-op, and the only loss is
//!   the `warn`. (A family whose members were all revoked by a terminal write, a logout, a reset,
//!   "sign out everywhere", a password change or a deactivation, has no unrevoked member and is
//!   dead at once; its rows go `R` after both their times.)
//!
//! # What an active family costs
//!
//! Nothing caps a family's life: every rotation mints a successor expiring a full
//! `refresh_token_ttl_seconds` from then, so a session that is used often enough never dies. It
//! then keeps **one row per refresh for as long as it lives** (a client refreshing at the access
//! TTL of 15 minutes is about 35 000 rows a year), and the sweeper deletes them all `R` after the
//! session's last token expires or is revoked (logout, reuse, a password change). The row count
//! is bounded by the sessions, not by the retention. Each row is small and the live-member check
//! is an index probe, but a pass's first statement reads the index from the oldest expiry and
//! probes every such row old enough to qualify before it reaches a deletable one: with 450 000 of
//! them above 5 000 deletable rows it took 1.6 s, and the pass's later statements (which start at
//! the high-water mark) 1 to 22 ms each. Without the mark every statement paid the 1.3 to 1.7 s,
//! and a pass that finds nothing still pays one first statement. An
//! absolute family lifetime would bound both; that is a product decision (it signs users out) and not made here.
//!
//! Replicas and races: every delete is `DELETE … WHERE id IN (SELECT … FOR UPDATE SKIP LOCKED)`.
//! Two sweepers (several replicas) take disjoint rows, delete nothing twice and wait for no one,
//! so there is no advisory lock to hold (a session lock on a pooled connection is released by
//! the pool, not by the task). A row a reuse sweep or a rotation is writing is locked and
//! skipped; one that committed between the subquery's read and its lock is re-checked against its
//! new values, and a revocation moves `revoked_at` past the cutoff, so it stays. A family the
//! check found dead (nothing unrevoked expiring after the cutoff) gains no member afterwards: a
//! rotation needs a live token, and the last one expired more than `R` ago.
//!
//! # Batches
//!
//! Each statement removes at most `batch_size` rows, committed on its own (for
//! `refresh_tokens`, oldest expiry first), so a first run on a table that never had a sweep
//! (millions of rows) holds no long lock and writes no giant transaction. A pass stops after
//! [`MAX_BATCHES`] statements per table and the next one carries on; a short pause between full
//! batches leaves the pool and the disk to sign-ins.
//!
//! For `refresh_tokens` a pass carries a **high-water mark**: the largest `expires_at` a batch
//! deleted. Later statements of the pass start there (`t.expires_at >= mark`), so the pass walks
//! the index once instead of re-probing every live-family row from the oldest expiry in each
//! statement. A row below the mark that `SKIP LOCKED` passed over is left for the next pass.
//!
//! # Indexes
//!
//! `refresh_tokens (expires_at)` (the migration) serves the sweep's range, and the existing
//! partial index `refresh_tokens_family (family_id) WHERE revoked_at IS NULL` serves the
//! live-member check, so a pass over `refresh_tokens` reads an index range and probes, not the
//! table.
//!
//! `one_time_tokens` has **no index** beyond its keys, so each pass reads the whole table (a
//! sequential scan, hourly, of a table the sweeper holds to about `R` of links; a scan of
//! 200 000 rows measured 56 ms). It has no `(user_id)` index either (the
//! RT-64 design deferred it to this task). Three writes filter by user and scan the table for it:
//! the spend of a user's unused links in a reset, a password change and a deactivation (rare), the
//! sender's supersede of older reset links on **every delivered reset mail**, and the
//! registration's replacement of an unverified account's verify link. Each costs one scan of
//! the table, 56 ms at 200 000 rows, and the table is held to about a week of links. The sweeper does not make them
//! slower (it only bounds the table), so the index is left out until a measurement of a real
//! product says that scan matters. Add `CREATE INDEX CONCURRENTLY one_time_tokens_user ON
//! one_time_tokens (user_id)` then.

use std::time::Duration;

use accounts::settings::SweeperSettings;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, Value};

use super::Accounts;

/// Statements one pass runs per table.
///
/// With the default batch that is 100 000 rows a table an hour at the slowest, far above what
/// sessions and links make; a backlog older than that drains over a few passes, not one long one.
pub const MAX_BATCHES: usize = 100;

/// Between two full batches: a breath for the pool, the disk and the replicas.
const PAUSE: Duration = Duration::from_millis(100);

/// After the process starts, before the first pass, at most. A service that restarts more often
/// than its interval would otherwise never sweep.
const FIRST_PASS_AFTER: Duration = Duration::from_secs(60);

/// What one pass deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    /// `refresh_tokens` rows.
    pub refresh_tokens: u64,
    /// `one_time_tokens` rows.
    pub one_time_tokens: u64,
}

fn statement(sql: &str, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

/// The refresh tokens past the cutoff, in no live family, oldest expiry first (the order of the
/// index) from `$3`, the pass's high-water mark (NULL at first: unbounded, so rows from before
/// 1970 are swept too; `COALESCE` of a parameter stays an index bound). `$1` the cutoff, `$2` the
/// batch. The `NOT EXISTS` is a probe of `refresh_tokens_family`, judging liveness against the
/// cutoff (see the module notes). `RETURNING expires_at` feeds the mark.
const REFRESH_TOKENS: &str = "DELETE FROM refresh_tokens WHERE id IN ( \
         SELECT t.id FROM refresh_tokens t \
         WHERE t.expires_at < $1 AND t.expires_at >= COALESCE($3, '-infinity'::timestamptz) \
           AND (t.revoked_at IS NULL OR t.revoked_at < $1) \
           AND NOT EXISTS ( \
               SELECT 1 FROM refresh_tokens l \
               WHERE l.family_id = t.family_id AND l.revoked_at IS NULL AND l.expires_at > $1 \
           ) \
         ORDER BY t.expires_at LIMIT $2 FOR UPDATE OF t SKIP LOCKED \
     ) RETURNING expires_at";

/// The one-time tokens past the cutoff. `$1` the cutoff, `$2` the batch. No `ORDER BY`: with no
/// index to follow, sorting every dead row to take the first batch would cost more than the
/// delete. A sequential scan, as the module's notes say.
const ONE_TIME_TOKENS: &str = "DELETE FROM one_time_tokens WHERE id IN ( \
         SELECT id FROM one_time_tokens \
         WHERE expires_at < $1 OR used_at < $1 \
         LIMIT $2 FOR UPDATE SKIP LOCKED \
     )";

/// Delete one table's dead rows in batches, at most [`MAX_BATCHES`] statements. `total` is the
/// rows deleted so far, kept when a later batch fails.
///
/// With `mark` the statement is the refresh one: its third value is the high-water mark (the
/// largest `expires_at` deleted so far in this pass, none at first) and its `RETURNING
/// expires_at` moves it.
async fn drain(
    db: &DatabaseConnection,
    sql: &str,
    cutoff: DateTime<Utc>,
    batch: i64,
    mark: bool,
    total: &mut u64,
) -> Result<(), DbErr> {
    let mut high_water: Option<DateTime<Utc>> = None;
    for _ in 0..MAX_BATCHES {
        let mut values: Vec<Value> = vec![cutoff.into(), batch.into()];
        let done = if mark {
            values.push(high_water.into());
            let rows = db.query_all(statement(sql, values)).await?;
            // Count the committed batch before reading it back, so a read error cannot hide it.
            let done = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            *total += done;
            for row in &rows {
                let expires: DateTime<Utc> = row.try_get("", "expires_at")?;
                high_water = high_water.max(Some(expires));
            }
            done
        } else {
            let done = db.execute(statement(sql, values)).await?.rows_affected();
            *total += done;
            done
        };
        if i64::try_from(done).unwrap_or(i64::MAX) < batch {
            break;
        }
        tokio::time::sleep(PAUSE).await;
    }
    Ok(())
}

/// A pass, with what it deleted even when part of it failed.
async fn pass(
    db: &DatabaseConnection,
    settings: &SweeperSettings,
    now: DateTime<Utc>,
) -> (Swept, Option<DbErr>) {
    let mut swept = Swept::default();
    // Past chrono's range (only possible unvalidated) keeps everything: no cutoff, no deletes.
    let Some(cutoff) = now.checked_sub_signed(settings.retention()) else {
        return (swept, None);
    };
    let batch = settings.batch_size;
    let mut first_error = None;
    for (table, sql, mark, count) in [
        (
            "refresh_tokens",
            REFRESH_TOKENS,
            true,
            &mut swept.refresh_tokens,
        ),
        (
            "one_time_tokens",
            ONE_TIME_TOKENS,
            false,
            &mut swept.one_time_tokens,
        ),
    ] {
        if let Err(error) = drain(db, sql, cutoff, batch, mark, count).await {
            tracing::warn!(%error, table, deleted = *count, "could not sweep expired rows");
            first_error.get_or_insert(error);
        }
    }
    (swept, first_error)
}

/// One pass: delete what is past `now - retention`, table by table. The tables are independent,
/// so one failing does not stop the other; the first error is returned after both ran.
///
/// `now` is a parameter so a test can place rows around the cutoff without waiting for it.
///
/// # Errors
///
/// A database error. Rows already deleted stay deleted: every batch is its own transaction.
pub async fn sweep_once(
    db: &DatabaseConnection,
    settings: &SweeperSettings,
    now: DateTime<Utc>,
) -> Result<Swept, DbErr> {
    match pass(db, settings, now).await {
        (swept, None) => Ok(swept),
        (_, Some(error)) => Err(error),
    }
}

/// Sweep every `[auth.sweeper] interval_seconds`, for the life of the process.
///
/// A database error is logged and the loop carries on, as the outbox sender does: the rows are
/// still there when the database is back. Each pass logs how many rows each table lost at `info`
/// (also when a later batch or the other table failed: what went is what went), or at `debug`
/// when there was nothing to do, so an idle issuer is quiet.
// The handle is optional, as the outbox sender's is: the task runs for the life of the process.
#[allow(clippy::must_use_candidate)]
pub fn spawn_sweeper(db: DatabaseConnection, accounts: Accounts) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let settings = accounts.settings().sweeper;
        tokio::time::sleep(settings.interval().min(FIRST_PASS_AFTER)).await;
        loop {
            // `pass` already named a failing table at `warn`.
            let (swept, _error) = pass(&db, &settings, Utc::now()).await;
            if swept == Swept::default() {
                tracing::debug!("sweep: no expired rows");
            } else {
                tracing::info!(
                    refresh_tokens = swept.refresh_tokens,
                    one_time_tokens = swept.one_time_tokens,
                    "swept expired rows"
                );
            }
            tokio::time::sleep(settings.interval()).await;
        }
    })
}
