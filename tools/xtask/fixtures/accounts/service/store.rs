//! The accounts tables, as `accounts::Store` and the account queries the RPCs need.
//!
//! SQL through sea-orm's connection, not entities. `src/entities/` belongs to sea-orm-cli, which
//! rewrites it wholesale (`just services/__name__/entities` will generate entities for these
//! tables from the migration whenever a feature wants them); the store is hand-written because
//! its correctness is in the exact statements: a conditional update, an insert guarded by a
//! check in the same transaction, a lock.
//!
//! # The atomicity `accounts::Store` asks for
//!
//! Every refresh-token write — `insert`, `rotate`, `extend`, `revoke_family`, `revoke_user` — is
//! one transaction whose **first statement** locks the user's row:
//! `SELECT id, deactivated_at FROM users WHERE id = $1 FOR UPDATE`. One writer per user at a
//! time, released at commit. That serialises a rotation, a grace-window extension, a reuse sweep,
//! a sign-out and "revoke every session of this user" against each other, so none can land between
//! another's check and its write; a per-family lock cannot do that for `revoke_user`, which was
//! security review #109 F2. The deactivation re-check reads the `deactivated_at` that lock
//! returned, so it is exact. `find` takes no lock.
//!
//! Inside the lock the spend is still conditional (`… WHERE revoked_at IS NULL`), and its row
//! count is the answer: the lock makes the race orderly, the condition makes the answer true.
//!
//! It also holds to the contract's other two rules (`accounts::refresh`, "What the store
//! promises"): the transactions run at **READ COMMITTED**, sea-orm's and Postgres's default, which
//! the lock-first shape needs (each later statement's snapshot is taken after the lock is
//! granted); and **every time is the caller's** — `created_at`, `expires_at` and `revoked_at` are
//! bound parameters, never `now()`, so the supersede cutoff and the rows compare one clock.
//!
//! # One token per session (the supersede rule's cost)
//!
//! A winning rotation supersedes the family's other live tokens older than the grace window, and a
//! superseded token that comes back sweeps the family. So two holders that each keep their *own*
//! copy of one session are both signed out at the first refresh after the window, every time — a
//! second legitimate holder and a thief cannot be told apart, and catching the thief is the point.
//! Callers sharing one cookie jar are unaffected; a native client keeps one stored token per
//! session, refreshed under a lock and re-read before each refresh (`services/README.md`).
//!
//! [`steps`] is a rotation's statements, one function each, in the order `rotate` runs them, and
//! a password change's, a reset's and a deactivation's — public so the race tests can hold one of
//! those transactions open (between a rotation's spend and its insert, or with a change, reset or
//! deactivation written but not committed), with the same SQL.

use accounts::refresh::{
    Guard, NewToken, RevokedReason, Rotation, Store, StoreError, StoredToken, TokenHash,
};
use chrono::{DateTime, Utc};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, QueryResult, Statement,
    TransactionTrait, Value,
};
use uuid::Uuid;

/// The refresh families and accounts in this service's database.
#[derive(Clone, Debug)]
pub struct SqlStore {
    db: DatabaseConnection,
}

fn statement(sql: &str, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn uuid_of(row: &QueryResult, column: &str) -> Result<Uuid, DbErr> {
    let text: String = row.try_get("", column)?;
    Uuid::parse_str(&text).map_err(|error| DbErr::Type(format!("{column}: {error}")))
}

fn failed(error: DbErr) -> StoreError {
    StoreError::new(error)
}

/// The statements of a refresh-token write, one function each, and of the three account writes
/// that end every session (a password change, a reset, a deactivation).
pub mod steps {
    use super::{
        ConnectionTrait, DateTime, DbErr, NewToken, RevokedReason, TokenHash, Utc, Uuid,
        statement,
    };

    /// The first statement of every write: lock the user's row for this transaction. Returns
    /// whether the user is deactivated — or gone, which refuses a session the same way.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn lock_user(txn: &impl ConnectionTrait, user: Uuid) -> Result<bool, DbErr> {
        let row = txn
            .query_one(statement(
                "SELECT id, deactivated_at IS NOT NULL AS deactivated FROM users \
                 WHERE id = $1::uuid FOR UPDATE",
                [user.to_string().into()],
            ))
            .await?;
        row.map_or(Ok(true), |row| row.try_get("", "deactivated"))
    }

    /// Whether `user`'s password credential is still `expected`: `Guard::Credential`.
    ///
    /// Compared `IS NOT DISTINCT FROM`, so `None` means "no password identity". Run after
    /// [`lock_user`], so a password change or reset that committed while a sign-in was hashing
    /// is seen here and its revocation is not undone by a family started after it.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn credential_is(
        txn: &impl ConnectionTrait,
        user: Uuid,
        expected: Option<&str>,
    ) -> Result<bool, DbErr> {
        txn.query_one(statement(
            "SELECT (SELECT credential FROM identities \
                     WHERE user_id = $1::uuid AND provider = 'password') \
                    IS NOT DISTINCT FROM $2::text AS same",
            [user.to_string().into(), expected.map(str::to_owned).into()],
        ))
        .await?
        .map_or(Ok(false), |row| row.try_get("", "same"))
    }

    /// Spend `presented` if nobody has: the row count is whether this call spent it.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn spend(
        txn: &impl ConnectionTrait,
        presented: Uuid,
        now: DateTime<Utc>,
    ) -> Result<u64, DbErr> {
        Ok(txn
            .execute(statement(
                "UPDATE refresh_tokens SET revoked_at = $2, revoked_reason = 'rotated' \
                 WHERE id = $1::uuid AND revoked_at IS NULL",
                [presented.to_string().into(), now.into()],
            ))
            .await?
            .rows_affected())
    }

    /// Revoke every other live member of `family` created before `superseded_before`.
    ///
    /// As `superseded` (security review #109 F1): the family stays one lineage outside the grace
    /// window, and a superseded token presented again is reuse.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn supersede(
        txn: &impl ConnectionTrait,
        family: Uuid,
        now: DateTime<Utc>,
        superseded_before: DateTime<Utc>,
    ) -> Result<u64, DbErr> {
        Ok(txn
            .execute(statement(
                "UPDATE refresh_tokens SET revoked_at = $2, revoked_reason = $3 \
                 WHERE family_id = $1::uuid AND revoked_at IS NULL AND expires_at > $2 \
                   AND created_at < $4",
                [
                    family.to_string().into(),
                    now.into(),
                    RevokedReason::Superseded.as_str().to_owned().into(),
                    superseded_before.into(),
                ],
            ))
            .await?
            .rows_affected())
    }

    /// Whether `family` has a live member (unrevoked, unexpired at `now`): the grace window's
    /// condition, checked inside the same transaction as the insert it guards.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn family_is_live(
        txn: &impl ConnectionTrait,
        family: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, DbErr> {
        txn.query_one(statement(
            "SELECT EXISTS (SELECT 1 FROM refresh_tokens WHERE family_id = $1::uuid \
             AND revoked_at IS NULL AND expires_at > $2) AS live",
            [family.to_string().into(), now.into()],
        ))
        .await?
        .map_or(Ok(false), |row| row.try_get("", "live"))
    }

    /// Insert a token row.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn insert_token(txn: &impl ConnectionTrait, token: &NewToken) -> Result<(), DbErr> {
        txn.execute(statement(
            "INSERT INTO refresh_tokens (id, family_id, user_id, token_hash, created_at, \
             expires_at) VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6)",
            [
                token.id.to_string().into(),
                token.family_id.to_string().into(),
                token.user_id.to_string().into(),
                token.hash.0.to_vec().into(),
                token.created_at.into(),
                token.expires_at.into(),
            ],
        ))
        .await?;
        Ok(())
    }

    /// Revoke every unrevoked row of every family of `user`.
    ///
    /// `revoke_user`'s statement, and a sign-out everywhere's, a change's and a deactivation's.
    /// Rows already revoked keep their time and reason: they record when each token was spent.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn revoke_user(
        txn: &impl ConnectionTrait,
        user: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, DbErr> {
        revoke(txn, "user_id", user, reason, now).await
    }

    /// Revoke every unrevoked row of `family`: `revoke_family`'s statement (a sign-out, a reuse
    /// sweep). Rows already revoked keep their time and reason.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn revoke_family(
        txn: &impl ConnectionTrait,
        family: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, DbErr> {
        revoke(txn, "family_id", family, reason, now).await
    }

    /// The one statement behind both: the unrevoked rows where `column` is `id`. Private, and the
    /// column a `'static` literal, so no column name is reachable from outside this module.
    async fn revoke(
        txn: &impl ConnectionTrait,
        column: &'static str,
        id: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, DbErr> {
        let sql = format!(
            "UPDATE refresh_tokens SET revoked_at = $2, revoked_reason = $3 \
             WHERE {column} = $1::uuid AND revoked_at IS NULL"
        );
        Ok(txn
            .execute(statement(
                &sql,
                [
                    id.to_string().into(),
                    now.into(),
                    reason.as_str().to_owned().into(),
                ],
            ))
            .await?
            .rows_affected())
    }

    /// A password change's statements, in `txn`, which the caller commits when this returns
    /// `true` and rolls back otherwise — public, like the rotation's, so a race test can hold
    /// a change open with the same SQL.
    ///
    /// In order: lock the user (refuse if deactivated or gone, or — with `require_verified`, the
    /// service's `require_email_verification` — if the address is unverified); replace the
    /// credential **only
    /// if it is still `old`** — the one the caller verified the current password against, so a
    /// concurrent change or reset that got there first makes this refuse; revoke every family
    /// (`password_change`), the caller's included; spend every unused `reset_password` link,
    /// minted to replace the password this one replaces; insert `fresh`; queue the
    /// `password_changed` notice to the account's address.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn change_password(
        txn: &impl ConnectionTrait,
        user: Uuid,
        old: &str,
        new: &str,
        fresh: &NewToken,
        now: DateTime<Utc>,
        require_verified: bool,
    ) -> Result<bool, DbErr> {
        if lock_user(txn, user).await? {
            return Ok(false);
        }
        // Under the lock, as `Store::insert` re-checks deactivation: with verification required,
        // an unverified account gets no session by any path — not `Login`, not `Refresh`, and
        // not the fresh family a change inserts directly (security review of #125, MEDIUM-1;
        // the invariant is #110 F4's).
        let owner = txn
            .query_one(statement(
                "SELECT email, (email_verified_at IS NOT NULL) AS verified \
                 FROM users WHERE id = $1::uuid",
                [user.to_string().into()],
            ))
            .await?
            .ok_or_else(|| DbErr::RecordNotFound("the locked user".to_owned()))?;
        if require_verified && !owner.try_get::<bool>("", "verified")? {
            return Ok(false);
        }
        let email: String = owner.try_get("", "email")?;
        let replaced = txn
            .execute(statement(
                "UPDATE identities SET credential = $3 \
                 WHERE user_id = $1::uuid AND provider = 'password' AND credential = $2",
                [
                    user.to_string().into(),
                    old.to_owned().into(),
                    new.to_owned().into(),
                ],
            ))
            .await?
            .rows_affected();
        if replaced == 0 {
            return Ok(false);
        }
        revoke_user(txn, user, RevokedReason::PasswordChange, now).await?;
        txn.execute(statement(
            "UPDATE one_time_tokens SET used_at = $2 \
             WHERE user_id = $1::uuid AND purpose = 'reset_password' AND used_at IS NULL",
            [user.to_string().into(), now.into()],
        ))
        .await?;
        insert_token(txn, fresh).await?;
        super::super::mail::enqueue(
            txn,
            &email,
            super::super::mail::PASSWORD_CHANGED,
            &serde_json::json!({}),
        )
        .await?;
        Ok(true)
    }

    /// A password reset's statements, in `txn`.
    ///
    /// The caller commits when this returns `true` and rolls back otherwise — public so a race
    /// test can hold a reset open with the same SQL. `user` is the token's owner, read before the
    /// lock (a token never changes owner).
    ///
    /// In order:
    ///
    /// 1. Lock the user; refuse if deactivated or gone.
    /// 2. Spend the token: unused, unexpired, `reset_password`, this user's. The row count is the
    ///    answer, so concurrent uses of one link admit exactly one.
    /// 3. Refuse unless the account still has the address the link was mailed to.
    /// 4. Set the password identity's credential to `credential`, creating the identity for an
    ///    account that has none (ADR 0031: a Google-only account sets a password this way).
    /// 5. **If the address was unverified, delete every non-password identity.** The reset is
    ///    about to mark the address verified, which is safe only if nothing an earlier,
    ///    unproven registrant set up survives: step 4 replaces their password, step 7 their
    ///    sessions, and this their other ways in — a Google identity linked by a
    ///    non-authoritative token, say. A verified account's identities were linked by its
    ///    verified owner and are kept.
    /// 6. Mark the address verified: using the link proved the mailbox.
    /// 7. Revoke every family (`reset`).
    /// 8. Spend every other unused one-time token of the user, of any purpose.
    /// 9. Queue the `password_changed` notice to the address.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn reset_password(
        txn: &impl ConnectionTrait,
        user: Uuid,
        token: TokenHash,
        credential: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, DbErr> {
        if lock_user(txn, user).await? {
            return Ok(false);
        }
        let Some(spent) = txn
            .query_one(statement(
                "UPDATE one_time_tokens SET used_at = $3 \
                 WHERE token_hash = $1 AND user_id = $2::uuid AND purpose = 'reset_password' \
                   AND used_at IS NULL AND expires_at > $3 \
                 RETURNING email",
                [token.0.to_vec().into(), user.to_string().into(), now.into()],
            ))
            .await?
        else {
            return Ok(false);
        };
        let email: String = spent.try_get("", "email")?;
        let Some(account) = txn
            .query_one(statement(
                "SELECT (email_verified_at IS NULL) AS unverified FROM users \
                 WHERE id = $1::uuid AND email = $2",
                [user.to_string().into(), email.clone().into()],
            ))
            .await?
        else {
            // The address changed after the link was mailed: the link was for the old one.
            return Ok(false);
        };
        let unverified: bool = account.try_get("", "unverified")?;
        txn.execute(statement(
            "INSERT INTO identities (id, user_id, provider, subject, credential, email_at_link, \
             created_at) \
             VALUES ($1::uuid, $2::uuid, 'password', $2, $3, $4, $5) \
             ON CONFLICT (user_id, provider) DO UPDATE SET credential = EXCLUDED.credential",
            [
                Uuid::now_v7().to_string().into(),
                // For a password identity the subject is the user id: one per user.
                user.to_string().into(),
                credential.to_owned().into(),
                email.clone().into(),
                now.into(),
            ],
        ))
        .await?;
        if unverified {
            txn.execute(statement(
                "DELETE FROM identities WHERE user_id = $1::uuid AND provider <> 'password'",
                [user.to_string().into()],
            ))
            .await?;
        }
        txn.execute(statement(
            "UPDATE users SET email_verified_at = COALESCE(email_verified_at, $2), \
                    updated_at = $2 \
             WHERE id = $1::uuid",
            [user.to_string().into(), now.into()],
        ))
        .await?;
        revoke_user(txn, user, RevokedReason::Reset, now).await?;
        txn.execute(statement(
            "UPDATE one_time_tokens SET used_at = $2 WHERE user_id = $1::uuid AND used_at IS NULL",
            [user.to_string().into(), now.into()],
        ))
        .await?;
        super::super::mail::enqueue(
            txn,
            &email,
            super::super::mail::PASSWORD_CHANGED,
            &serde_json::json!({}),
        )
        .await?;
        Ok(true)
    }

    /// A deactivation's statements, in `txn`.
    ///
    /// The caller commits when this returns `true` (the user exists) and rolls back otherwise.
    /// In order: lock the user, set `deactivated_at` (kept if already set), revoke every family
    /// (`deactivated`), spend every unused one-time token.
    ///
    /// The revocation is eager although refresh and sign-in already refuse a deactivated user
    /// lazily: a later **reactivation** (an admin, or SQL clearing `deactivated_at`) would
    /// otherwise revive every family that was not refreshed while the account was deactivated,
    /// and every link that was not followed. Unsent outbox rows need nothing: the sender's mint
    /// already refuses a deactivated user.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn deactivate(
        txn: &impl ConnectionTrait,
        user: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, DbErr> {
        lock_user(txn, user).await?;
        let exists = txn
            .execute(statement(
                "UPDATE users SET deactivated_at = COALESCE(deactivated_at, $2), updated_at = $2 \
                 WHERE id = $1::uuid",
                [user.to_string().into(), now.into()],
            ))
            .await?
            .rows_affected()
            > 0;
        if !exists {
            return Ok(false);
        }
        revoke_user(txn, user, RevokedReason::Deactivated, now).await?;
        txn.execute(statement(
            "UPDATE one_time_tokens SET used_at = $2 WHERE user_id = $1::uuid AND used_at IS NULL",
            [user.to_string().into(), now.into()],
        ))
        .await?;
        Ok(true)
    }
}

impl SqlStore {
    /// Over the service's pool.
    #[must_use]
    pub const fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// The pool, for the account queries in [`super::service`].
    #[must_use]
    pub const fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    async fn find_now(&self, hash: TokenHash) -> Result<Option<StoredToken>, DbErr> {
        let Some(row) = self
            .db
            .query_one(statement(
                "SELECT t.id::text AS id, t.family_id::text AS family_id, \
                        t.user_id::text AS user_id, t.expires_at, t.revoked_at, \
                        t.revoked_reason, (u.deactivated_at IS NOT NULL) AS user_deactivated, \
                        (u.email_verified_at IS NOT NULL) AS user_email_verified \
                 FROM refresh_tokens t JOIN users u ON u.id = t.user_id \
                 WHERE t.token_hash = $1",
                [hash.0.to_vec().into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        let reason: Option<String> = row.try_get("", "revoked_reason")?;
        Ok(Some(StoredToken {
            id: uuid_of(&row, "id")?,
            family_id: uuid_of(&row, "family_id")?,
            user_id: uuid_of(&row, "user_id")?,
            expires_at: row.try_get("", "expires_at")?,
            revoked_at: row.try_get("", "revoked_at")?,
            revoked_reason: reason.as_deref().and_then(RevokedReason::parse),
            user_deactivated: row.try_get("", "user_deactivated")?,
            user_email_verified: row.try_get("", "user_email_verified")?,
        }))
    }

    async fn insert_now(&self, token: NewToken, guard: Guard) -> Result<bool, DbErr> {
        let txn = self.db.begin().await?;
        // The lock's own `deactivated_at`, as `rotate` and `extend` read it (security review #110
        // F3): a deactivation that committed while the sign-in was hashing is seen here, and its
        // sweep is not undone by a family started after it.
        if steps::lock_user(&txn, token.user_id).await? {
            txn.rollback().await?;
            return Ok(false);
        }
        // And the credential the sign-in checked, the same way: a password change that
        // committed while it was hashing revoked every family, and whoever knew the old
        // password must not get one started after that.
        if let Guard::Credential(expected) = &guard
            && !steps::credential_is(&txn, token.user_id, expected.as_deref()).await?
        {
            txn.rollback().await?;
            return Ok(false);
        }
        steps::insert_token(&txn, &token).await?;
        txn.commit().await?;
        Ok(true)
    }

    async fn rotate_now(
        &self,
        presented: Uuid,
        successor: NewToken,
        now: DateTime<Utc>,
        superseded_before: DateTime<Utc>,
    ) -> Result<Rotation, DbErr> {
        let txn = self.db.begin().await?;
        if steps::lock_user(&txn, successor.user_id).await? {
            txn.rollback().await?;
            return Ok(Rotation::UserDeactivated);
        }
        if steps::spend(&txn, presented, now).await? == 0 {
            txn.rollback().await?;
            return Ok(Rotation::AlreadySpent);
        }
        let superseded =
            steps::supersede(&txn, successor.family_id, now, superseded_before).await?;
        steps::insert_token(&txn, &successor).await?;
        txn.commit().await?;
        Ok(Rotation::Rotated { superseded })
    }

    async fn extend_now(&self, successor: NewToken, now: DateTime<Utc>) -> Result<bool, DbErr> {
        let txn = self.db.begin().await?;
        if steps::lock_user(&txn, successor.user_id).await? {
            txn.rollback().await?;
            return Ok(false);
        }
        let live = steps::family_is_live(&txn, successor.family_id, now).await?;
        if live {
            steps::insert_token(&txn, &successor).await?;
        }
        txn.commit().await?;
        Ok(live)
    }

    async fn revoke_family_now(
        &self,
        family: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, DbErr> {
        // A family never changes owner, so its user can be read before the lock.
        let owner = self
            .db
            .query_one(statement(
                "SELECT user_id::text AS user_id FROM refresh_tokens WHERE family_id = $1::uuid \
                 LIMIT 1",
                [family.to_string().into()],
            ))
            .await?;
        let Some(owner) = owner else {
            return Ok(0);
        };
        let txn = self.db.begin().await?;
        steps::lock_user(&txn, uuid_of(&owner, "user_id")?).await?;
        let count = steps::revoke_family(&txn, family, reason, now).await?;
        txn.commit().await?;
        Ok(count)
    }

    async fn revoke_user_now(
        &self,
        user: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, DbErr> {
        let txn = self.db.begin().await?;
        steps::lock_user(&txn, user).await?;
        let count = steps::revoke_user(&txn, user, reason, now).await?;
        txn.commit().await?;
        Ok(count)
    }
}

impl Store for SqlStore {
    async fn find(&self, hash: TokenHash) -> Result<Option<StoredToken>, StoreError> {
        self.find_now(hash).await.map_err(failed)
    }

    async fn insert(&self, token: NewToken, guard: Guard) -> Result<bool, StoreError> {
        self.insert_now(token, guard).await.map_err(failed)
    }

    async fn rotate(
        &self,
        presented: Uuid,
        successor: NewToken,
        now: DateTime<Utc>,
        superseded_before: DateTime<Utc>,
    ) -> Result<Rotation, StoreError> {
        self.rotate_now(presented, successor, now, superseded_before)
            .await
            .map_err(failed)
    }

    async fn extend(&self, successor: NewToken, now: DateTime<Utc>) -> Result<bool, StoreError> {
        self.extend_now(successor, now).await.map_err(failed)
    }

    async fn revoke_family(
        &self,
        family: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, StoreError> {
        self.revoke_family_now(family, reason, now)
            .await
            .map_err(failed)
    }

    async fn revoke_user(
        &self,
        user: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, StoreError> {
        self.revoke_user_now(user, reason, now)
            .await
            .map_err(failed)
    }
}

// -------------------------------------------------------------------------------------------------
// Accounts
// -------------------------------------------------------------------------------------------------

/// A registration about to be written.
pub struct NewAccount<'a> {
    pub email: &'a accounts::email::CanonicalEmail,
    pub display_name: &'a str,
    /// The argon2id PHC string.
    pub credential: &'a str,
}

/// What a registration found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registered {
    /// A new user, with a password identity and a verification mail queued.
    New(Uuid),
    /// The address belonged to an unverified password account. This registration replaced its
    /// credential, ended its sessions, spent its outstanding links and queued a fresh
    /// verification mail (security review #110 F2).
    Replaced(Uuid),
    /// The address already has an account this registration may not touch; an "already
    /// registered" mail was queued instead.
    Taken,
    /// Replacement budget exhausted; no rows changed and no mail queued.
    Suppressed,
}

/// A password sign-in's row: everything the decision needs, in one query.
pub struct PasswordLogin {
    pub user_id: Uuid,
    pub credential: String,
    pub verified: bool,
    pub deactivated: bool,
}

/// A signed-in user's own account, as `ChangePassword` reads it before checking the password.
pub struct PasswordOwner {
    /// The canonical address: the key of the login failure budgets a change is charged to, and
    /// where the notice goes.
    pub email: accounts::email::CanonicalEmail,
    /// The password identity's PHC string, or `None` for an account without one.
    pub credential: Option<String>,
    pub deactivated: bool,
    /// Whether the address is verified. With `require_email_verification`, an unverified
    /// account is refused before any password work (security review of #125, MEDIUM-1).
    pub verified: bool,
}

/// The account a live reset link would reset, read before any password work.
pub struct PendingReset {
    pub user_id: Uuid,
    /// The canonical address the link was mailed to, which is still the account's: the key of
    /// `ResetPassword`'s email budget.
    pub email: accounts::email::CanonicalEmail,
}

/// The account a verification link would verify, read before the password is checked.
pub struct PendingVerification {
    pub user_id: Uuid,
    pub email: accounts::email::CanonicalEmail,
    /// The account's password credential, when it has a password identity. The password that
    /// must accompany the link: the link proves the mailbox, the password proves the person who
    /// set it (security review #110 F2).
    pub credential: Option<String>,
}

impl SqlStore {
    /// Register `account`, in one transaction with the mail it causes.
    ///
    /// The unique index on the canonical email is the only thing that can say it is taken,
    /// and it answers atomically (`ON CONFLICT … DO NOTHING`); a lookup first would race two
    /// sign-ups. Suppressed replacements queue nothing; taken-address notices have a separate
    /// per-address budget. Other outcomes queue one mail.
    ///
    /// A taken address whose account is **unverified**, not deactivated and has a password
    /// identity is replaced when `replace_unverified` (the service passes
    /// `require_email_verification`): the new credential wins, every session of the account is
    /// revoked (`reset`), every outstanding verification link is spent, and a fresh link is
    /// queued, within the replacement budget. After a successful reclaim the pre-registered
    /// password is gone; an exhausted budget instead leaves it untouched (ADR 0031's availability
    /// boundary). With verification optional it is not replaced: an unverified
    /// account there is a working account, and replacing its password would hand it to whoever
    /// registered last.
    /// Replacement exhaustion silently leaves all rows and mail unchanged. Password hashing
    /// already happened; conditional writes preserve the replacement's SQL round-trip sequence.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn register(
        &self,
        account: &NewAccount<'_>,
        replace_unverified: bool,
        limiter: &accounts::rate_limit::Limiter,
        now: DateTime<Utc>,
    ) -> Result<Registered, DbErr> {
        let txn = self.db.begin().await?;
        let user = Uuid::now_v7();
        let inserted = txn
            .query_one(statement(
                "INSERT INTO users (id, email, display_name, created_at) \
                 VALUES ($1::uuid, $2, $3, $4) \
                 ON CONFLICT (email) DO NOTHING RETURNING id::text AS id",
                [
                    user.to_string().into(),
                    account.email.as_str().to_owned().into(),
                    account.display_name.to_owned().into(),
                    now.into(),
                ],
            ))
            .await?;
        if inserted.is_some() {
            txn.execute(statement(
                "INSERT INTO identities (id, user_id, provider, subject, credential, \
                 email_at_link, created_at) \
                 VALUES ($1::uuid, $2::uuid, 'password', $3, $4, $5, $6)",
                [
                    Uuid::now_v7().to_string().into(),
                    user.to_string().into(),
                    // For a password identity the subject is the user id: one per user.
                    user.to_string().into(),
                    account.credential.to_owned().into(),
                    account.email.as_str().to_owned().into(),
                    now.into(),
                ],
            ))
            .await?;
            super::mail::enqueue_verification(&txn, account.email.as_str(), user).await?;
            txn.commit().await?;
            return Ok(Registered::New(user));
        }

        // Taken. Lock the account's row before deciding: it is the first lock of every write to
        // this user's sessions (the `Store` contract), so the revocation below cannot miss a
        // session a racing sign-in is inserting, and two registrations for one unverified address
        // replace it one after the other rather than interleaved.
        let existing = txn
            .query_one(statement(
                "SELECT u.id::text AS id, \
                        (u.email_verified_at IS NULL AND u.deactivated_at IS NULL \
                         AND EXISTS (SELECT 1 FROM identities i \
                                     WHERE i.user_id = u.id AND i.provider = 'password')) \
                        AS replaceable \
                 FROM users u WHERE u.email = $1 FOR UPDATE",
                [account.email.as_str().to_owned().into()],
            ))
            .await?;
        let replaceable = match &existing {
            Some(row) if replace_unverified => row.try_get::<bool>("", "replaceable")?,
            _ => false,
        };
        let Some(existing) = existing.filter(|_| replaceable) else {
            if limiter.check_email(accounts::rate_limit::Operation::Notice, account.email) {
                super::mail::enqueue(
                    &txn,
                    account.email.as_str(),
                    super::mail::ALREADY_REGISTERED,
                    &serde_json::json!({}),
                )
                .await?;
            }
            txn.commit().await?;
            return Ok(Registered::Taken);
        };
        let existing = uuid_of(&existing, "id")?;
        // Decided under the row lock: racing registrations cannot bypass the replacement budget.
        // Keep the exact query sequence even when suppressed; every write is conditional.
        let allowed = limiter.check_replacement(existing);
        Self::write_replacement(&txn, existing, account, now, allowed).await?;
        txn.commit().await?;
        Ok(if allowed { Registered::Replaced(existing) } else { Registered::Suppressed })
    }

    // Always issue the same conditional writes, including when the replacement is suppressed.
    async fn write_replacement(
        txn: &impl ConnectionTrait,
        existing: Uuid,
        account: &NewAccount<'_>,
        now: DateTime<Utc>,
        allowed: bool,
    ) -> Result<(), DbErr> {
        txn.execute(statement(
            "UPDATE identities SET credential = $2 WHERE user_id = $1::uuid AND provider = 'password' AND $3",
            [
                existing.to_string().into(),
                account.credential.to_owned().into(),
                allowed.into(),
            ],
        ))
        .await?;
        txn.execute(statement(
            "UPDATE users SET display_name = $2, updated_at = $3 WHERE id = $1::uuid AND $4",
            [
                existing.to_string().into(),
                account.display_name.to_owned().into(),
                now.into(),
                allowed.into(),
            ],
        ))
        .await?;
        txn.execute(statement(
            "UPDATE refresh_tokens SET revoked_at = $2, revoked_reason = 'reset' \
             WHERE user_id = $1::uuid AND revoked_at IS NULL AND $3",
            [existing.to_string().into(), now.into(), allowed.into()],
        ))
        .await?;
        txn.execute(statement(
            "UPDATE one_time_tokens SET used_at = $2 \
             WHERE user_id = $1::uuid AND purpose = 'verify_email' AND used_at IS NULL AND $3",
            [existing.to_string().into(), now.into(), allowed.into()],
        ))
        .await?;
        txn.execute(statement(
            "INSERT INTO outbound_email (id, recipient, template, payload) \
             SELECT $1::uuid, $2, $3, $4::jsonb WHERE $5",
            [
                Uuid::now_v7().to_string().into(),
                account.email.as_str().to_owned().into(),
                super::mail::VERIFY_EMAIL.into(),
                serde_json::json!({ "user_id": existing.to_string() }).to_string().into(),
                allowed.into(),
            ],
        ))
        .await?;
        Ok(())
    }

    /// The password identity for an already canonicalised address, compared byte-for-byte.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn password_login(&self, email: &accounts::email::CanonicalEmail) -> Result<Option<PasswordLogin>, DbErr> {
        let Some(row) = self
            .db
            .query_one(statement(
                "SELECT u.id::text AS id, i.credential, \
                        (u.email_verified_at IS NOT NULL) AS verified, \
                        (u.deactivated_at IS NOT NULL) AS deactivated \
                 FROM users u JOIN identities i ON i.user_id = u.id AND i.provider = 'password' \
                 WHERE u.email = $1",
                [email.as_str().to_owned().into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(PasswordLogin {
            user_id: uuid_of(&row, "id")?,
            credential: row.try_get("", "credential")?,
            verified: row.try_get("", "verified")?,
            deactivated: row.try_get("", "deactivated")?,
        }))
    }

    /// Record a successful password sign-in.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn touch_password(&self, user: Uuid, now: DateTime<Utc>) -> Result<(), DbErr> {
        self.db
            .execute(statement(
                "UPDATE identities SET last_used_at = $2 \
                 WHERE user_id = $1::uuid AND provider = 'password'",
                [user.to_string().into(), now.into()],
            ))
            .await?;
        Ok(())
    }

    /// The name the web's `POST /auth/session` answers with: the account's display name, or its
    /// address when that is empty (ADR 0029's "`name` or `email`"). One read by primary key, after
    /// a successful refresh; `None` for a user that is gone.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn display_name(&self, user: Uuid) -> Result<Option<String>, DbErr> {
        let Some(row) = self
            .db
            .query_one(statement(
                "SELECT COALESCE(NULLIF(display_name, ''), email) AS name \
                 FROM users WHERE id = $1::uuid",
                [user.to_string().into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(row.try_get("", "name")?))
    }

    /// Whose session `hash` is, while it is one: the user a refresh token belongs to, if that
    /// token is unrevoked and unexpired and its user is not deactivated; `None` otherwise.
    ///
    /// The web's `POST /auth/password/change` reads its signed-in user this way, from the sealed
    /// cookie, where the RPC reads the access token's subject. Read only, and outside the
    /// `Store` trait: it is not part of the refresh protocol, and a token answered here is not
    /// spent, rotated or extended. A token past its rotation, even inside the grace window,
    /// is no longer anyone's session here.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn session_owner(
        &self,
        hash: TokenHash,
        now: DateTime<Utc>,
    ) -> Result<Option<Uuid>, DbErr> {
        let Some(row) = self
            .db
            .query_one(statement(
                "SELECT t.user_id::text AS user_id \
                 FROM refresh_tokens t JOIN users u ON u.id = t.user_id \
                 WHERE t.token_hash = $1 AND t.revoked_at IS NULL AND t.expires_at > $2 \
                   AND u.deactivated_at IS NULL",
                [hash.0.to_vec().into(), now.into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(uuid_of(&row, "user_id")?))
    }

    /// The account an unused, unexpired verification token would verify, and the credential
    /// its password must match. Reads only: nothing is spent until [`Self::verify_email`].
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn pending_verification(
        &self,
        hash: TokenHash,
        now: DateTime<Utc>,
    ) -> Result<Option<PendingVerification>, DbErr> {
        let Some(row) = self
            .db
            .query_one(statement(
                "SELECT u.id::text AS user_id, u.email, i.credential \
                 FROM one_time_tokens t \
                 JOIN users u ON u.id = t.user_id AND u.email = t.email \
                              AND u.deactivated_at IS NULL \
                 LEFT JOIN identities i ON i.user_id = u.id AND i.provider = 'password' \
                 WHERE t.token_hash = $1 AND t.purpose = 'verify_email' AND t.used_at IS NULL \
                   AND t.expires_at > $2",
                [hash.0.to_vec().into(), now.into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(PendingVerification {
            user_id: uuid_of(&row, "user_id")?,
            email: accounts::email::canonicalize(&row.try_get::<String>("", "email")?)
                .map_err(|error| DbErr::Type(error.to_string()))?,
            credential: row.try_get("", "credential")?,
        }))
    }

    /// Spend a verification token and mark the address it was sent to as verified.
    ///
    /// Single use (`used_at IS NULL` in the update that sets it), unexpired, for the purpose it
    /// was minted for, and only if the user still has the address the mail went to, is not
    /// deactivated, and still has the password credential the caller checked (`credential`, as
    /// [`Self::pending_verification`] returned it). A registration that replaced the credential
    /// in between makes this refuse, so the password that was checked is the one that counts.
    /// Any refusal rolls back, leaving the link as it was. Returns the user to start a session
    /// for.
    ///
    /// Locks the user's row before the token's, the order [`Self::register`] takes them in.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn verify_email(
        &self,
        hash: TokenHash,
        now: DateTime<Utc>,
        credential: Option<&str>,
    ) -> Result<Option<Uuid>, DbErr> {
        // A token never changes owner, so its user can be read before the lock.
        let Some(owner) = self
            .db
            .query_one(statement(
                "SELECT user_id::text AS user_id FROM one_time_tokens WHERE token_hash = $1",
                [hash.0.to_vec().into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        let user = uuid_of(&owner, "user_id")?;
        let txn = self.db.begin().await?;
        steps::lock_user(&txn, user).await?;
        let Some(token) = txn
            .query_one(statement(
                "UPDATE one_time_tokens SET used_at = $2 \
                 WHERE token_hash = $1 AND purpose = 'verify_email' AND used_at IS NULL \
                   AND expires_at > $2 \
                 RETURNING email",
                [hash.0.to_vec().into(), now.into()],
            ))
            .await?
        else {
            txn.rollback().await?;
            return Ok(None);
        };
        let email: String = token.try_get("", "email")?;
        let verified = txn
            .query_one(statement(
                "UPDATE users SET email_verified_at = COALESCE(email_verified_at, $2), \
                        updated_at = $2 \
                 WHERE id = $1::uuid AND email = $3 AND deactivated_at IS NULL \
                   AND (SELECT i.credential FROM identities i \
                        WHERE i.user_id = $1::uuid AND i.provider = 'password') \
                       IS NOT DISTINCT FROM $4::text \
                 RETURNING id::text AS id",
                [
                    user.to_string().into(),
                    now.into(),
                    email.into(),
                    credential.map(str::to_owned).into(),
                ],
            ))
            .await?;
        let Some(verified) = verified else {
            txn.rollback().await?;
            return Ok(None);
        };
        txn.commit().await?;
        Ok(Some(uuid_of(&verified, "id")?))
    }

    /// `user`'s address, password credential and state, for a change of password. `None` if the
    /// user is gone. A plain read: [`Self::change_password`] re-checks all of it under the lock.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn password_for(&self, user: Uuid) -> Result<Option<PasswordOwner>, DbErr> {
        let Some(row) = self
            .db
            .query_one(statement(
                "SELECT u.email, i.credential, (u.deactivated_at IS NOT NULL) AS deactivated, \
                        (u.email_verified_at IS NOT NULL) AS verified \
                 FROM users u \
                 LEFT JOIN identities i ON i.user_id = u.id AND i.provider = 'password' \
                 WHERE u.id = $1::uuid",
                [user.to_string().into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(PasswordOwner {
            email: accounts::email::canonicalize(&row.try_get::<String>("", "email")?)
                .map_err(|error| DbErr::Type(error.to_string()))?,
            credential: row.try_get("", "credential")?,
            deactivated: row.try_get("", "deactivated")?,
            verified: row.try_get("", "verified")?,
        }))
    }

    /// Replace `user`'s password credential `old` with `new`, end every session, and start
    /// `fresh` in their place — one transaction, under the user's lock, so no racing "sign out
    /// everywhere", reset or sign-in lands between the revocation and the new family. Returns
    /// whether it happened; a refusal rolls everything back. The statements are
    /// [`steps::change_password`].
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn change_password(
        &self,
        user: Uuid,
        old: &str,
        new: &str,
        fresh: &NewToken,
        now: DateTime<Utc>,
        require_verified: bool,
    ) -> Result<bool, DbErr> {
        let txn = self.db.begin().await?;
        if !steps::change_password(&txn, user, old, new, fresh, now, require_verified).await? {
            txn.rollback().await?;
            return Ok(false);
        }
        txn.commit().await?;
        Ok(true)
    }

    /// Queue a password reset request for `email`: one `reset_password` outbox row, payload
    /// `{}`, whatever the address — unknown, unverified, deactivated or normal.
    ///
    /// One statement, and `users` is never read: a read-then-conditional-write would commit a
    /// write for an existing account and a read-only transaction for an unknown one, and only
    /// the first pays a WAL flush at commit — a difference sampled timing can see when no
    /// argon2 drowns it. The sender resolves the address (`mail::reset`).
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn request_reset(&self, email: &accounts::email::CanonicalEmail) -> Result<(), DbErr> {
        super::mail::enqueue(
            &self.db,
            email.as_str(),
            super::mail::RESET_PASSWORD,
            &serde_json::json!({}),
        )
        .await
    }

    /// The account an unused, unexpired reset link would reset, while it is active and still
    /// has the address the link was mailed to. Reads only: nothing is spent until
    /// [`Self::reset_password`], which checks all of it again under the lock.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn pending_reset(
        &self,
        hash: TokenHash,
        now: DateTime<Utc>,
    ) -> Result<Option<PendingReset>, DbErr> {
        let Some(row) = self
            .db
            .query_one(statement(
                "SELECT u.id::text AS user_id, u.email \
                 FROM one_time_tokens t \
                 JOIN users u ON u.id = t.user_id AND u.email = t.email \
                              AND u.deactivated_at IS NULL \
                 WHERE t.token_hash = $1 AND t.purpose = 'reset_password' AND t.used_at IS NULL \
                   AND t.expires_at > $2",
                [hash.0.to_vec().into(), now.into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(PendingReset {
            user_id: uuid_of(&row, "user_id")?,
            email: accounts::email::canonicalize(&row.try_get::<String>("", "email")?)
                .map_err(|error| DbErr::Type(error.to_string()))?,
        }))
    }

    /// Reset the password of the account a reset link belongs to: spend the link, set
    /// `credential`, verify the address, end every session and spend every other link — one
    /// transaction under the user's lock ([`steps::reset_password`] lists the statements and
    /// why). Returns the user, or `None` for a link that is unknown, used, expired, for another
    /// purpose or another address, or an account that is deactivated or gone; a refusal rolls
    /// everything back. **No session is started**: the caller signs in with the new password.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn reset_password(
        &self,
        hash: TokenHash,
        credential: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Uuid>, DbErr> {
        // A token never changes owner, so its user can be read before the lock.
        let Some(owner) = self
            .db
            .query_one(statement(
                "SELECT user_id::text AS user_id FROM one_time_tokens WHERE token_hash = $1",
                [hash.0.to_vec().into()],
            ))
            .await?
        else {
            return Ok(None);
        };
        let user = uuid_of(&owner, "user_id")?;
        let txn = self.db.begin().await?;
        if !steps::reset_password(&txn, user, hash, credential, now).await? {
            txn.rollback().await?;
            return Ok(None);
        }
        txn.commit().await?;
        Ok(Some(user))
    }

    /// Deactivate `user`: set `deactivated_at` (kept if already set), revoke every family
    /// (`deactivated`) and spend every unused one-time token, in one transaction under the
    /// user's lock. Returns whether the user exists. The statements are [`steps::deactivate`].
    ///
    /// No RPC calls this yet (an admin surface is RT-62); product code calls
    /// `SqlStore::new(db).deactivate(..)`.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn deactivate(&self, user: Uuid, now: DateTime<Utc>) -> Result<bool, DbErr> {
        let txn = self.db.begin().await?;
        if !steps::deactivate(&txn, user, now).await? {
            txn.rollback().await?;
            return Ok(false);
        }
        txn.commit().await?;
        Ok(true)
    }
}
