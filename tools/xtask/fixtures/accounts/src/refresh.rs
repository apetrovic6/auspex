//! Refresh families: rotation, reuse detection and the grace window (`docs/adr/0031`).
//!
//! # The rule
//!
//! A refresh token is 32 random bytes, handed to the client once and stored only as its
//! SHA-256. Signing in starts a **family**; each refresh **spends** the presented token and mints
//! a successor in the same family. A spent token that comes back means two parties held it, and
//! there is no telling from here which one is asking, so the whole family is revoked (`reuse`)
//! and both must sign in again — which only the one who knows the password can do.
//!
//! Unless it is one client racing itself. A browser that fires several calls at once has them
//! all refresh with the same token; one wins and the rest find it spent through no fault of
//! anyone's. So a spent token is accepted again, and given another successor in the same family,
//! when **all three** hold:
//!
//! - it was spent by rotation (not by a logout or a sweep),
//! - within `refresh_grace_seconds`,
//! - **and its family still has a live member.**
//!
//! The last condition is the load-bearing one. Recency alone would resurrect a family reuse
//! detection had just swept: the sweep leaves already-spent rows as they were, so a stolen token
//! keeps its recent rotation time. A swept family has no live member, so it never qualifies.
//!
//! # One lineage outside the window
//!
//! A grace successor is a second live member of the family: a second **lineage**. Left alone,
//! each holder would go on presenting only its own unspent token, no spent token would ever come
//! back, and reuse detection would never fire. That is exactly what a thief who replays a stolen
//! token inside the window wants, whether the replay lands just before the victim's refresh or
//! just after it (the slice 1 security review's F1). So the window's successors are allowed for
//! **exactly one window**: when [`Store::rotate`] wins, it also revokes every *other* live member
//! of the family created more than `refresh_grace_seconds` ago, as
//! [`RevokedReason::Superseded`]. The grace window applies only to `rotated`, so a superseded
//! token that comes back is reuse, and sweeps the family.
//!
//! A legitimate client never presents a superseded token: the losers of a race it ran with
//! itself are orphaned (a browser keeps only the last `Set-Cookie`, a native client stores one
//! token), and only the token it kept refreshes again. A forked thief or victim is caught at the
//! first refresh after the window, so within one access TTL of normal use at most one lineage
//! survives any grace event.
//!
//! The cost, accepted (re-review N1 of #109): two holders that each keep their **own** token of
//! one family — a native app and a widget that copied its token, two processes — are both
//! signed out at the first refresh after the window, every time, because a second legitimate
//! holder and a thief look the same. A client keeps one stored token per session, refreshes it
//! under a lock shared by everything that uses it (the web's Web Locks, ADR 0029) and re-reads it
//! before each refresh. Callers sharing one cookie jar are unaffected.
//!
//! # The three defects fishing had, and where each is fixed
//!
//! 1. **Rotation was a read followed by an unconditional update**, so two refreshes that both
//!    read the row before either revoked it both minted a live successor, and neither saw reuse.
//!    Here, spending is [`Store::rotate`]: a conditional update (`… WHERE revoked_at IS NULL`)
//!    that reports whether *this* call spent the token. A caller that lost goes through the
//!    grace-window check exactly as one that found the token already spent.
//! 2. **Refresh never looked at the user**, so a deactivated account kept refreshing for 30
//!    days. Here the stored row carries the user's state, a deactivated user is refused and every
//!    family of theirs revoked (`deactivated`), and the store re-checks inside the write.
//! 3. **The refresh token was in the response body as well as the cookie.** That one is a
//!    property of the transport, not of this module: a [`Session`] hands the token back exactly
//!    once, and the service decides where it travels (body for native clients, cookie for the
//!    web, never both).
//!
//! # What the store promises
//!
//! Every [`Store`] **write** (`insert`, `rotate`, `extend`, `revoke_family`, `revoke_user`) is
//! **serialized per user**: no other write touching any token of the same user interleaves with
//! it. Per *family* is not enough. A `revoke_user` (a password reset, "sign out everywhere") that
//! ran between a rotation's spend and its insert would revoke the spent token, never see the
//! successor, and leave it live with nothing later to re-check it (the review's F2). [`Store`]
//! gives the SQL shape. [`crate::testing::MemoryStore`] keeps a lock per user, and can pause a
//! rotation between its spend and its insert so a test can drive exactly that race. Serialized
//! writes are what make the state machine below correct under concurrency without its own
//! locking: every decision it acts on is re-made inside the write that acts on it.
//!
//! Two more things a SQL store must hold to (re-review N3 of #109):
//!
//! - **Isolation: READ COMMITTED** (Postgres's and sea-orm's default). The "lock as the first
//!   statement" shape relies on each later statement taking a fresh snapshot *after* the lock was
//!   granted. Under REPEATABLE READ or SERIALIZABLE the snapshot is taken at the first statement,
//!   before the lock, so a `revoke_user` that waited for a rotation could not see its successor;
//!   in practice it fails with a serialization error instead, which a caller that swallowed it
//!   would turn back into a live session. So: a [`StoreError`] from a revocation must fail the
//!   reset or sign-out that asked for it, never be logged and ignored.
//! - **Every time is the caller's.** `created_at`, `expires_at` and `revoked_at` are the values
//!   passed in ([`NewToken`], `now`), never the database's `now()`, and the comparisons
//!   (`expires_at > now`, `created_at < superseded_before`) use the passed values too. The state
//!   machine computes the supersede cutoff from its own clock; a store that stamped rows with
//!   the database clock would compare two clocks, and any skew between them would move the
//!   grace window.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::settings::Lifetimes;

/// An opaque refresh token, as the client holds it.
///
/// `Debug` is redacted: the token is a bearer credential for up to the refresh TTL.
#[derive(Clone, PartialEq, Eq)]
pub struct RefreshToken(String);

impl RefreshToken {
    /// 32 bytes from the CSPRNG, base64url without padding (no `+`, `/` or `=` to escape in a
    /// cookie or a URL).
    #[must_use]
    pub fn generate() -> Self {
        Self(crate::b64url(&crate::random_bytes::<32>()))
    }

    /// The token as it is handed to the client.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// What the store keys it by.
    #[must_use]
    pub fn hash(&self) -> TokenHash {
        TokenHash::of(&self.0)
    }
}

impl fmt::Debug for RefreshToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RefreshToken([REDACTED])")
    }
}

/// SHA-256 of a token's text. A database holding these can mint nothing.
///
/// Hashed from the exact string the client holds, and only here, so a row and every later
/// lookup derive the digest the same way — a second derivation that diverged would fail
/// silently, as a token that is simply never found again.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TokenHash(pub [u8; 32]);

impl TokenHash {
    /// The hash of a presented token.
    #[must_use]
    pub fn of(token: &str) -> Self {
        Self(crate::sha256(token.as_bytes()))
    }
}

impl fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenHash(..)")
    }
}

/// Why a token was revoked: `refresh_tokens.revoked_reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokedReason {
    /// Spent by a refresh. The only reason the grace window applies to.
    Rotated,
    /// The family was signed out.
    Logout,
    /// A spent token came back outside the grace window: the family was swept.
    Reuse,
    /// A password reset ended every session.
    Reset,
    /// "Sign out everywhere".
    SignoutAll,
    /// The user was deactivated.
    Deactivated,
    /// Another lineage of the family rotated after this token's grace window had passed: one
    /// lineage survives the window, and this was not it. Never inside the window, so a
    /// superseded token that comes back is reuse.
    Superseded,
    /// A password change ended every session. The device that changed it got a fresh family in
    /// the same transaction.
    PasswordChange,
}

impl RevokedReason {
    /// The column's spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rotated => "rotated",
            Self::Logout => "logout",
            Self::Reuse => "reuse",
            Self::Reset => "reset",
            Self::SignoutAll => "signout_all",
            Self::Deactivated => "deactivated",
            Self::Superseded => "superseded",
            Self::PasswordChange => "password_change",
        }
    }

    /// Whether this reason ended its token's **whole family, or every family of the user,** in
    /// one write: a sign-out, a reset or change, "sign out everywhere", a deactivation.
    ///
    /// The family of such a token has no live member left to sweep: the write that revoked this
    /// token revoked them all, and every later insert into a family needs a live member. So it
    /// is refused as [`Refused::Ended`], without a sweep, rather than as reuse — at `info` for
    /// the reasons every device of the user hits at once, at `warn` for the ones a replay of is
    /// worth an alert ([`Self::is_a_theft_signal_when_replayed`]). `rotated`, `superseded` and
    /// `reuse` are not terminal: those are the reasons a family can still have a live member,
    /// which is what a sweep is for.
    #[must_use]
    pub const fn ends_the_family(self) -> bool {
        match self {
            Self::Logout
            | Self::Reset
            | Self::SignoutAll
            | Self::Deactivated
            | Self::PasswordChange => true,
            Self::Rotated | Self::Reuse | Self::Superseded => false,
        }
    }

    /// Whether a token revoked for this reason coming back is worth a **warning**: a terminal
    /// reason the *user* chose — a sign-out, "sign out everywhere", a password change — which is
    /// what someone does to cut off a thief, so the token's return is the replay most worth
    /// alerting on. `reset` and `deactivated` end every device at once, and every one of them
    /// lands on its next refresh, so those log at `info`. Nothing is swept either way
    /// ([`Self::ends_the_family`]).
    #[must_use]
    pub const fn is_a_theft_signal_when_replayed(self) -> bool {
        matches!(self, Self::Logout | Self::SignoutAll | Self::PasswordChange)
    }

    /// From the column, or `None` for a spelling this build does not know.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Rotated,
            Self::Logout,
            Self::Reuse,
            Self::Reset,
            Self::SignoutAll,
            Self::Deactivated,
            Self::Superseded,
            Self::PasswordChange,
        ]
        .into_iter()
        .find(|reason| reason.as_str() == text)
    }
}

/// What must still hold, under the user's lock, for [`Store::insert`] to start a family.
///
/// The check belongs to the write, not to the caller that decided to start a session. A sign-in
/// reads the password credential, spends argon2's time on it, and only then starts a family. A
/// password change (or, later, a reset) that commits in between replaces the credential and
/// revokes every family the user has; an insert that did not re-check would start a new one after
/// that sweep, and whoever knew the **old** password would hold a session minted after it was
/// changed.
#[derive(Clone, PartialEq, Eq)]
pub enum Guard {
    /// The user exists and is not deactivated. For a session no password check started: a
    /// registration without verification.
    Active,
    /// As [`Guard::Active`], **and** the user's password credential is still exactly this one:
    /// the PHC string the caller just checked, compared `IS NOT DISTINCT FROM`, so `None` means
    /// "the account still has no password identity". A server-side string against a
    /// server-side string — not a secret compared with attacker input, so plain equality.
    Credential(Option<String>),
}

impl fmt::Debug for Guard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The PHC string is a hash, not the password, but a log has no use for it either.
        match self {
            Self::Active => f.write_str("Active"),
            Self::Credential(Some(_)) => f.write_str("Credential(Some(..))"),
            Self::Credential(None) => f.write_str("Credential(None)"),
        }
    }
}

/// A row to insert.
#[derive(Debug, Clone)]
pub struct NewToken {
    pub id: Uuid,
    pub family_id: Uuid,
    pub user_id: Uuid,
    pub hash: TokenHash,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// A row as found, with the state of the user it belongs to.
#[derive(Debug, Clone)]
pub struct StoredToken {
    pub id: Uuid,
    pub family_id: Uuid,
    pub user_id: Uuid,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    /// `None` when unrevoked, and also for a reason this build cannot read — which the state
    /// machine treats as "not rotated", so the grace window never applies to it.
    pub revoked_reason: Option<RevokedReason>,
    /// Whether `users.deactivated_at` is set. Read with the row, so a deactivated user is seen
    /// without a second query.
    pub user_deactivated: bool,
    /// Whether `users.email_verified_at` is set. Read with the row, so a service that requires a
    /// verified address refuses an unverified user's refresh as well as its sign-in — including
    /// a session started while the requirement was off (security review #110 F4).
    pub user_email_verified: bool,
}

/// What [`Store::rotate`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    /// This call spent the token, superseded the family's other lineages older than the grace
    /// window, and inserted the successor.
    Rotated {
        /// How many other live members were revoked as [`RevokedReason::Superseded`].
        superseded: u64,
    },
    /// The token was already spent when the write ran: this request lost a race (or replays).
    /// Nothing was inserted.
    AlreadySpent,
    /// The user was deactivated by the time the write ran. Nothing was spent or inserted.
    UserDeactivated,
}

/// The store could not answer. Opaque: the state machine never inspects it, and a service maps
/// it to `internal`.
#[derive(Debug, thiserror::Error)]
#[error("the refresh-token store failed: {0}")]
pub struct StoreError(#[source] pub Box<dyn std::error::Error + Send + Sync>);

impl StoreError {
    /// Wrap any error.
    pub fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(error))
    }
}

/// The persistence a family needs, implemented by the owning service over its own tables.
///
/// Times are passed in rather than read, so a store and the state machine agree on "now" to the
/// microsecond and a test can move it.
///
/// # Every write is serialized per user
///
/// [`Store::insert`], [`Store::rotate`], [`Store::extend`], [`Store::revoke_family`] and
/// [`Store::revoke_user`] each run as **one transaction that excludes every other write touching
/// any token of the same user**. Per family is not enough. Under per-family locking, a
/// `revoke_user` that runs between a rotation's spend and its insert revokes the spent token,
/// cannot see the successor (it commits after the revoke's statement snapshot), and leaves it
/// live. The password reset or "sign out everywhere" then does not sign the attacker out, and
/// nothing later catches it.
///
/// The SQL shape: begin, then, as the transaction's **first statement**,
/// `SELECT id, deactivated_at FROM users WHERE id = $1 FOR UPDATE` (or a transaction-scoped
/// advisory lock on the user id, `pg_advisory_xact_lock`), then the method's reads and writes,
/// then commit. Prefer the row lock. It also orders every write after any
/// `UPDATE users SET deactivated_at …` that committed before it, and the `deactivated_at` it
/// returns is the value to re-check, which makes the deactivation re-check exact rather than one
/// access TTL late. Lock the user even for a write whose rows are all in one family. A family
/// belongs to one user forever, so `revoke_family` may read the family's user before it takes
/// the lock.
///
/// [`Store::find`] is a plain read and takes no lock: the state machine never acts on what it
/// read, only on what a write re-decides. The one exception is `user_email_verified`, which no
/// write re-checks: an address only ever goes from unverified to verified, so a stale `false`
/// refuses a refresh that a retry would allow, and never the reverse. A feature that can make a
/// verified address unverified again (an address change) must revoke the user's families in the
/// same transaction, under the user's lock.
pub trait Store: Send + Sync {
    /// The row whose hash is `hash`, revoked or not — *unfiltered*, because why a row is
    /// unusable is the signal: filtering a revoked row out would make it look like a token that
    /// never existed, which is the distinction reuse detection is built on.
    fn find(
        &self,
        hash: TokenHash,
    ) -> impl Future<Output = Result<Option<StoredToken>, StoreError>> + Send;

    /// Insert the first token of a new family **only if** its user exists, is not deactivated,
    /// and `guard` still holds, all read under the write's lock. Returns whether it was inserted.
    /// Serialized per user (see the trait).
    ///
    /// The checks are the write's, not the caller's (security review #110 F3, and [`Guard`]). A
    /// sign-in reads an active user and a credential, then spends the password hash's time; a
    /// deactivation or password change that commits meanwhile revokes every family the user has,
    /// and an insert that did not re-check would start a new one after the sweep. In SQL, the
    /// deactivation check is the `deactivated_at` the lock statement returned, and
    /// [`Guard::Credential`] is one more statement after the lock — `SELECT credential FROM
    /// identities WHERE user_id = $1 AND provider = 'password'` — compared `IS NOT DISTINCT FROM`.
    fn insert(
        &self,
        token: NewToken,
        guard: Guard,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send;

    /// As one step, serialized per user (see the trait), and **only if** `presented` is still
    /// unrevoked and its user is not deactivated:
    ///
    /// 1. spend `presented` with a conditional update: `… SET revoked_at = $now,
    ///    revoked_reason = 'rotated' WHERE id = $presented AND revoked_at IS NULL`;
    /// 2. supersede the family's other lineages: `… SET revoked_at = $now, revoked_reason =
    ///    'superseded' WHERE family_id = $family AND revoked_at IS NULL AND expires_at > $now
    ///    AND created_at < $superseded_before`, which is every *other* live member created
    ///    before the grace window (the state machine passes `now - refresh_grace_seconds`);
    /// 3. insert `successor`.
    ///
    /// If the token was already spent, or the user is deactivated, nothing is written at all.
    fn rotate(
        &self,
        presented: Uuid,
        successor: NewToken,
        now: DateTime<Utc>,
        superseded_before: DateTime<Utc>,
    ) -> impl Future<Output = Result<Rotation, StoreError>> + Send;

    /// Insert `successor` into its family **only if** the family has a live member (unrevoked
    /// and unexpired at `now`) and the user is not deactivated. Returns whether it was inserted.
    /// Serialized per user (see the trait).
    ///
    /// The grace window's write. The check and the insert are one step so a sweep cannot land
    /// between them and leave a live token in a swept family.
    fn extend(
        &self,
        successor: NewToken,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send;

    /// Revoke every unrevoked row of `family`. Rows already revoked keep their time and reason:
    /// they record when each token was spent, which is the evidence a sweep acts on. Serialized
    /// per user (see the trait): it locks the family's owner.
    fn revoke_family(
        &self,
        family: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<u64, StoreError>> + Send;

    /// Revoke every unrevoked row of every family of `user`. Serialized per user (see the trait).
    /// That is what lets it reach the successor a racing rotation is inserting: either the
    /// rotation commits first and its successor is revoked here, or it runs after and finds its
    /// token already revoked.
    ///
    /// An error here must fail the reset or sign-out that asked for it (see "What the store
    /// promises"): "signed out everywhere" while a session still works is never a safe answer.
    fn revoke_user(
        &self,
        user: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<u64, StoreError>> + Send;
}

/// A session just started or renewed: the refresh token to hand over, once.
#[derive(Debug)]
pub struct Session {
    pub user_id: Uuid,
    pub family_id: Uuid,
    /// The only copy of the token outside the client. The service puts it in exactly one place.
    pub refresh_token: RefreshToken,
    pub expires_at: DateTime<Utc>,
}

/// Why a refresh was refused.
///
/// Every variant gets the **same** answer on the wire (`unauthenticated`, as for a token that never
/// existed): a caller told "reuse detected" learns the token was real and that they were beaten to
/// it. The variants are for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No row for this token.
    Unknown,
    /// Past `expires_at`.
    Expired,
    /// A spent token outside the grace window, or with no live family member: the family was
    /// swept.
    Reuse,
    /// The user is deactivated, and their families were revoked — or, at a sign-in, the user was
    /// deactivated or gone, **or its password credential changed**, after the caller checked it
    /// ([`Guard`]). One variant for both: either way the session must not exist, and the wire
    /// says the same thing.
    Deactivated,
    /// The token was revoked by a write that ended its whole family or every family of the user
    /// ([`RevokedReason::ends_the_family`]): a sign-out, a password change or reset, "sign out
    /// everywhere", a deactivation. The family has no live member left, so nothing is swept.
    /// After a reset or deactivation it is a device that has not heard yet (`info`); after a
    /// sign-out, "sign out everywhere" or a change it may be the thief those were meant to cut
    /// off (`warn`, [`RevokedReason::is_a_theft_signal_when_replayed`]).
    Ended,
    /// The user's address is unverified, and verification is required
    /// ([`Sessions::require_verified_email`]). Nothing is revoked: verifying the address and
    /// signing in is the way back.
    Unverified,
}

impl Refused {
    /// A fixed sentence for the log.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Unknown => "no row for that refresh token",
            Self::Expired => "the refresh token is past its expiry",
            Self::Reuse => "a spent refresh token came back; the family was revoked",
            Self::Deactivated => "the account is deactivated or its credential changed",
            Self::Ended => {
                "the session was ended by a sign-out, a password change or reset, sign out \
                 everywhere, or a deactivation"
            }
            Self::Unverified => "the address is unverified and verification is required",
        }
    }
}

/// A refresh that did not produce a session.
#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    #[error("refresh refused: {}", .0.reason())]
    Refused(Refused),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Where "now" comes from. A function so a test can move it.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The state machine over a [`Store`].
pub struct Sessions<S> {
    store: S,
    lifetimes: Lifetimes,
    clock: Clock,
    require_verified_email: bool,
}

impl<S: Store> Sessions<S> {
    /// Over `store`, with `lifetimes` from validated settings and the system clock.
    pub fn new(store: S, lifetimes: Lifetimes) -> Self {
        Self::with_clock(store, lifetimes, Arc::new(Utc::now))
    }

    /// [`Sessions::new`] with an explicit clock.
    pub fn with_clock(store: S, lifetimes: Lifetimes, clock: Clock) -> Self {
        Self {
            store,
            lifetimes,
            clock,
            require_verified_email: true,
        }
    }

    /// Whether a refresh is refused for a user whose address is unverified: the service's
    /// `[auth] require_email_verification`. **On by default**, as that setting is, so a caller
    /// that forgets to pass it gets the stricter answer.
    ///
    /// Checked at every refresh, not only at sign-in. Otherwise a product that ran with the
    /// setting off and then turned it on would keep every unverified user's sessions alive for
    /// as long as they kept refreshing, since each rotation renews the refresh TTL (security
    /// review #110 F4).
    #[must_use]
    pub const fn require_verified_email(mut self, required: bool) -> Self {
        self.require_verified_email = required;
        self
    }

    /// The store, for the service's own queries alongside.
    pub const fn store(&self) -> &S {
        &self.store
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    fn successor(
        &self,
        user_id: Uuid,
        family_id: Uuid,
        now: DateTime<Utc>,
    ) -> (NewToken, RefreshToken) {
        let token = RefreshToken::generate();
        let row = NewToken {
            id: Uuid::now_v7(),
            family_id,
            user_id,
            hash: token.hash(),
            created_at: now,
            // Checked: validated settings keep the TTL far from overflow, but `Lifetimes` is
            // public. A sum past chrono's range fails closed, as a token that is already
            // expired, instead of panicking on every sign-in.
            expires_at: now
                .checked_add_signed(self.lifetimes.refresh)
                .unwrap_or_else(|| {
                    tracing::error!(
                        "the refresh TTL overflows the clock; issuing an expired token"
                    );
                    now
                }),
        };
        (row, token)
    }

    const fn session(row: &NewToken, token: RefreshToken) -> Session {
        Session {
            user_id: row.user_id,
            family_id: row.family_id,
            refresh_token: token,
            expires_at: row.expires_at,
        }
    }

    /// Start a new family for `user_id`: a sign-in, inserted only if `guard` still holds under
    /// the user's lock.
    ///
    /// # Errors
    ///
    /// [`RefreshError::Refused`] with [`Refused::Deactivated`] if, by the time the store's write
    /// ran, the user was deactivated or gone, or `guard` no longer held (the password changed
    /// after it was checked). The caller answers it as it answers any refused sign-in, and mints
    /// nothing. [`RefreshError::Store`] if the row could not be written.
    pub async fn start(&self, user_id: Uuid, guard: Guard) -> Result<Session, RefreshError> {
        let (row, session) = self.mint(user_id);
        if !self.store.insert(row, guard).await? {
            return Err(RefreshError::Refused(Refused::Deactivated));
        }
        Ok(session)
    }

    /// A fresh family for `user_id`, **not stored**: the row a caller's own transaction inserts,
    /// and the session to hand over once that transaction has committed.
    ///
    /// For a write that must revoke every family and start a new one atomically: a password
    /// change keeps the device that made it signed in, and nothing (a racing "sign out
    /// everywhere", a reset) can land between the revocation and the insert. The caller inserts
    /// the row under the user's lock, after its revocation, holding to everything
    /// [`Store::insert`] promises. A session whose row never committed is a token nobody finds.
    #[must_use]
    pub fn mint(&self, user_id: Uuid) -> (NewToken, Session) {
        let (row, token) = self.successor(user_id, Uuid::now_v7(), self.now());
        let session = Self::session(&row, token);
        (row, session)
    }

    /// Exchange `presented` for a successor in the same family.
    ///
    /// # Errors
    ///
    /// [`RefreshError::Refused`] (one answer on the wire for all of them), or
    /// [`RefreshError::Store`].
    pub async fn refresh(&self, presented: &str) -> Result<Session, RefreshError> {
        let now = self.now();
        let Some(row) = self.store.find(TokenHash::of(presented)).await? else {
            return Err(RefreshError::Refused(Refused::Unknown));
        };

        // Before anything else, and before reuse detection: a deactivated user gets no session
        // whatever the token's state, and whatever live families they have go with it.
        if row.user_deactivated {
            return Err(self.deactivated(row.user_id, now).await);
        }

        if self.require_verified_email && !row.user_email_verified {
            return Err(RefreshError::Refused(Refused::Unverified));
        }

        if row.revoked_at.is_some() {
            return self.spent(&row, now).await;
        }

        if row.expires_at <= now {
            return Err(RefreshError::Refused(Refused::Expired));
        }

        let (successor, token) = self.successor(row.user_id, row.family_id, now);
        // The window's other successors are allowed for exactly one window. Older than that,
        // they are another lineage, and the one rotating now is the one that survives.
        let superseded_before = now
            .checked_sub_signed(self.lifetimes.grace)
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        match self
            .store
            .rotate(row.id, successor.clone(), now, superseded_before)
            .await?
        {
            Rotation::Rotated { superseded } => {
                if superseded > 0 {
                    tracing::info!(
                        family_id = %row.family_id,
                        superseded,
                        "rotated outside the grace window; superseded the family's other lineages"
                    );
                }
                Ok(Self::session(&successor, token))
            }
            Rotation::UserDeactivated => Err(self.deactivated(row.user_id, now).await),
            // Lost the race: somebody spent it between `find` and here. Re-read it, so the
            // grace check sees when and why it was spent, and treat it exactly as a token
            // found already spent — the case fishing's read-then-update never reached.
            Rotation::AlreadySpent => {
                let row = self
                    .store
                    .find(TokenHash::of(presented))
                    .await?
                    .ok_or(RefreshError::Refused(Refused::Unknown))?;
                if row.revoked_at.is_none() {
                    // A store that said "already spent" about an unspent row broke its
                    // contract; refusing is the only answer that cannot mint a second lineage.
                    tracing::error!(
                        "the store reported a lost rotation for a token it still holds as live"
                    );
                    return Err(RefreshError::Refused(Refused::Reuse));
                }
                self.spent(&row, now).await
            }
        }
    }

    /// A spent token came back: the grace window, or a sweep.
    async fn spent(&self, row: &StoredToken, now: DateTime<Utc>) -> Result<Session, RefreshError> {
        let within_grace = row.revoked_reason == Some(RevokedReason::Rotated)
            && row
                .revoked_at
                .is_some_and(|revoked| now - revoked <= self.lifetimes.grace);
        if within_grace {
            let (successor, token) = self.successor(row.user_id, row.family_id, now);
            // The live-member condition is checked inside the insert, not here, so a sweep
            // cannot land between the check and the write.
            if self.store.extend(successor.clone(), now).await? {
                tracing::info!(
                    family_id = %row.family_id,
                    "concurrent refresh inside the grace window; issued another successor"
                );
                return Ok(Self::session(&successor, token));
            }
        }

        // A token a sign-out, change, reset, "sign out everywhere" or deactivation revoked: that
        // write revoked its whole family (or every family of the user), so there is no live
        // member to sweep, and it is refused as `Ended` without one. A reason this build cannot
        // read (`None`: a newer replica's spelling) is not one of these, and still sweeps: a
        // no-op if it was terminal, and the safe answer if it was not.
        if let Some(reason) = row.revoked_reason.filter(|reason| reason.ends_the_family()) {
            // How long ago the session was ended, for alerting: see the warning below.
            let revoked_seconds_ago = row
                .revoked_at
                .map_or(0, |revoked| (now - revoked).num_seconds());
            if reason.is_a_theft_signal_when_replayed() {
                // Somebody signed out, signed out everywhere or changed the password — the
                // things a user does to cut off a thief — and the token came back anyway. The
                // session is still over, but this is the replay most worth alerting on
                // (security review of #125, LOW-4), so it stays at `warn`, under a message of
                // its own that alerting can tell apart from reuse.
                //
                // **Not a page per event.** Sign out everywhere and a change end every family of
                // the user, so each of the user's *other, legitimate* devices logs this once, at
                // its next refresh — usually within an access TTL of the revocation. An alert on
                // this message needs a per-user threshold or deduplication window, or should
                // key on `revoked_seconds_ago` well beyond the access TTL (a token held back and
                // replayed later, which no honest device does).
                tracing::warn!(
                    family_id = %row.family_id,
                    user_id = %row.user_id,
                    revoked_reason = reason.as_str(),
                    revoked_seconds_ago,
                    "refresh token replayed after the session was ended: {}",
                    reason.as_str()
                );
            } else {
                // A reset or a deactivation: every other device of the user lands here at its
                // next refresh, and a warning each would page someone for nothing.
                tracing::info!(
                    family_id = %row.family_id,
                    user_id = %row.user_id,
                    revoked_reason = reason.as_str(),
                    revoked_seconds_ago,
                    "session ended: {}",
                    reason.as_str()
                );
            }
            return Err(RefreshError::Refused(Refused::Ended));
        }

        tracing::warn!(
            family_id = %row.family_id,
            user_id = %row.user_id,
            revoked_reason = row.revoked_reason.map_or("unknown", RevokedReason::as_str),
            "refresh token reuse detected; revoking the family"
        );
        self.store
            .revoke_family(row.family_id, RevokedReason::Reuse, now)
            .await?;
        Err(RefreshError::Refused(Refused::Reuse))
    }

    async fn deactivated(&self, user: Uuid, now: DateTime<Utc>) -> RefreshError {
        match self
            .store
            .revoke_user(user, RevokedReason::Deactivated, now)
            .await
        {
            Ok(_) => RefreshError::Refused(Refused::Deactivated),
            Err(error) => RefreshError::Store(error),
        }
    }

    /// Sign out the session `presented` belongs to: revoke its **whole family**, which *is* this
    /// device's session — not one row, as fishing did, which left the predecessor chain's live
    /// successor (if any) working.
    ///
    /// Revoked, not deleted: a deleted row would make a later replay of a logged-out token look
    /// like a token that never existed, hiding the theft signal most worth having. That replay
    /// is refused as [`Refused::Ended`] — the family is already empty, so nothing is swept — and
    /// logged at `warn` as "refresh token replayed after the session was ended: logout", apart
    /// from reuse ([`RevokedReason::is_a_theft_signal_when_replayed`]). An unknown or
    /// already-revoked token is not an error — there is nothing to authenticate a logout against
    /// but the token itself, and clearing what is not there is harmless.
    ///
    /// Returns whether a family was found.
    ///
    /// # Errors
    ///
    /// [`StoreError`]: the caller must say so, because telling a caller they are signed out when
    /// the credential they asked to revoke still works is the one answer that is never safe.
    pub async fn logout(&self, presented: &str) -> Result<bool, StoreError> {
        let Some(row) = self.store.find(TokenHash::of(presented)).await? else {
            return Ok(false);
        };
        self.store
            .revoke_family(row.family_id, RevokedReason::Logout, self.now())
            .await?;
        Ok(true)
    }

    /// Revoke every family of `user` — deactivation, a password reset or change, "sign out
    /// everywhere".
    ///
    /// # Errors
    ///
    /// [`StoreError`].
    pub async fn revoke_all(&self, user: Uuid, reason: RevokedReason) -> Result<u64, StoreError> {
        self.store.revoke_user(user, reason, self.now()).await
    }
}

impl<S> fmt::Debug for Sessions<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sessions")
            .field("lifetimes", &self.lifetimes)
            .field("require_verified_email", &self.require_verified_email)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
