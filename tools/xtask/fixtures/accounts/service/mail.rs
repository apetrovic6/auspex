//! The outbox: mail is a row written in the transaction that causes it, sent later.
//!
//! A handler never talks to a mail server (ADR 0031). It inserts an `outbound_email` row in the
//! same transaction as the change the mail is about, and [`spawn_sender`] drains the table through
//! an `accounts::mail::Mailer`, with retries and backoff. So a mail outage is never a slow or
//! failed sign-in, registration's timing does not depend on whether the address was taken, and a
//! crash between commit and send loses nothing.
//!
//! # No secret at rest, the outbox included
//!
//! One-time tokens are stored only as their SHA-256 (`one_time_tokens`), so a database reader — a
//! backup, a replica, a reporting role — cannot open a session with one. The outbox keeps that
//! true (security review #110 F1): a verification row holds only **whom it is for**
//! (`{"user_id": …}`), never a link. The **sender** mints the token when it sends: it stores the
//! hash, puts the raw token in the message it hands the mailer, and drops it. The raw value exists
//! only in memory between minting and sending.
//!
//! # A reset request names an address, not an account
//!
//! `RequestPasswordReset` queues one `reset_password` row for **every** valid address it is
//! given, with payload `{}`, and never reads `users` (ADR 0031): its database work is the same
//! for an unknown, unverified, deactivated or normal address by construction, not by timing
//! calibration. The sender resolves the address. No account, or a deactivated one: the row is
//! deleted with no mail, set-wise before each claim ([`drain_once`]), so such rows never take a
//! batch slot. Otherwise ([`reset`]) it checks the account's reset-mail budget, counted in the
//! database (the account's reset links minted in the last hour), mints the link, and sends. Only
//! after a **successful** send does it spend the account's older reset links (`id <` the one it
//! minted): spending them at mint would let a failed send kill the link the user already holds.
//!
//! # How long a row lives
//!
//! - **Unsent:** until it is sent, or until [`MAX_ATTEMPTS`] failed attempts (about 40 minutes of
//!   backoff), when its payload is redacted to `{}` and it is left for a person to look at. A
//!   **permanent** failure — a 5xx, an address the transport refuses, a row this build cannot
//!   render — gives up after that one attempt instead of retrying a failure that cannot change.
//! - **Sent:** the payload is redacted to `{}` in the update that marks it sent.
//! - **Either way,** a sent or given-up row is deleted [`RETENTION`] after it was queued, by the
//!   sender itself. What remains until then is a recipient, a template name, timestamps and the
//!   transport's last error: an audit trail, not a credential.
//!
//! # Delivery guarantees
//!
//! **At-least-once, with at most one duplicate per crash per row.** A pass claims rows in a short
//! transaction (a `claimed_until` lease), commits, sends with **no transaction open**, and records
//! each result in its own short transaction. A sender that dies between the relay accepting a
//! message and recording it resends that one message when its lease expires; a killed database
//! session cannot roll back a batch of results, which is what used to resend an entire batch.
//! Exactly-once would need the relay and the database to commit together, which neither offers.
//!
//! The transport is selected explicitly in `[auth.email]`. Logging remains development-only.

use std::time::Duration;

use accounts::mail::{LogMailer, MailError, Mailer, Message, OneTimeToken, Purpose};
use chrono::Utc;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, QueryResult, Statement,
    TransactionTrait,
};
use uuid::Uuid;

use super::Accounts;

/// `outbound_email.template` for the verification link.
pub const VERIFY_EMAIL: &str = "verify_email";
/// `outbound_email.template` for "someone tried to register with your address".
pub const ALREADY_REGISTERED: &str = "already_registered";
/// `outbound_email.template` for "your password was changed". Payload `{}`: the notice holds no
/// link but the public forgot-password page's.
pub const PASSWORD_CHANGED: &str = "password_changed";
/// `outbound_email.template` for a password reset request. Payload `{}`: the row names only the
/// address that was typed, and the sender decides whether it gets anything (see the module).
pub const RESET_PASSWORD: &str = "reset_password";

/// How often the sender looks for unsent mail.
const POLL: Duration = Duration::from_secs(5);
/// Attempts before a message is given up on, redacted, and left for a person to look at.
pub const MAX_ATTEMPTS: i32 = 8;
/// Rows one pass claims.
const BATCH: i64 = 20;
/// Reset rows with no live account one pass deletes before it claims.
const SWEEP: i64 = 1000;
/// How long a pass's claim on a row lasts, as a Postgres interval. Longer than the largest
/// configured SMTP deadline (300 s) so a live send never loses its lease; a dead sender's rows
/// become claimable when it expires.
const LEASE: &str = "10 minutes";
/// How long a sent or given-up row is kept, as a Postgres interval.
pub const RETENTION: &str = "7 days";

/// Build the configured transport, retaining the additional loopback guard for logging.
///
/// # Errors
/// Unsafe or invalid mail configuration.
pub fn configured_mailer(settings: &accounts::AuthSettings) -> Result<accounts::mail::ConfiguredMailer, settings::Error> {
    if matches!(settings.email.transport, Some(accounts::mail::Transport::Log)) {
        log_mailer(settings)?;
    }
    settings.email.build(std::env::var(settings::PROFILE_VAR).ok().as_deref())
}

/// The log mailer, if this process may use it.
///
/// Two conditions, because one is not enough (security review F4 of #109): the profile must be
/// explicitly `local` or `test` (an unset `APP_PROFILE` is refused, `accounts::mail::LogMailer`),
/// **and** `public_url` must be loopback, so a deployment that set the wrong profile is still
/// refused — a verification link in a deployment's log is a session for whoever reads the log.
///
/// # Errors
///
/// `settings::Error::Invalid` naming what to configure, including an unset `APP_PROFILE`: a
/// development launcher that wants the log mailer says `APP_PROFILE=local`.
pub fn log_mailer(settings: &accounts::AuthSettings) -> Result<LogMailer, settings::Error> {
    log_mailer_for(
        std::env::var(settings::PROFILE_VAR).ok().as_deref(),
        settings,
    )
}

/// [`log_mailer`] with the raw `APP_PROFILE` passed in, so the decision is testable without
/// setting a variable.
///
/// # Errors
///
/// As [`log_mailer`].
pub fn log_mailer_for(
    profile: Option<&str>,
    settings: &accounts::AuthSettings,
) -> Result<LogMailer, settings::Error> {
    let mailer = LogMailer::for_profile(profile)?;
    if !loopback(&settings.public_url) {
        return Err(settings::Error::Invalid(format!(
            "auth.email: the log mailer writes verification links to the log, and auth.public_url \
             ({:?}) is not loopback — this looks like a deployment, whatever APP_PROFILE says. \
             Configure a mail transport for it",
            settings.public_url
        )));
    }
    Ok(mailer)
}

/// Whether `url`'s host is the machine itself: `localhost`, 127.0.0.0/8 or `::1`.
fn loopback(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = authority.strip_prefix('[').map_or_else(
        || authority.split(':').next().unwrap_or_default(),
        |bracketed| bracketed.split(']').next().unwrap_or_default(),
    );
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn statement(sql: &str, values: impl IntoIterator<Item = sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

/// Queue a message, in the caller's transaction. `payload` must hold no secret: it is at rest
/// until the row is sent (see the module).
///
/// # Errors
///
/// A database error.
pub async fn enqueue(
    txn: &impl ConnectionTrait,
    recipient: &str,
    template: &str,
    payload: &serde_json::Value,
) -> Result<(), DbErr> {
    txn.execute(statement(
        "INSERT INTO outbound_email (id, recipient, template, payload) \
         VALUES ($1::uuid, $2, $3, $4::jsonb)",
        [
            Uuid::now_v7().to_string().into(),
            recipient.to_owned().into(),
            template.to_owned().into(),
            payload.to_string().into(),
        ],
    ))
    .await?;
    Ok(())
}

/// Queue a verification mail for `user` at `recipient`, in the caller's transaction. The row
/// names the user and nothing else; the sender mints the link's token when it sends.
///
/// # Errors
///
/// A database error.
pub async fn enqueue_verification(
    txn: &impl ConnectionTrait,
    recipient: &str,
    user: Uuid,
) -> Result<(), DbErr> {
    enqueue(
        txn,
        recipient,
        VERIFY_EMAIL,
        &serde_json::json!({ "user_id": user.to_string() }),
    )
    .await
}

/// The one-time token a message carries, as the sender minted it.
struct Minted {
    /// The `one_time_tokens` row: if the send fails, deleted when the relay is known never to
    /// have had the message, spent (and kept) otherwise.
    id: Uuid,
    /// For a reset link, its account: once this link is delivered, the account's older unused
    /// reset links are spent.
    supersedes_resets_of: Option<Uuid>,
}

/// What one row turned into.
enum Prepared {
    /// A message to send, and the one-time token (if any) it carries.
    Send(Message, Option<Minted>),
    /// Nothing to send any more (the account is verified, deactivated, or has another address):
    /// the row is deleted.
    Obsolete,
    /// The row cannot be rendered by this build.
    Broken(String),
}

/// Mint the verification token for `user` at `recipient`, store its hash, and build the message.
///
/// The token row is written on the pool, outside the claiming transaction, so it is committed
/// before the mail is handed over: a link that arrives works at once, however long the rest of
/// the batch takes. A crash after this and before the send leaves an unusable hash, nothing more.
async fn verification(
    db: &DatabaseConnection,
    accounts: &Accounts,
    recipient: &str,
    user: Uuid,
) -> Result<Prepared, DbErr> {
    let now = Utc::now();
    let token = OneTimeToken::generate(Purpose::VerifyEmail, now, Purpose::VerifyEmail.lifetime());
    let id = Uuid::now_v7();
    let minted = db
        .execute(statement(
            "INSERT INTO one_time_tokens (id, user_id, purpose, token_hash, email, expires_at) \
             SELECT $1::uuid, u.id, $3, $4, $5, $6 FROM users u \
             WHERE u.id = $2::uuid AND u.email = $5 \
               AND u.email_verified_at IS NULL AND u.deactivated_at IS NULL",
            [
                id.to_string().into(),
                user.to_string().into(),
                token.purpose.as_str().to_owned().into(),
                token.hash.0.to_vec().into(),
                recipient.to_owned().into(),
                token.expires_at.into(),
            ],
        ))
        .await?
        .rows_affected();
    if minted == 0 {
        return Ok(Prepared::Obsolete);
    }
    let link = accounts.verification_link(&token.token);
    Ok(Prepared::Send(
        accounts::mail::verify_email(recipient, &link),
        Some(Minted {
            id,
            supersedes_resets_of: None,
        }),
    ))
}

/// Resolve a reset request's address, and mint and build its link if it gets one.
///
/// One short transaction on the pool, committed before the mail is handed over, so a link that
/// arrives works at once:
///
/// 1. **Lock** the account at `recipient` that is not deactivated, or [`Prepared::Obsolete`]: no
///    mail for an unknown or deactivated address, and the request was answered the same either
///    way. The address and the deactivation are checked by the locking statement itself, so an
///    address change or a deactivation that commits while the sender waits for the lock is seen,
///    and no link is minted for an address the account no longer has.
/// 2. **The account's budget:** its reset links minted in the last hour, counted in the database
///    by their (version 7, time-ordered) ids against `reset_mail`. At the limit: `Obsolete`,
///    silently. Under the lock, so two senders cannot both take the last link.
/// 3. **Mint** the token.
///
/// The count is of `one_time_tokens` rows, not of a bucket in memory. A table of in-memory keys,
/// even keyed by account, can be filled with accounts an attacker registers; every account past
/// it then shares one overflow bucket that can be aimed at a victim and drained (security review
/// of #129, MEDIUM-1). A count has no table to fill, and it is the same on every replica. A
/// send that the transport knows failed before the relay had the message deletes its token, so
/// a retry is not counted twice. Any other failure (the relay may have taken the message, then
/// timed out or hung up) spends the token and keeps it, so it stays counted (RT-96). A delivered,
/// superseded or spent link keeps its row and stays counted too. A sender that dies between mint
/// and send leaves its row counted. All of these err toward less mail. The `id` range is served
/// by the primary key, so the statement reads only the last hour's tokens, whatever the table's
/// size.
async fn reset(
    db: &DatabaseConnection,
    accounts: &Accounts,
    recipient: &str,
) -> Result<Prepared, DbErr> {
    let txn = db.begin().await?;
    let Some(account) = txn
        .query_one(statement(
            "SELECT id::text AS id FROM users \
             WHERE email = $1 AND deactivated_at IS NULL FOR UPDATE",
            [recipient.to_owned().into()],
        ))
        .await?
    else {
        return Ok(Prepared::Obsolete);
    };
    let text: String = account.try_get("", "id")?;
    let user = Uuid::parse_str(&text).map_err(|error| DbErr::Type(format!("id: {error}")))?;
    let now = Utc::now();
    let window_start = minted_since(now - chrono::Duration::hours(1));
    let recent: i64 = txn
        .query_one(statement(
            "SELECT count(*) AS recent FROM one_time_tokens \
             WHERE id >= $1::uuid AND user_id = $2::uuid AND purpose = $3",
            [
                window_start.to_string().into(),
                user.to_string().into(),
                Purpose::ResetPassword.as_str().to_owned().into(),
            ],
        ))
        .await?
        .map_or(Ok(0), |row| row.try_get("", "recent"))?;
    if recent >= i64::from(accounts.settings().rate_limit.reset_mail) {
        tracing::info!("reset mail suppressed: the account's hourly budget is spent");
        return Ok(Prepared::Obsolete);
    }
    let lifetime = accounts.settings().lifetimes().reset;
    let token = OneTimeToken::generate(Purpose::ResetPassword, now, lifetime);
    let id = Uuid::now_v7();
    txn.execute(statement(
        "INSERT INTO one_time_tokens (id, user_id, purpose, token_hash, email, expires_at) \
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6)",
        [
            id.to_string().into(),
            user.to_string().into(),
            token.purpose.as_str().to_owned().into(),
            token.hash.0.to_vec().into(),
            recipient.to_owned().into(),
            token.expires_at.into(),
        ],
    ))
    .await?;
    txn.commit().await?;
    let link = accounts.reset_link(&token.token);
    Ok(Prepared::Send(
        accounts::mail::reset_password(recipient, &link, lifetime.num_minutes()),
        Some(Minted {
            id,
            supersedes_resets_of: Some(user),
        }),
    ))
}

/// The smallest version 7 UUID minted at or after `at`. Those compare by their leading 48-bit
/// millisecond timestamp, so `id >= minted_since(t)` selects the rows minted since `t`.
fn minted_since(at: chrono::DateTime<Utc>) -> Uuid {
    let millis = u64::try_from(at.timestamp_millis()).unwrap_or_default();
    uuid::Builder::from_unix_timestamp_millis(millis, &[0; 10]).into_uuid()
}

/// The message a row describes.
async fn prepare(
    db: &DatabaseConnection,
    accounts: &Accounts,
    recipient: &str,
    template: &str,
    payload: &serde_json::Value,
) -> Result<Prepared, DbErr> {
    match template {
        RESET_PASSWORD => reset(db, accounts, recipient).await,
        VERIFY_EMAIL => {
            let user = payload
                .get("user_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|text| Uuid::parse_str(text).ok());
            match user {
                Some(user) => verification(db, accounts, recipient, user).await,
                None => Ok(Prepared::Broken("a verification row without a user".to_owned())),
            }
        }
        ALREADY_REGISTERED => Ok(Prepared::Send(
            accounts::mail::already_registered(recipient),
            None,
        )),
        PASSWORD_CHANGED => Ok(Prepared::Send(
            accounts::mail::password_changed(recipient, &accounts.forgot_link()),
            None,
        )),
        _ => Ok(Prepared::Broken(format!("unknown template {template:?}"))),
    }
}

/// Send what is due, once. Returns how many rows were sent.
///
/// A pass is three phases, and no transaction is open across SMTP:
///
/// 1. **Claim**, in one short transaction: up to [`BATCH`] due rows are leased with
///    `claimed_until` and the transaction commits. `FOR UPDATE SKIP LOCKED` means two replicas
///    never claim the same row; the lease means a row claimed by a sender that dies is retried
///    after it expires. A pass also deletes reset requests for addresses with no live account, and
///    sweeps rows that will never be sent again.
/// 2. **Send**, with no transaction open. Minting a one-time token is its own committed write, as
///    before, so a delivered link works immediately.
/// 3. **Record** each outcome in its own short transaction.
///
/// The guarantee is at-least-once, not exactly-once: a crash between the relay accepting a
/// message and the row being marked sent resends that one message after the lease expires. That
/// is at most one duplicate per crash per row. The alternative — holding the claim's transaction
/// across SMTP — makes one killed session roll back every result in the batch, resending all of
/// them.
///
/// A failed attempt waits `attempts² × 30 s` before the next. A permanent failure gives up after
/// that one attempt. A sent row's payload is redacted as it is marked sent, a row that gives up
/// is redacted too, and both are deleted after [`RETENTION`] (see the module).
///
/// # Errors
///
/// A database error. A transport error is recorded on the row, not returned.
pub async fn drain_once(
    db: &DatabaseConnection,
    accounts: &Accounts,
    mailer: &impl Mailer,
) -> Result<usize, DbErr> {
    Ok(drain_batch(db, accounts, mailer).await?.1)
}

/// One pass: `(claimed, sent)`. `claimed` is what [`spawn_sender`] uses to decide whether to poll
/// again immediately instead of sleeping.
async fn drain_batch(
    db: &DatabaseConnection,
    accounts: &Accounts,
    mailer: &impl Mailer,
) -> Result<(i64, usize), DbErr> {
    let txn = db.begin().await?;
    // Reset requests for an address with no live account get no mail whatever happens, so they
    // are deleted set-wise before the claim instead of each taking a batch slot and a round trip
    // of its own (security review of #129, LOW-2 and LOW-3): a flood of made-up addresses costs
    // the sender one statement per pass, and real mail does not queue behind it. Oldest first,
    // at most `SWEEP` a pass so the claiming transaction stays short; rows another pass has
    // leased are left to it.
    txn.execute(statement(
        "DELETE FROM outbound_email WHERE id IN ( \
             SELECT o.id FROM outbound_email o \
             WHERE o.sent_at IS NULL AND o.template = $1 AND o.attempts < $2 \
               AND (o.claimed_until IS NULL OR o.claimed_until <= now()) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM users u \
                   WHERE u.email = o.recipient AND u.deactivated_at IS NULL \
               ) \
             ORDER BY o.created_at, o.id LIMIT $3 FOR UPDATE OF o SKIP LOCKED \
         )",
        [RESET_PASSWORD.into(), MAX_ATTEMPTS.into(), SWEEP.into()],
    ))
    .await?;
    let rows = txn
        .query_all(statement(
            &format!(
                "UPDATE outbound_email SET claimed_until = now() + interval '{LEASE}' \
                 WHERE id IN ( \
                     SELECT id FROM outbound_email \
                     WHERE sent_at IS NULL AND attempts < $1 \
                       AND (claimed_until IS NULL OR claimed_until <= now()) \
                       AND created_at + (attempts * attempts) * interval '30 seconds' <= now() \
                     ORDER BY created_at, id LIMIT $2 FOR UPDATE SKIP LOCKED \
                 ) \
                 RETURNING id::text AS id, recipient, template, payload::text AS payload, attempts"
            ),
            [MAX_ATTEMPTS.into(), BATCH.into()],
        ))
        .await?;
    // The retention sweep, in the claiming transaction: rows that will never be sent again.
    txn.execute(statement(
        &format!(
            "DELETE FROM outbound_email \
             WHERE (sent_at IS NOT NULL OR attempts >= $1) \
               AND created_at < now() - interval '{RETENTION}'"
        ),
        [MAX_ATTEMPTS.into()],
    ))
    .await?;
    txn.commit().await?;

    let claimed = i64::try_from(rows.len()).unwrap_or(i64::MAX);
    let mut sent = 0;
    let mut first_error = None;
    for row in &rows {
        match send_one(db, accounts, mailer, row).await {
            Ok(true) => sent += 1,
            Ok(false) => {}
            // One row's database error — a terminated connection, a lock timeout — must not
            // abandon the rest of the batch. Its lease expires and it is retried; the others are
            // still sent and recorded. The error is still reported to the caller.
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    first_error.map_or_else(|| Ok((claimed, sent)), Err)
}

/// One claimed row: prepare it, send it, record the outcome. Whether it was sent.
async fn send_one(
    db: &DatabaseConnection,
    accounts: &Accounts,
    mailer: &impl Mailer,
    row: &QueryResult,
) -> Result<bool, DbErr> {
    let id: String = row.try_get("", "id")?;
    let recipient: String = row.try_get("", "recipient")?;
    let template: String = row.try_get("", "template")?;
    let payload: String = row.try_get("", "payload")?;
    let payload = serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null);
    let attempts: i32 = row.try_get("", "attempts")?;

    let prepared = prepare(db, accounts, &recipient, &template, &payload).await?;
    let (outcome, minted) = match prepared {
        Prepared::Obsolete => {
            db.execute(statement(
                "DELETE FROM outbound_email WHERE id = $1::uuid",
                [id.into()],
            ))
            .await?;
            return Ok(false);
        }
        Prepared::Broken(error) => (Err(MailError::permanent(error).undelivered()), None),
        // The message, and with it the raw token, is dropped at the end of this arm's scope.
        Prepared::Send(message, minted) => (mailer.send(&message).await, minted),
    };
    match outcome {
        Ok(()) => {
            let txn = db.begin().await?;
            if let Some(Minted {
                id: newest,
                supersedes_resets_of: Some(user),
            }) = &minted
            {
                // This link was delivered, so it replaces every older one the account still
                // holds — only now, never at mint: a failed send must not kill the link the user
                // already has. `id <`, not `<>`: two replicas delivering two links to one
                // account at once must not spend each other's, and with `<` the newer (UUIDv7)
                // link survives whichever records first.
                txn.execute(statement(
                    "UPDATE one_time_tokens SET used_at = $3 \
                     WHERE user_id = $1::uuid AND purpose = 'reset_password' \
                       AND used_at IS NULL AND id < $2::uuid",
                    [
                        user.to_string().into(),
                        newest.to_string().into(),
                        Utc::now().into(),
                    ],
                ))
                .await?;
            }
            txn.execute(statement(
                "UPDATE outbound_email SET sent_at = now(), attempts = attempts + 1, \
                        payload = '{}'::jsonb, last_error = NULL, claimed_until = NULL \
                 WHERE id = $1::uuid",
                [id.into()],
            ))
            .await?;
            txn.commit().await?;
            Ok(true)
        }
        Err(error) => {
            let permanent = error.is_permanent();
            let reason = error.reason();
            if let Some(minted) = minted {
                // The link must never work. If the transport knows the relay never had the
                // message, its token is deleted, and a retry is not counted twice against the
                // account's reset-mail cap. Otherwise the relay may still deliver it (it took the
                // message, then timed out or hung up): the token is spent, not deleted, so it
                // stays counted (security recheck of #129, R1-LOW-1). Erring this way costs an
                // account its hourly links during such a relay fault, never more mail.
                if error.may_have_been_delivered() {
                    db.execute(statement(
                        "UPDATE one_time_tokens SET used_at = $2 \
                         WHERE id = $1::uuid AND used_at IS NULL",
                        [minted.id.to_string().into(), Utc::now().into()],
                    ))
                    .await?;
                } else {
                    db.execute(statement(
                        "DELETE FROM one_time_tokens WHERE id = $1::uuid",
                        [minted.id.to_string().into()],
                    ))
                    .await?;
                }
            }
            // A permanent failure is marked as the last attempt, so the row is redacted now and
            // the retention sweep treats it exactly like one that used all its retries.
            let attempts = if permanent { MAX_ATTEMPTS } else { attempts + 1 };
            tracing::warn!(
                %reason,
                %template,
                permanent,
                attempts,
                "sending mail failed"
            );
            db.execute(statement(
                "UPDATE outbound_email SET attempts = $2, last_error = $3, \
                        payload = CASE WHEN $2 >= $4 THEN '{}'::jsonb ELSE payload END, \
                        claimed_until = NULL \
                 WHERE id = $1::uuid",
                [
                    id.into(),
                    attempts.into(),
                    reason.to_owned().into(),
                    MAX_ATTEMPTS.into(),
                ],
            ))
            .await?;
            Ok(false)
        }
    }
}

/// Drain the outbox every few seconds, for the life of the process.
///
/// A database error is logged and the loop carries on: an outage of the database is visible
/// elsewhere, and the rows are still there when it comes back. A pass that claimed a full batch
/// is followed immediately by another, so a backlog drains at the rate SMTP allows instead of one
/// batch per poll.
pub fn spawn_sender<M: Mailer + 'static>(
    db: DatabaseConnection,
    accounts: Accounts,
    mailer: M,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match drain_batch(&db, &accounts, &mailer).await {
                Ok((claimed, _)) if claimed == BATCH => continue,
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "could not drain the outbox"),
            }
            tokio::time::sleep(POLL).await;
        }
    })
}
