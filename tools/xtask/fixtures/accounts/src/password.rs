//! Passwords: argon2id, the policy, and the dummy-hash path.
//!
//! **The parameters are checked here, not inherited.** fishing's hashing lived in a module that
//! was not in the copy ADR 0031 was written from, so its variant and cost were unverified; this
//! uses argon2id at OWASP's minimum (m = 19 MiB, t = 2, p = 1), which ADR 0031 sets as the floor.
//! A stored hash is a PHC string carrying its own parameters, so raising them later re-hashes
//! nothing and verifies everything already stored.
//!
//! **A miss costs what a hit costs.** [`verify`] given no stored hash verifies against a dummy
//! hash made with the same parameters, and then answers no: an unknown address and a wrong
//! password take the same ~argon2 time, and return the same answer, so neither the clock nor the
//! response tells an attacker which addresses have accounts.
//!
//! Hashing runs on `spawn_blocking`: tens of milliseconds of CPU on an async worker stalls every
//! other request scheduled on it.

use std::sync::{Arc, LazyLock, OnceLock};

/// How many argon2 computations may run at once: one per CPU the process may use.
pub(crate) fn permits() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

pub(crate) fn capacity() -> Arc<tokio::sync::Semaphore> {
    static CAPACITY: LazyLock<Arc<tokio::sync::Semaphore>> =
        LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(permits())));
    Arc::clone(&CAPACITY)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, PasswordError> {
    let permit = capacity()
        .acquire_owned()
        .await
        .map_err(|_| PasswordError::Task)?;
    tokio::task::spawn_blocking(move || {
        // Cancellation must not release capacity while the blocking work still runs.
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| PasswordError::Task)
}

use argon2::{
    Algorithm, Argon2, Params, PasswordHash, PasswordHasher as _, PasswordVerifier as _, Version,
};

/// The shortest password registration accepts, in characters (NIST SP 800-63B's floor).
pub const MIN_CHARS: usize = 8;
/// The longest, in characters. A bound on what argon2 is handed, not a policy.
pub const MAX_CHARS: usize = 128;
/// Raw input bound before any character scan or password work (128 four-byte characters).
pub const MAX_BYTES: usize = MAX_CHARS * 4;

/// argon2id with OWASP's minimum: 19 MiB, two passes, one lane.
fn hasher() -> Argon2<'static> {
    let params = Params::new(19 * 1024, 2, 1, None).expect("OWASP's parameters are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Why a password was refused at registration. No composition rules, on purpose (NIST SP
/// 800-63B): length is the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("the password must be at least {MIN_CHARS} characters")]
    TooShort,
    #[error("the password must be at most {MAX_CHARS} characters")]
    TooLong,
}

/// The registration policy: [`MIN_CHARS`]..=[`MAX_CHARS`] characters, counted as characters
/// rather than bytes so a passphrase in any script is held to the same length.
///
/// Not applied at sign-in. Refusing a short password before checking it tells an attacker the
/// policy for free, and locks out any account whose password predates a policy change.
///
/// # Errors
///
/// [`PolicyError`] naming which bound was missed.
pub fn check_policy(password: &str) -> Result<(), PolicyError> {
    if password.len() > MAX_BYTES {
        return Err(PolicyError::TooLong);
    }
    let chars = password.chars().count();
    if chars < MIN_CHARS {
        Err(PolicyError::TooShort)
    } else if chars > MAX_CHARS {
        Err(PolicyError::TooLong)
    } else {
        Ok(())
    }
}

/// Hashing or verifying failed for a reason that is not "wrong password".
#[derive(Debug, thiserror::Error)]
pub enum PasswordError {
    /// The **stored** hash is unusable: a corrupt row, or a scheme this build cannot verify.
    /// Never folded into a mismatch — that would hide data corruption as routine login noise.
    #[error("the stored password hash is unusable")]
    Corrupt,
    /// argon2 itself refused (an input past its limits).
    #[error("the password could not be hashed")]
    Hash,
    /// The blocking task died.
    #[error("the password task did not complete")]
    Task,
}

/// Hash `password` for storage, as a PHC string.
///
/// # Errors
///
/// [`PasswordError::Hash`] or [`PasswordError::Task`].
pub async fn hash(password: String) -> Result<String, PasswordError> {
    if password.len() > MAX_BYTES {
        return Err(PasswordError::Hash);
    }
    blocking(move || hash_now(&password)).await?
}

fn hash_now(password: &str) -> Result<String, PasswordError> {
    let salt = crate::random_bytes::<16>();
    hasher()
        .hash_password_with_salt(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|_| PasswordError::Hash)
}

/// A hash of nothing anyone knows, with this module's parameters, made once.
///
/// What [`verify`] checks against when there is no account: the cost of a verification is set
/// by the parameters in the hash, so this has to carry the real ones — a cheaper dummy would be
/// a timing oracle with extra steps.
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        // Random, so nobody's guess can match it: the function answers `false` regardless, but
        // a dummy that could verify would be one bug away from a master password.
        let unguessable = crate::b64url(&crate::random_bytes::<32>());
        hash_now(&unguessable).expect("hashing a fixed-length string succeeds")
    })
}

/// Make the dummy hash now, at startup, instead of on the first unknown-address sign-in.
///
/// Built lazily, the first miss in a process pays for a hash *and* a verification, about twice a
/// hit's time, once: a small one-shot timing difference. A service calls this before it serves.
///
/// # Errors
///
/// [`PasswordError::Task`] if the blocking task died.
pub async fn warm() -> Result<(), PasswordError> {
    blocking(|| {
        dummy_hash();
    })
    .await
}

/// Whether `password` matches `stored`, or — when there is no `stored` — the same work for an
/// answer of `false`.
///
/// # Errors
///
/// [`PasswordError::Corrupt`] for a stored hash that does not parse or names a scheme this build
/// cannot verify; [`PasswordError::Hash`] for oversized input; [`PasswordError::Task`] if the
/// blocking task died.
pub async fn verify(password: String, stored: Option<String>) -> Result<bool, PasswordError> {
    if password.len() > MAX_BYTES {
        return Err(PasswordError::Hash);
    }
    blocking(move || {
        let known = stored.is_some();
        let stored = stored.as_deref().unwrap_or_else(|| dummy_hash());
        let parsed = PasswordHash::new(stored).map_err(|_| PasswordError::Corrupt)?;
        // A PHC string may omit the output, and verifying against one answers "wrong password"
        // — a corrupt row hidden as routine login noise, which is what this error exists for.
        if parsed.hash.is_none() || parsed.salt.is_none() {
            return Err(PasswordError::Corrupt);
        }
        match hasher().verify_password(password.as_bytes(), &parsed) {
            // `known &&`: the dummy never admits anyone, even if it somehow matched.
            Ok(()) => Ok(known),
            Err(argon2::password_hash::Error::PasswordInvalid) => Ok(false),
            Err(_) => Err(PasswordError::Corrupt),
        }
    })
    .await?
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn the_policy_is_length_only_and_counts_characters() {
        assert_eq!(check_policy("short"), Err(PolicyError::TooShort));
        assert_eq!(check_policy("1234567"), Err(PolicyError::TooShort));
        assert_eq!(check_policy("12345678"), Ok(()));
        assert_eq!(check_policy("aaaaaaaa"), Ok(()), "no composition rules");
        // Eight characters, sixteen bytes: characters are what count.
        assert_eq!(check_policy("ćććććććć"), Ok(()));
        assert_eq!(check_policy(&"x".repeat(MAX_CHARS)), Ok(()));
        assert_eq!(
            check_policy(&"x".repeat(MAX_CHARS + 1)),
            Err(PolicyError::TooLong)
        );
    }

    #[tokio::test]
    async fn a_hash_is_argon2id_at_owasps_minimum_and_verifies() {
        let stored = hash("correct horse battery".to_owned())
            .await
            .expect("hashed");
        assert!(
            stored.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "the parameters are this module's: {stored}"
        );
        assert!(
            verify("correct horse battery".to_owned(), Some(stored.clone()))
                .await
                .expect("verified")
        );
        assert!(
            !verify("Correct horse battery".to_owned(), Some(stored))
                .await
                .expect("verified")
        );
    }

    #[tokio::test]
    async fn two_hashes_of_one_password_differ() {
        let a = hash("same password".to_owned()).await.expect("hashed");
        let b = hash("same password".to_owned()).await.expect("hashed");
        assert_ne!(a, b, "a fresh salt each time");
    }

    #[tokio::test]
    async fn no_stored_hash_answers_no_after_doing_the_work() {
        // Warm the dummy, as a service does at startup, so the comparison below is of two
        // verifications, not of one verification against a hash plus a verification.
        warm().await.expect("warmed");
        assert!(!verify("anything".to_owned(), None).await.expect("ran"));

        let stored = hash("the real one".to_owned()).await.expect("hashed");
        let started = Instant::now();
        assert!(!verify("wrong".to_owned(), Some(stored)).await.expect("ran"));
        let miss_with_account = started.elapsed();

        let started = Instant::now();
        assert!(!verify("wrong".to_owned(), None).await.expect("ran"));
        let miss_without_account = started.elapsed();

        // Not a timing measurement — CI machines are noisy — but the proof that the no-account
        // path does an argon2 verification at all: without the dummy it returns in
        // microseconds, against tens of milliseconds for a real one.
        assert!(
            miss_without_account * 4 > miss_with_account,
            "the no-account path took {miss_without_account:?} against {miss_with_account:?}: \
             it is not doing the work"
        );
    }

    #[tokio::test]
    async fn a_corrupt_stored_hash_is_an_error_not_a_mismatch() {
        for stored in [
            "",
            "plaintext",
            "$argon2id$v=19$m=19456,t=2,p=1$broken",
            "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ",
        ] {
            assert!(matches!(
                verify("anything".to_owned(), Some(stored.to_owned())).await,
                Err(PasswordError::Corrupt)
            ));
        }
    }

    #[tokio::test]
    async fn a_legacy_hash_with_other_parameters_still_verifies() {
        // Argon2 0.5.3's PHC test vector: neither the version bump nor the current
        // cost settings may lock out accounts hashed before.
        let stored = concat!(
            "$argon2id$v=19$m=65536,t=2,p=1$c29tZXNhbHQ$",
            "CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
        );
        assert!(
            verify("password".to_owned(), Some(stored.to_owned()))
                .await
                .expect("verified")
        );
    }
}

#[cfg(test)]
mod concurrency_tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn every_password_path_waits_for_capacity_and_cancellation_keeps_it() {
        warm().await.unwrap();
        let semaphore = capacity();
        let count = u32::try_from(
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        )
        .unwrap();
        let held = semaphore.acquire_many_owned(count).await.unwrap();
        let hashing = tokio::spawn(hash("correct horse battery".to_owned()));
        let dummy = tokio::spawn(verify("wrong password".to_owned(), None));
        let corrupt = tokio::spawn(verify(
            "wrong password".to_owned(),
            Some("corrupt".to_owned()),
        ));
        let warming = tokio::spawn(warm());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!hashing.is_finished(), "hash bypassed semaphore");
        assert!(
            !dummy.is_finished(),
            "dummy verification bypassed semaphore"
        );
        assert!(!corrupt.is_finished(), "verification bypassed semaphore");
        assert!(!warming.is_finished(), "dummy warm bypassed semaphore");
        drop(held);
        hashing.await.unwrap().unwrap();
        assert!(!dummy.await.unwrap().unwrap());
        assert!(matches!(
            corrupt.await.unwrap(),
            Err(PasswordError::Corrupt)
        ));
        warming.await.unwrap().unwrap();
        let semaphore = capacity();
        let count = u32::try_from(
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        )
        .unwrap();
        let held = semaphore
            .clone()
            .acquire_many_owned(count - 1)
            .await
            .unwrap();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(blocking(move || {
            entered.send(()).unwrap();
            wait.recv().unwrap();
        }));
        started.await.unwrap();
        task.abort();
        assert_eq!(semaphore.available_permits(), 0);
        let mut next = tokio::spawn(blocking(|| 42));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut next)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        assert_eq!(next.await.unwrap().unwrap(), 42);
        drop(held);
    }
}
