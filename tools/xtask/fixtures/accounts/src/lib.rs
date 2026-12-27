//! The product as its own token issuer (`docs/adr/0031`).
//!
//! A consumer product cannot ask its users to run an identity provider, so the service that owns
//! the accounts issues the tokens: it stores credentials, signs the access JWTs its handlers
//! accept, and keeps the refresh state. ADR 0012 refused all of that as a *default*, and that
//! ruling stands: nothing here exists in a product until it runs the generator, the template
//! still ships `identity::NoIdentities`, and `crates/identity` gains nothing.
//!
//! This crate holds everything that has **no entity in it**: what it needs from a database is a
//! [`refresh::Store`], which the owning service implements over its own tables (ADR 0003 puts
//! entities and migrations in the service). What is here:
//!
//! - [`settings`]: the `[auth]` section, validated at load, before sockets open.
//! - [`signer`]: ES256 access tokens, the JWKS document other services verify against, and the
//!   in-process verifier — `oidc::Verifier::local`, so a token this service minted passes
//!   exactly the checks an outside provider's would, through the one `VerifyCredential`.
//! - [`password`]: argon2id at OWASP's minimum, and the dummy-hash path that makes an unknown
//!   address cost what a wrong password costs.
//! - [`refresh`]: opaque rotating refresh tokens in families, reuse detection and the grace
//!   window — fishing's rule, with its rotation made atomic and a deactivated user refused.
//! - [`mail`]: the `Mailer` seam, the development `LogMailer`, and one-time tokens.
//! - `web` (feature `web`, `--web`): the primitives the service's sign-in pages are built from —
//!   ADR 0029's session cookie and CSRF rule, the HTML renderer, `Accept-Language`, the page
//!   headers. No route: those are the service's, over the same calls its RPCs make.
//!
//! # What this crate never does
//!
//! It never puts a refresh token anywhere but where the caller asked: [`refresh::Session`] hands
//! the token back once, and the transport decides whether it travels in a body (native clients)
//! or a cookie (the web, ADR 0029). It never logs a token, a password or a key, and every
//! `Debug` that could hold one is redacted.

pub mod email;
pub mod mail;
pub mod password;
pub mod rate_limit;
pub mod refresh;
pub mod settings;
pub mod signer;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(feature = "web")]
pub mod web;

pub use refresh::{Session, Sessions, Store};
pub use settings::AuthSettings;
pub use signer::{AccessToken, Issuer};

/// Fill `bytes` from the operating system's CSPRNG, through aws-lc-rs.
///
/// Every secret this crate makes — refresh tokens, one-time tokens, salts, token ids — comes
/// from here, so there is one generator to audit and no `rand` in the graph for it.
///
/// # Panics
///
/// Panics if the system generator fails, which on the platforms this runs on means the process
/// cannot make a secret at all; answering a sign-in with a guessable token would be worse.
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
    let mut bytes = [0_u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system CSPRNG is available");
    bytes
}

/// SHA-256 of `bytes`.
pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    let mut out = [0_u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Unpadded base64url, the alphabet every token and JOSE value here is written in.
pub(crate) fn b64url(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
