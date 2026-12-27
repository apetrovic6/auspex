//! This service as the product's own token issuer (`docs/adr/0031`).
//!
//! Written by `cargo xtask add-auth-accounts`. Before it, this service verified nobody
//! (`identity::NoIdentities`). Now it holds user accounts, signs the ES256 access tokens its
//! handlers accept, and keeps refresh families in its database. Handlers are unchanged: they call
//! `ctx.principal()?`, and the subject is the user's id.
//!
//! The logic with no entity in it is `crates/accounts`. What is here is what touches this
//! service's tables: [`store::SqlStore`] (the refresh families, the accounts, the outbox),
//! [`service::Auth`] (the `auth.v1.AuthService` RPCs), [`mail`] (the sender that drains the
//! outbox) and [`sweeper`] (the task that deletes expired tokens).

pub mod mail;
pub mod service;
pub mod store;
pub mod sweeper;

use std::sync::Arc;

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use identity::VerifyCredential;

/// What the issuer needs at every call site: the signer and the settings it was built from.
///
/// One value threaded through `App::build`, `build_router` and `register_services`, so the token
/// the RPCs mint and the verifier the identity layer runs are built from the same key — and a test
/// builds its router through the same constructor `main.rs` uses. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Accounts {
    issuer: accounts::Issuer,
    settings: Arc<accounts::AuthSettings>,
    limiter: Arc<accounts::rate_limit::Limiter>,
}

impl Accounts {
    /// The issuer for validated `[auth]` settings.
    ///
    /// # Errors
    ///
    /// `settings::Error::Invalid` naming the setting, for a key or URL `config::load` would have
    /// refused already — this is the second line of defence for a caller that built the settings
    /// some other way.
    pub fn new(settings: &accounts::AuthSettings) -> Result<Self, settings::Error> {
        settings.validate_issuer()?;
        Ok(Self {
            issuer: accounts::Issuer::from_settings(settings)?,
            settings: Arc::new(settings.clone()),
            limiter: Arc::new(accounts::rate_limit::Limiter::new(&settings.rate_limit)?),
        })
    }

    /// The verifier for this issuer's tokens: `oidc::Verifier::local` over its own public keys.
    /// No network I/O, so it never answers `Unavailable`.
    #[must_use]
    pub fn verifier(&self) -> Arc<dyn VerifyCredential> {
        self.issuer.verifier()
    }

    /// The signer.
    #[must_use]
    pub const fn issuer(&self) -> &accounts::Issuer {
        &self.issuer
    }

    /// The `[auth]` section.
    #[must_use]
    pub fn settings(&self) -> &accounts::AuthSettings {
        &self.settings
    }

    /// Shared budgets, including across cloned issuers and routers.
    #[must_use]
    pub fn limiter(&self) -> &accounts::rate_limit::Limiter {
        &self.limiter
    }

    /// The link a verification mail carries. The page behind it is the web slice's
    /// (`--web`); a native client hands the token to `VerifyEmail`.
    #[must_use]
    pub fn verification_link(&self, token: &str) -> String {
        format!(
            "{}/auth/verify-email?token={token}",
            self.settings.public_url.trim_end_matches('/')
        )
    }

    /// The link a reset mail carries. The page behind it is the web slice's (`--web`), and must
    /// send `Referrer-Policy: no-referrer` and `Cache-Control: no-store`, so the token cannot
    /// leak through a `Referer` or a cache; a native client hands the token to `ResetPassword`.
    #[must_use]
    pub fn reset_link(&self, token: &str) -> String {
        format!(
            "{}/auth/password/reset?token={token}",
            self.settings.public_url.trim_end_matches('/')
        )
    }

    /// Where a password reset starts: the link the `password_changed` notice carries. Like the
    /// verification link, the page behind it is the web slice's (`--web`); it holds no token.
    #[must_use]
    pub fn forgot_link(&self) -> String {
        format!(
            "{}/auth/password/forgot",
            self.settings.public_url.trim_end_matches('/')
        )
    }

    /// The `auth.v1.AuthService` implementation, for `startup::register_services`.
    ///
    /// A method on `self` taking the pool last, so the registration reads
    /// `accounts.service(db)` and the generators' rule for the chain — every `(db)` but the last
    /// is a `(db.clone())` — applies to it like any other feature's.
    #[must_use]
    pub fn service(self, db: sea_orm::DatabaseConnection) -> service::Auth {
        service::Auth::new(db, self)
    }

    /// `GET /.well-known/jwks.json`: the keys other services verify this issuer's tokens with.
    ///
    /// Public material only, and no `openid-configuration` beside it: that document declares an
    /// `OpenID` provider, which this is not (ADR 0031). Merged at the root, beside the probes, not
    /// under the API prefix — it is a well-known URI.
    pub fn routes(&self) -> axum::Router {
        axum::Router::new()
            .route("/.well-known/jwks.json", axum::routing::get(jwks))
            .with_state(self.issuer.clone())
    }
}

async fn jwks(State(issuer): State<accounts::Issuer>) -> impl IntoResponse {
    (
        // Short: a verifier refetches on an unknown `kid` anyway, and a rotation's first step
        // (publish the new key) should reach caches within one verifier refresh interval.
        [(header::CACHE_CONTROL, "public, max-age=300")],
        axum::Json(issuer.jwks().clone()),
    )
}
