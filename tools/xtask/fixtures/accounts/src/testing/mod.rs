//! Test support: an in-memory [`Store`], committed test-only keys, and settings that load.
//!
//! Behind the `testing` feature, which a service enables only from `[dev-dependencies]`, so no
//! binary carries these keys. They are public and protect nothing: a token signed with them is
//! accepted by an issuer configured with them and by nothing else.
//!
//! The keys were made with `openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256` (A and
//! B) and `ec_paramgen_curve:P-384` (the pair the issuer must refuse), the `.pub.pem` halves with
//! `openssl pkey -pubout`. They are `.pem` files for the reason `oidc::testing`'s are, and the
//! pipeline's source fileset lists this directory beside that one (`nix/pipeline/pipeline.nix`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use identity::{Identity, IdentityLayer, VerifyCredential};
use tokio::sync::{Barrier, Mutex as AsyncMutex, OwnedMutexGuard, oneshot};
use uuid::Uuid;

use crate::refresh::{
    Guard, NewToken, RevokedReason, Rotation, Store, StoreError, StoredToken, TokenHash,
};
use crate::settings::{AuthSettings, CookieKeySetting, IssuerSettings, SigningKeySetting};

/// The issuer every test settings literal names. Loopback `http`, which the issuer rule accepts;
/// nothing listens there and nothing ever asks.
pub const PUBLIC_URL: &str = "http://127.0.0.1:1";

/// Test-only P-256 key A (PKCS#8). The default signing key of [`settings`].
pub const SIGNING_KEY_A_PEM: &str = include_str!("test-only-signing-key-a.pem");
/// Key A's public half (SPKI), to publish after a rotation away from it.
pub const PUBLIC_A_PEM: &str = include_str!("test-only-signing-key-a.pub.pem");
/// Test-only P-256 key B (PKCS#8), for rotation and for "another issuer".
pub const SIGNING_KEY_B_PEM: &str = include_str!("test-only-signing-key-b.pem");
/// Key B's public half (SPKI), to publish.
pub const PUBLIC_B_PEM: &str = include_str!("test-only-signing-key-b.pub.pem");
/// A P-384 key, which the issuer must refuse to sign with.
pub const P384_PEM: &str = include_str!("test-only-p384-key.pem");
/// Its public half, which the issuer must refuse to publish.
pub const P384_PUBLIC_PEM: &str = include_str!("test-only-p384-key.pub.pem");

/// A web issuer's test cookie key, which protects nothing.
///
/// Standard padded base64 of the 32 ASCII bytes `01234567890123456789012345678901`: the public
/// constant the VM tests supply as `APP__AUTH__COOKIE_KEY` (`nix/pipeline/vm-tests.nix`) and
/// OIDC `--web`'s generated tests use, so a cookie sealed in one opens in another.
pub const COOKIE_KEY: &str = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";

/// Rate-limit settings whose buckets do not refill within any test's runtime.
///
/// Production defaults with [`crate::rate_limit::Config::period_multiplier`] raised: a test that
/// asserts the ninth registration is refused must not regain a token because the eight argon2
/// hashes before it were slow. Any test that *needs* a refill (reclamation, overflow recovery)
/// must build its own `Config` instead of starting from this — and one that only overrides
/// quotas must spread this base, not `Config::default()`, or the multiplier silently resets.
#[must_use]
pub fn rate_limit() -> crate::rate_limit::Config {
    crate::rate_limit::Config {
        period_multiplier: 86_400,
        ..crate::rate_limit::Config::default()
    }
}

/// Every permit of the process's argon2 semaphore (`password`), held until the returned guard
/// drops: no hash or verification can start meanwhile.
///
/// How a test outside this crate shows a path does **no** password work — it answers while
/// this is held — and that another does: it does not. `password.rs`'s own concurrency test does
/// the same from inside. The semaphore is process-wide, so every other test in the binary waits
/// for its password work while this is held: hold it for milliseconds, never across a sleep.
///
/// # Panics
///
/// Never in practice: only for a CPU count past `u32::MAX`, or a closed semaphore, which this
/// crate never closes.
pub async fn hold_password_work() -> tokio::sync::OwnedSemaphorePermit {
    let all = u32::try_from(crate::password::permits()).expect("a CPU count fits in u32");
    crate::password::capacity()
        .acquire_many_owned(all)
        .await
        .expect("the password semaphore is never closed")
}

/// `[auth]` as a deployment supplies it: [`PUBLIC_URL`], key A, and [`rate_limit`]'s
/// test-stretched periods. No cookie key, which an issuer without web pages refuses: that is
/// [`web_settings`].
#[must_use]
pub fn settings() -> AuthSettings {
    AuthSettings {
        public_url: PUBLIC_URL.to_owned(),
        email: crate::mail::EmailSettings {
            transport: Some(crate::mail::Transport::Smtp),
            from: "test@example.com".to_owned(),
            smtp: Some(crate::mail::SmtpSettings {
                host: "localhost".to_owned(),
                port: 465,
                tls: crate::mail::Encryption::Implicit,
                username: None,
                password: None,
                ca_pem: None,
                timeout_seconds: 30,
            }),
        },
        issuer: IssuerSettings {
            signing_key: SigningKeySetting::new(SIGNING_KEY_A_PEM.to_owned()),
            published_keys: Vec::new(),
        },
        rate_limit: rate_limit(),
        ..AuthSettings::default()
    }
}

/// [`settings`] for an issuer that serves its own sign-in pages: the same, with [`COOKIE_KEY`].
/// `validate_web` accepts it; `validate`, as for any issuer without web pages, refuses it.
#[must_use]
pub fn web_settings() -> AuthSettings {
    AuthSettings {
        cookie_key: CookieKeySetting::new(COOKIE_KEY.to_owned()),
        ..settings()
    }
}

/// The subject `token` authenticates as through `identity`'s own layer, or `None`.
///
/// The path every handler's `ctx.principal()?` reads: an `Authorization: Bearer` header, the
/// layer, the verifier, the identity in the request's extensions.
///
/// # Panics
///
/// Panics if the request cannot be built, which with a JWT it can.
pub async fn subject_through_the_seam(
    verifier: Arc<dyn VerifyCredential>,
    token: &str,
) -> Option<String> {
    use tower::{Layer as _, ServiceExt as _};

    let service = IdentityLayer::new(verifier).layer(tower::service_fn(
        |request: http::Request<()>| async move {
            Ok::<_, std::convert::Infallible>(request.extensions().get::<Identity>().cloned())
        },
    ));
    let request = http::Request::builder()
        .header(http::header::AUTHORIZATION, format!("Bearer {token}"))
        .body(())
        .expect("a request");
    match service.oneshot(request).await {
        Ok(Some(Identity::Authenticated(principal))) => Some(principal.subject),
        _ => None,
    }
}

/// One row, as the SQL table holds it.
#[derive(Debug, Clone)]
pub struct Row {
    pub id: Uuid,
    pub family_id: Uuid,
    pub user_id: Uuid,
    pub hash: TokenHash,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub revoked_reason: Option<RevokedReason>,
}

/// A barrier and how many more finds it holds.
type LinedUp = (Arc<Barrier>, usize);

/// The rotation pause, store side: tell the test the token is spent, then wait to be resumed.
type Paused = (oneshot::Sender<()>, oneshot::Receiver<()>);

#[derive(Default)]
struct State {
    rows: Vec<Row>,
    deactivated: HashSet<Uuid>,
    /// Users whose address is unverified. Everyone else is verified, so a test that does not care
    /// about verification never has to say so.
    unverified: HashSet<Uuid>,
    /// Password credentials, as `identities.credential` for `provider = 'password'`. A user
    /// with no entry has no password identity, which [`Guard::Credential(None)`] expects.
    credentials: HashMap<Uuid, String>,
}

/// What a [`MemoryStore`] serializes its writes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Serialization {
    /// The [`Store`] contract: every write excludes every other write of the same user.
    #[default]
    PerUser,
    /// **Weaker than the contract**, on purpose: writes exclude only writes of the same family,
    /// and `revoke_user` takes no lock at all, which is how a plain `UPDATE … WHERE user_id = $1`
    /// behaves beside per-family advisory locks. It exists so a race test can show that it
    /// really drives the interleaving the contract closes. A store a service ships must never
    /// behave like this.
    PerFamily,
}

/// A [`Store`] in memory, keeping the trait's contract.
///
/// Every write holds a lock on its user for its whole duration, as the SQL store holds
/// `users … FOR UPDATE`, and each step of it runs under the state's mutex. Reads take no lock.
///
/// Cloning shares the state, so a test keeps a handle while the `Sessions` owns another.
#[derive(Clone, Default)]
pub struct MemoryStore {
    state: Arc<Mutex<State>>,
    serialization: Serialization,
    /// The write locks, by user id (or family id under [`Serialization::PerFamily`]). Async
    /// locks, because a write may hold one across the rotation pause.
    locks: Arc<Mutex<HashMap<Uuid, Arc<AsyncMutex<()>>>>>,
    /// Waited on after the next `parties` finds answer, when set — how a test lines several
    /// refreshes up so that all of them have read the token before any of them writes. Without
    /// it a "race" between tasks on an in-memory store is usually no race at all. Counted down,
    /// so a loser's second `find` (the re-read after losing) passes straight through.
    find_barrier: Arc<Mutex<Option<LinedUp>>>,
    /// A user to deactivate right after the next `find` has answered — the deactivation that
    /// lands between a refresh's read and its write, made deterministic.
    deactivate_after_find: Arc<Mutex<Option<Uuid>>>,
    /// Where the next winning rotation stops, between its spend and its insert.
    rotation_pause: Arc<Mutex<Option<Paused>>>,
    rotations_won: Arc<AtomicUsize>,
    family_revocations: Arc<AtomicUsize>,
}

/// A rotation stopped between spending its token and inserting the successor, still holding its
/// write lock — the moment a racing `revoke_user` must not get into. From
/// [`MemoryStore::pause_next_rotation`].
#[derive(Debug)]
pub struct RotationPause {
    spent: Option<oneshot::Receiver<()>>,
    resume: oneshot::Sender<()>,
}

impl RotationPause {
    /// Wait until the paused rotation has spent its token.
    ///
    /// # Panics
    ///
    /// Panics if called twice, or if the store was dropped first.
    pub async fn spent(&mut self) {
        self.spent
            .take()
            .expect("`spent` is awaited once")
            .await
            .expect("the store reaches the pause");
    }

    /// Let the rotation insert its successor and commit.
    pub fn resume(self) {
        // The rotation may already have gone (its task aborted); there is nothing to resume.
        let _ = self.resume.send(());
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl MemoryStore {
    /// An empty store keeping the contract.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty store serializing its writes as `serialization` says.
    #[must_use]
    pub fn with_serialization(serialization: Serialization) -> Self {
        Self {
            serialization,
            ..Self::default()
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        locked(&self.state)
    }

    /// Take the write lock for a write of `user` in `family`, held until the guard drops.
    /// `None` when this store's serialization takes no lock for that write.
    async fn serialize(&self, user: Uuid, family: Option<Uuid>) -> Option<OwnedMutexGuard<()>> {
        let key = match self.serialization {
            Serialization::PerUser => user,
            Serialization::PerFamily => family?,
        };
        let lock = Arc::clone(locked(&self.locks).entry(key).or_default());
        Some(lock.lock_owned().await)
    }

    /// Make the next `parties` finds wait for each other, once.
    pub fn line_up_finds(&self, parties: usize) {
        *locked(&self.find_barrier) = Some((Arc::new(Barrier::new(parties)), parties));
    }

    /// Stop lining finds up.
    pub fn stop_lining_up(&self) {
        *locked(&self.find_barrier) = None;
    }

    /// Deactivate `user` right after the next `find` answers.
    pub fn deactivate_after_next_find(&self, user: Uuid) {
        *locked(&self.deactivate_after_find) = Some(user);
    }

    /// Stop the next rotation that wins between its spend and its insert, holding its write
    /// lock, until the returned pause is resumed.
    #[must_use]
    pub fn pause_next_rotation(&self) -> RotationPause {
        let (spent_tx, spent_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        *locked(&self.rotation_pause) = Some((spent_tx, resume_rx));
        RotationPause {
            spent: Some(spent_rx),
            resume: resume_tx,
        }
    }

    /// Mark `user` deactivated, as `users.deactivated_at` would.
    pub fn deactivate(&self, user: Uuid) {
        self.lock().deactivated.insert(user);
    }

    /// Mark `user`'s address unverified, as `users.email_verified_at IS NULL` would.
    pub fn unverify(&self, user: Uuid) {
        self.lock().unverified.insert(user);
    }

    /// Set `user`'s password credential, as a registration, reset or change would; `None`
    /// removes the password identity.
    pub fn set_credential(&self, user: Uuid, credential: Option<&str>) {
        let mut state = self.lock();
        match credential {
            Some(credential) => state.credentials.insert(user, credential.to_owned()),
            None => state.credentials.remove(&user),
        };
        drop(state);
    }

    /// How many [`Store::revoke_family`] calls ran: a reuse sweep or a sign-out, each a write.
    #[must_use]
    pub fn family_revocations(&self) -> usize {
        self.family_revocations.load(Ordering::SeqCst)
    }

    /// Every row, in insertion order.
    #[must_use]
    pub fn rows(&self) -> Vec<Row> {
        self.lock().rows.clone()
    }

    /// The row for `token`.
    #[must_use]
    pub fn row(&self, token: &str) -> Option<Row> {
        let hash = TokenHash::of(token);
        self.lock()
            .rows
            .iter()
            .find(|row| row.hash == hash)
            .cloned()
    }

    /// Unrevoked rows of `family`.
    #[must_use]
    pub fn live_in(&self, family: Uuid) -> usize {
        self.lock()
            .rows
            .iter()
            .filter(|row| row.family_id == family && row.revoked_at.is_none())
            .count()
    }

    /// Unrevoked rows of every family of `user`.
    #[must_use]
    pub fn live_for_user(&self, user: Uuid) -> usize {
        self.lock()
            .rows
            .iter()
            .filter(|row| row.user_id == user && row.revoked_at.is_none())
            .count()
    }

    /// How many [`Store::rotate`] calls spent their token — the number fishing got wrong.
    #[must_use]
    pub fn rotations_won(&self) -> usize {
        self.rotations_won.load(Ordering::SeqCst)
    }

    /// Move `token`'s revocation back in time, as if it had been spent `seconds` ago.
    ///
    /// # Panics
    ///
    /// Panics if there is no such row or it is not revoked.
    pub fn age_revocation(&self, token: &str, seconds: i64) {
        let hash = TokenHash::of(token);
        let mut state = self.lock();
        let row = state
            .rows
            .iter_mut()
            .find(|row| row.hash == hash)
            .expect("a row for the token");
        let revoked = row.revoked_at.expect("a revoked row");
        row.revoked_at = Some(revoked - chrono::Duration::seconds(seconds));
        drop(state);
    }

    /// Overwrite `token`'s revocation reason. `None` on a revoked row is a spelling this build
    /// cannot read — what an older replica sees of a reason a newer one wrote.
    ///
    /// # Panics
    ///
    /// Panics if there is no such row or it is not revoked.
    pub fn set_revoked_reason(&self, token: &str, reason: Option<RevokedReason>) {
        let hash = TokenHash::of(token);
        let mut state = self.lock();
        let row = state
            .rows
            .iter_mut()
            .find(|row| row.hash == hash)
            .expect("a row for the token");
        assert!(row.revoked_at.is_some(), "a revoked row");
        row.revoked_reason = reason;
        drop(state);
    }

    fn insert_row(state: &mut State, token: &NewToken) {
        state.rows.push(Row {
            id: token.id,
            family_id: token.family_id,
            user_id: token.user_id,
            hash: token.hash,
            created_at: token.created_at,
            expires_at: token.expires_at,
            revoked_at: None,
            revoked_reason: None,
        });
    }

    fn revoke_where(
        state: &mut State,
        matches: impl Fn(&Row) -> bool,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> u64 {
        let mut count = 0;
        for row in state
            .rows
            .iter_mut()
            .filter(|row| row.revoked_at.is_none() && matches(row))
        {
            row.revoked_at = Some(now);
            row.revoked_reason = Some(reason);
            count += 1;
        }
        count
    }

    /// The rotation's first step, the conditional spend, or what the rotation returns instead.
    fn spend(&self, presented: Uuid, user: Uuid, now: DateTime<Utc>) -> Result<(), Rotation> {
        let mut state = self.lock();
        if state.deactivated.contains(&user) {
            return Err(Rotation::UserDeactivated);
        }
        let row = state
            .rows
            .iter_mut()
            .find(|row| row.id == presented && row.revoked_at.is_none())
            .ok_or(Rotation::AlreadySpent)?;
        row.revoked_at = Some(now);
        row.revoked_reason = Some(RevokedReason::Rotated);
        drop(state);
        Ok(())
    }

    /// The rotation's last steps: supersede the other lineages older than the window, insert.
    fn supersede_and_insert(
        &self,
        successor: &NewToken,
        now: DateTime<Utc>,
        superseded_before: DateTime<Utc>,
    ) -> u64 {
        let mut state = self.lock();
        let superseded = Self::revoke_where(
            &mut state,
            |row| {
                row.family_id == successor.family_id
                    && row.expires_at > now
                    && row.created_at < superseded_before
            },
            RevokedReason::Superseded,
            now,
        );
        Self::insert_row(&mut state, successor);
        drop(state);
        superseded
    }

    fn extend_now(&self, successor: &NewToken, now: DateTime<Utc>) -> bool {
        let mut state = self.lock();
        if state.deactivated.contains(&successor.user_id) {
            return false;
        }
        let live = state.rows.iter().any(|row| {
            row.family_id == successor.family_id && row.revoked_at.is_none() && row.expires_at > now
        });
        if live {
            Self::insert_row(&mut state, successor);
        }
        drop(state);
        live
    }
}

impl Store for MemoryStore {
    async fn find(&self, hash: TokenHash) -> Result<Option<StoredToken>, StoreError> {
        let found = {
            let state = self.lock();
            state
                .rows
                .iter()
                .find(|row| row.hash == hash)
                .map(|row| StoredToken {
                    id: row.id,
                    family_id: row.family_id,
                    user_id: row.user_id,
                    expires_at: row.expires_at,
                    revoked_at: row.revoked_at,
                    revoked_reason: row.revoked_reason,
                    user_deactivated: state.deactivated.contains(&row.user_id),
                    user_email_verified: !state.unverified.contains(&row.user_id),
                })
        };
        let pending = locked(&self.deactivate_after_find).take();
        if let Some(user) = pending {
            self.deactivate(user);
        }
        let barrier = {
            let mut slot = locked(&self.find_barrier);
            match slot.as_mut() {
                Some((barrier, remaining)) if *remaining > 0 => {
                    *remaining -= 1;
                    Some(Arc::clone(barrier))
                }
                _ => None,
            }
        };
        if let Some(barrier) = barrier {
            barrier.wait().await;
        }
        Ok(found)
    }

    async fn insert(&self, token: NewToken, guard: Guard) -> Result<bool, StoreError> {
        let _serial = self.serialize(token.user_id, Some(token.family_id)).await;
        let mut state = self.lock();
        // Under the write lock, as the SQL store reads the `deactivated_at` its lock returned,
        // and then the credential.
        if state.deactivated.contains(&token.user_id) {
            return Ok(false);
        }
        if let Guard::Credential(expected) = &guard
            && state.credentials.get(&token.user_id) != expected.as_ref()
        {
            return Ok(false);
        }
        Self::insert_row(&mut state, &token);
        drop(state);
        Ok(true)
    }

    async fn rotate(
        &self,
        presented: Uuid,
        successor: NewToken,
        now: DateTime<Utc>,
        superseded_before: DateTime<Utc>,
    ) -> Result<Rotation, StoreError> {
        let _serial = self
            .serialize(successor.user_id, Some(successor.family_id))
            .await;
        if let Err(outcome) = self.spend(presented, successor.user_id, now) {
            return Ok(outcome);
        }
        // Spent, not yet inserted, and still holding the write lock: the moment a racing
        // `revoke_user` would miss the successor if writes were serialized any less.
        let pause = locked(&self.rotation_pause).take();
        if let Some((spent, resume)) = pause {
            let _ = spent.send(());
            // A dropped pause resumes too.
            let _ = resume.await;
        }
        let superseded = self.supersede_and_insert(&successor, now, superseded_before);
        self.rotations_won.fetch_add(1, Ordering::SeqCst);
        Ok(Rotation::Rotated { superseded })
    }

    async fn extend(&self, successor: NewToken, now: DateTime<Utc>) -> Result<bool, StoreError> {
        let _serial = self
            .serialize(successor.user_id, Some(successor.family_id))
            .await;
        Ok(self.extend_now(&successor, now))
    }

    async fn revoke_family(
        &self,
        family: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, StoreError> {
        // A family belongs to one user forever, so reading it before the lock is safe.
        let owner = self
            .lock()
            .rows
            .iter()
            .find(|row| row.family_id == family)
            .map(|row| row.user_id);
        let Some(user) = owner else {
            return Ok(0);
        };
        let _serial = self.serialize(user, Some(family)).await;
        self.family_revocations.fetch_add(1, Ordering::SeqCst);
        Ok(Self::revoke_where(
            &mut self.lock(),
            |row| row.family_id == family,
            reason,
            now,
        ))
    }

    async fn revoke_user(
        &self,
        user: Uuid,
        reason: RevokedReason,
        now: DateTime<Utc>,
    ) -> Result<u64, StoreError> {
        let _serial = self.serialize(user, None).await;
        Ok(Self::revoke_where(
            &mut self.lock(),
            |row| row.user_id == user,
            reason,
            now,
        ))
    }
}
