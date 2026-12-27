//! `auth.v1.AuthService`: register, sign in, refresh, sign out, verify an address, change the
//! password, sign out everywhere, and reset a forgotten password.
//!
//! For native clients. Every session this hands out travels **in the response body**, and no
//! response here sets a cookie — the web's `/auth/*` routes do the reverse (`--web`). One path,
//! one way to carry the credential (ADR 0031), which is the fix for fishing's refresh token in
//! the body *and* the cookie.
//!
//! Every method is public — nobody signing in holds an access token yet, and `Logout` must work
//! once the access token has expired — except `ChangePassword` and `SignOutEverywhere`, which act
//! on the signed-in account and read it from `ctx.principal()?`. `tests/__name__/auth.rs` says so
//! in `PUBLIC` and `PROTECTED`.
//!
//! # The protected methods assume this issuer is the only verifier
//!
//! They take the principal's subject to be one of this service's user ids. That holds because
//! the identity layer runs exactly one verifier, this issuer's own (`Accounts::verifier`, ADR
//! 0031: one service runs one auth mode). A product that composes a second verifier — an outside
//! OIDC provider — must not route its principals here: a foreign subject that happened to parse
//! as a local user id could sign that user out everywhere. Tag local principals (or check the
//! issuer) before composing verifiers.
//!
//! # Password reset, and the web routes it is shaped for
//!
//! `RequestPasswordReset` answers the same for every address — unknown, unverified, deactivated
//! or normal — because it does the same work for each: one outbox row, and `users` is never read
//! (`SqlStore::request_reset`). The sender decides who gets mail. `ResetPassword` spends a link,
//! replaces the password, verifies the address, ends every session and starts **none**: the
//! caller signs in with the new password through `Login`, the one path from a password to a
//! session, behind its budgets. No password work runs for a dead link.
//!
//! # One method per RPC, for any transport
//!
//! The work of every RPC is a method on [`Auth`] that takes a [`Caller`] and plain strings, not a
//! `RequestContext`, and refuses with a typed [`AuthError`]: [`Auth::register`], [`Auth::login`],
//! [`Auth::refresh`], [`Auth::logout`], [`Auth::verify_email`], [`Auth::change_password`],
//! [`Auth::request_reset`] and [`Auth::complete_reset`]. Each RPC is a thin wrapper: bound the
//! raw input, extract the caller, call the method, build the response; `From<AuthError> for
//! ConnectError` gives today's exact codes and messages. The web slice's `/auth/*` forms (`--web`)
//! call the same methods with the same limiter, so a budget spent through one is spent for the
//! other, and the pages are a thin layer over them that picks its own words from the variant.

use std::fmt;
use std::net::IpAddr;

use accounts::AccessToken;
use accounts::Sessions;
use accounts::email::{CanonicalEmail, canonicalize};
use accounts::refresh::{Guard, RefreshError, RevokedReason, Session, TokenHash};
use accounts::rate_limit::Operation;
use chrono::Utc;
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use identity::IdentityContext as _;
use proto::r#gen::buffa::auth::v1::{
    ChangePasswordRequest, ChangePasswordResponse, LoginRequest, LoginResponse, LogoutRequest,
    LogoutResponse, RefreshRequest, RefreshResponse, RegisterAccountRequest,
    RegisterAccountResponse, RequestPasswordResetRequest, RequestPasswordResetResponse,
    ResetPasswordRequest, ResetPasswordResponse, SignOutEverywhereRequest,
    SignOutEverywhereResponse, VerifyEmailRequest, VerifyEmailResponse,
};
use proto::r#gen::connect::auth::v1::AuthService;
use sea_orm::DatabaseConnection;

use super::Accounts;
use super::store::{NewAccount, Registered, SqlStore};

/// The one answer every refused sign-in gets.
///
/// Unknown address, wrong password, deactivated, or — with `require_email_verification` — not yet
/// verified. One sentence for all of them, hint included, so the answer never says the password
/// was right.
pub const INVALID_CREDENTIALS: &str =
    "invalid email or password; a new account has to confirm its address before it can sign in";

/// The one answer every refused refresh gets, whatever the reason in the log.
pub const INVALID_REFRESH: &str = "the session has ended; sign in again";

/// The one answer a bad verification link gets, and a good link with the wrong password: the
/// answer does not say which, so it never confirms a link to someone guessing at its password.
pub const INVALID_LINK: &str =
    "the link is invalid, used or expired, or the password is not the one it was registered with";

/// The one answer a refused password change gets: a wrong current password, a deactivated
/// account, or a concurrent change or reset that got there first.
///
/// `permission_denied`, not `unauthenticated`: the caller's access token is fine, and a client
/// that read `unauthenticated` as "my session ended" would sign out the user who mistyped.
pub const WRONG_PASSWORD: &str = "the current password is not correct";

/// The answer for an account with no password identity. Its own code (`failed_precondition`):
/// it is the caller's own account, so it reveals nothing, and no password work runs for it.
pub const NO_PASSWORD: &str = "this account has no password; use password reset to set one";

/// The one answer every refused reset gets, whatever the reason.
///
/// An unknown, used, expired or wrong-purpose link, an account whose address changed or that was
/// deactivated since, or a concurrent reset or change that got there first. A link is a 256-bit
/// secret, so "this one is dead" tells its holder nothing anyone else could learn.
pub const INVALID_RESET_LINK: &str = "the link is invalid, used or expired; request a new one";

/// The answer to a request over a budget, whichever budget it was.
pub const TOO_MANY_REQUESTS: &str = "too many requests; try again later";

/// The answer to registering a taken address with `require_email_verification = false`.
pub const ALREADY_REGISTERED: &str = "that address already has an account";

/// Who is calling, as every transport sees it.
///
/// The client address the budgets key on, resolved from the socket peer and the trusted
/// `X-Forwarded-For` suffix (`[auth.rate_limit] trusted_proxy_hops`). The RPCs build it from a
/// `RequestContext` ([`Auth::caller`] does it from the parts); the web slice's routes build it
/// from theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caller {
    pub ip: IpAddr,
}

/// Why a core method refused, for any transport.
///
/// The RPCs answer with `ConnectError::from` (the codes and messages below, which are the wire
/// contract's); the web pages choose their own words from the variant. Nothing here carries an
/// account's state beyond what the RPC already answers: a [`Refusal`] and the `&'static str`s are
/// the constants above, and the `String`s describe the caller's own input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// `invalid_argument`: the input, before any account is read.
    Invalid(InvalidInput),
    /// `unauthenticated`: which of the four sentences, as a [`Refusal`].
    Unauthenticated(Refusal),
    /// `permission_denied`: [`WRONG_PASSWORD`].
    PermissionDenied(&'static str),
    /// `failed_precondition`: [`NO_PASSWORD`].
    FailedPrecondition(&'static str),
    /// `already_exists` ([`ALREADY_REGISTERED`]): registration with verification off.
    AlreadyExists,
    /// `resource_exhausted` ([`TOO_MANY_REQUESTS`]).
    Limited,
    /// `internal`, with nothing in it: the cause is already logged.
    Internal,
}

/// Which `unauthenticated` answer a refusal is: one sentence each, whatever the reason in the log.
///
/// A variant rather than the message, so a transport with its own words (the web pages'
/// translations) matches on it exhaustively instead of comparing strings, and a refusal added
/// later is a compile error there rather than a default branch (review of 3a, INFO-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// [`INVALID_CREDENTIALS`]: a sign-in, or a registration whose session the write refused.
    Credentials,
    /// [`INVALID_LINK`]: a verification link, or its password.
    Link,
    /// [`INVALID_REFRESH`]: a refresh token.
    Refresh,
    /// [`INVALID_RESET_LINK`]: a reset link.
    ResetLink,
}

impl Refusal {
    /// The RPC's message for this refusal.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Credentials => INVALID_CREDENTIALS,
            Self::Link => INVALID_LINK,
            Self::Refresh => INVALID_REFRESH,
            Self::ResetLink => INVALID_RESET_LINK,
        }
    }
}

/// What was wrong with the input. Each displays as today's `invalid_argument` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidInput {
    /// An address, password or display name past its byte bound.
    TooLong,
    /// Not an address: `canonicalize`'s reason.
    Address(String),
    /// A new password the policy refuses: `check_policy`'s reason.
    Policy(String),
    /// A display name past `MAX_NAME` characters.
    NameTooLong,
    /// A verification link's token past its byte bound.
    VerificationTokenTooLong,
    /// A reset link's token past its byte bound.
    ResetTokenTooLong,
    /// A missing, short or malformed trusted `X-Forwarded-For` suffix: `client_ip`'s reason.
    ForwardedFor(String),
}

impl fmt::Display for InvalidInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => f.write_str("authentication input is too long"),
            Self::Address(reason) | Self::Policy(reason) | Self::ForwardedFor(reason) => {
                f.write_str(reason)
            }
            Self::NameTooLong => {
                write!(f, "the display name must be at most {MAX_NAME} characters")
            }
            Self::VerificationTokenTooLong => f.write_str("verification token is too long"),
            Self::ResetTokenTooLong => f.write_str("reset token is too long"),
        }
    }
}

impl From<AuthError> for ConnectError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Invalid(input) => Self::invalid_argument(input.to_string()),
            AuthError::Unauthenticated(refusal) => Self::unauthenticated(refusal.message()),
            AuthError::PermissionDenied(message) => Self::permission_denied(message),
            AuthError::FailedPrecondition(message) => Self::failed_precondition(message),
            AuthError::AlreadyExists => Self::already_exists(ALREADY_REGISTERED),
            AuthError::Limited => Self::resource_exhausted(TOO_MANY_REQUESTS),
            AuthError::Internal => Self::internal("internal error"),
        }
    }
}

/// What a registration produced.
#[derive(Debug)]
pub enum Registration {
    /// `require_email_verification`: the same outcome for a new, taken or replaced address; the
    /// mailbox says which.
    VerificationRequired,
    /// Verification off and a new address: the first session, and its access token.
    Session(Session, AccessToken),
}

/// The longest display name accepted, in characters.
const MAX_NAME: usize = 100;

/// Verification and reset links carry a 43-byte base64url token; bound malformed input before
/// any admission, hashing, database or password work.
const MAX_ONE_TIME_TOKEN_BYTES: usize = 64;

/// The service.
pub struct Auth {
    accounts: Accounts,
    sessions: Sessions<SqlStore>,
}

impl Auth {
    /// Over the service's pool and issuer.
    #[must_use]
    pub fn new(db: DatabaseConnection, accounts: Accounts) -> Self {
        let lifetimes = accounts.settings().lifetimes();
        // Required at every refresh as well as at sign-in, so turning the setting on also ends
        // the unverified sessions started while it was off (security review #110 F4).
        let sessions = Sessions::new(SqlStore::new(db), lifetimes)
            .require_verified_email(accounts.settings().require_email_verification);
        Self { accounts, sessions }
    }

    const fn store(&self) -> &SqlStore {
        self.sessions.store()
    }

    /// The caller, from a socket peer and the `X-Forwarded-For` header lines: what any transport
    /// has. Malformed trusted input is `invalid_argument`, never the proxy's shared bucket.
    ///
    /// # Errors
    ///
    /// [`InvalidInput::ForwardedFor`] for a missing, short or malformed trusted forwarded suffix.
    pub fn caller<'a>(
        &self,
        peer: IpAddr,
        forwarded: impl DoubleEndedIterator<Item = &'a [u8]>,
    ) -> Result<Caller, AuthError> {
        accounts::rate_limit::client_ip(
            peer,
            forwarded,
            self.accounts.settings().rate_limit.trusted_proxy_hops,
        )
        .map(|ip| Caller { ip })
        .map_err(|error| AuthError::Invalid(InvalidInput::ForwardedFor(error.to_string())))
    }

    /// [`Self::caller`] for an RPC.
    fn caller_of(&self, ctx: &RequestContext) -> Result<Caller, ConnectError> {
        let peer = ctx.extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|peer| peer.0.ip())
            .ok_or_else(|| ConnectError::internal("missing socket peer"))?;
        Ok(self.caller(
            peer,
            ctx.headers().get_all("x-forwarded-for").iter().map(axum::http::HeaderValue::as_bytes),
        )?)
    }

    /// Spend `caller`'s network admission for `operation`, or answer 429.
    fn admit(&self, caller: &Caller, operation: Operation) -> Result<(), AuthError> {
        if self.accounts.limiter().check_ip(operation, caller.ip) {
            Ok(())
        } else {
            Err(AuthError::Limited)
        }
    }

    /// `RegisterAccount`'s work, for any transport: an account for `email`, and with
    /// verification off, its first session.
    ///
    /// In order: the sizes; the network budget; canonicalisation; the address budget; the
    /// password policy; the display name; argon2, **before** the database is asked whether the
    /// address is taken; one write.
    ///
    /// # Errors
    ///
    /// [`AuthError::Invalid`] (sizes, address, policy, name), [`AuthError::Limited`],
    /// [`AuthError::AlreadyExists`] (verification off only), [`AuthError::Unauthenticated`]
    /// ([`INVALID_CREDENTIALS`], a session refused at the write), [`AuthError::Internal`].
    pub async fn register(
        &self,
        caller: &Caller,
        email: &str,
        password: &str,
        display_name: &str,
    ) -> Result<Registration, AuthError> {
        input_sizes(email, password, display_name)?;
        self.admit(caller, Operation::Register)?;
        let email = canonicalize(email)
            .map_err(|error| AuthError::Invalid(InvalidInput::Address(error.to_string())))?;
        self.admit_email(Operation::Register, &email)?;
        accounts::password::check_policy(password)
            .map_err(|error| AuthError::Invalid(InvalidInput::Policy(error.to_string())))?;
        let display_name = display_name.trim();
        if display_name.chars().count() > MAX_NAME {
            return Err(AuthError::Invalid(InvalidInput::NameTooLong));
        }

        // Hashed before the database is asked whether the address is taken, so a taken address
        // costs what a new one does.
        let credential = accounts::password::hash(password.to_owned())
            .await
            .map_err(|error| internal("hashing a password", &error))?;
        let require = self.accounts.settings().require_email_verification;
        // The verification mail is queued with the account and holds no token: the sender mints
        // it when it sends (security review #110 F1). With verification required, an address
        // whose account nobody has verified yet is re-registered, not refused (#110 F2).
        let registered = self
            .store()
            .register(
                &NewAccount {
                    email: &email,
                    display_name,
                    credential: &credential,
                },
                require,
                self.accounts.limiter(),
                Utc::now(),
            )
            .await
            .map_err(|error| internal("registering an account", &error))?;

        if require {
            // The same answer for a new address, a taken one and a replaced one; the mailbox
            // says which.
            return Ok(Registration::VerificationRequired);
        }
        // `require_email_verification = false`: a new address gets a session at once, so a taken
        // one cannot get the same answer. ADR 0031 states the enumeration this brings back.
        match registered {
            Registered::New(user) => {
                // Guarded on the credential this registration just wrote, like every session a
                // password starts: nothing else can have changed it yet, and the rule then has
                // no exception to remember (security review of #125, INFO-11).
                let (session, access) = self
                    .start(user, Guard::Credential(Some(credential)), Refusal::Credentials)
                    .await?;
                Ok(Registration::Session(session, access))
            }
            // `register` replaces only when asked to, which it was not; answered as taken all
            // the same, so no path here can hand a session to a second registrant.
            Registered::Taken | Registered::Replaced(_) | Registered::Suppressed => Err(AuthError::AlreadyExists),
        }
    }

    /// `Login`'s work, for any transport: a session for `email` and `password`, and its access
    /// token.
    ///
    /// In order: the sizes; the network budget; canonicalisation; the login failure pair; one
    /// lookup; argon2, against a dummy hash when there is no account; every other condition
    /// after the hash; the guarded write; the access token; the failure pair released.
    ///
    /// # Errors
    ///
    /// [`AuthError::Invalid`] (sizes, address), [`AuthError::Limited`],
    /// [`AuthError::Unauthenticated`] ([`INVALID_CREDENTIALS`], every refusal),
    /// [`AuthError::Internal`].
    pub async fn login(
        &self,
        caller: &Caller,
        email: &str,
        password: &str,
    ) -> Result<(Session, AccessToken), AuthError> {
        input_sizes(email, password, "")?;
        self.admit(caller, Operation::Login)?;
        let ip = caller.ip;
        let email = canonicalize(email)
            .map_err(|error| AuthError::Invalid(InvalidInput::Address(error.to_string())))?;
        let attempt = self.accounts.limiter().begin_login(&email, ip)
            .ok_or(AuthError::Limited)?;
        let found = self
            .store()
            .password_login(&email)
            .await
            .map_err(|error| internal("looking up an account", &error))?;

        // Verified even when there is no account: against a dummy hash with the real parameters,
        // so a miss costs what a wrong password costs.
        let matches = accounts::password::verify(
            password.to_owned(),
            found.as_ref().map(|row| row.credential.clone()),
        )
        .await
        .map_err(|error| internal("verifying a password", &error))?;

        // Every condition checked after the hash, and every refusal the same sentence.
        let require = self.accounts.settings().require_email_verification;
        let Some(account) = found.filter(|row| {
            matches && !row.deactivated && (row.verified || !require)
        }) else {
            tracing::info!("sign-in refused");
            return Err(AuthError::Unauthenticated(Refusal::Credentials));
        };

        // Inserted only if the credential is still the one just checked: a password change that
        // committed while argon2 ran revoked every session, and the old password must not start
        // one after that.
        let (session, access) = self
            .start(
                account.user_id,
                Guard::Credential(Some(account.credential)),
                Refusal::Credentials,
            )
            .await?;
        attempt.session_issued();
        if let Err(error) = self.store().touch_password(account.user_id, Utc::now()).await {
            // Bookkeeping, not the sign-in: the session exists, so it is not undone for this.
            tracing::warn!(%error, "could not record the sign-in time");
        }
        Ok((session, access))
    }

    /// `Refresh`'s work, for any transport: rotate `refresh_token`'s family, and mint for the
    /// successor. The network budget is spent once, first.
    ///
    /// # Errors
    ///
    /// [`AuthError::Limited`], [`AuthError::Unauthenticated`] ([`INVALID_REFRESH`], whatever the
    /// reason in the log), [`AuthError::Internal`].
    pub async fn refresh(
        &self,
        caller: &Caller,
        refresh_token: &str,
    ) -> Result<(Session, AccessToken), AuthError> {
        self.admit(caller, Operation::Refresh)?;
        let session = match self.sessions.refresh(refresh_token).await {
            Ok(session) => session,
            Err(RefreshError::Refused(why)) => {
                tracing::info!(reason = why.reason(), "refresh refused");
                return Err(AuthError::Unauthenticated(Refusal::Refresh));
            }
            Err(RefreshError::Store(error)) => return Err(internal("refreshing", &error)),
        };
        let access = self.mint(&session)?;
        Ok((session, access))
    }

    /// `Logout`'s work, for any transport: revoke `refresh_token`'s family. No budget, as the
    /// RPC has none.
    ///
    /// # Errors
    ///
    /// [`AuthError::Internal`] for a store error, never for an unknown or spent token.
    pub async fn logout(&self, refresh_token: &str) -> Result<(), AuthError> {
        // An unknown or spent token is not an error: there is nothing to authenticate a sign-out
        // against but the token. A store error IS one — "signed out" while the token still works
        // is the one answer that is never safe.
        self.sessions
            .logout(refresh_token)
            .await
            .map_err(|error| internal("signing out", &error))?;
        Ok(())
    }

    /// `VerifyEmail`'s work, for any transport: spend `token`'s link if `password` is the one it
    /// was registered with, and start the first session.
    ///
    /// # Errors
    ///
    /// [`AuthError::Invalid`] (sizes), [`AuthError::Limited`], [`AuthError::Unauthenticated`]
    /// ([`INVALID_LINK`], a bad link and a wrong password alike), [`AuthError::Internal`].
    pub async fn verify_email(
        &self,
        caller: &Caller,
        token: &str,
        password: &str,
    ) -> Result<(Session, AccessToken), AuthError> {
        if token.len() > MAX_ONE_TIME_TOKEN_BYTES {
            return Err(AuthError::Invalid(InvalidInput::VerificationTokenTooLong));
        }
        input_sizes("", password, "")?;
        self.admit(caller, Operation::VerifyEmail)?;
        let hash = TokenHash::of(token);
        let pending = self
            .store()
            .pending_verification(hash, Utc::now())
            .await
            .map_err(|error| internal("looking up a verification link", &error))?;
        // The email budget requires a live 256-bit link; its 429 reveals nothing without that link.
        if let Some(pending) = &pending {
            self.admit_email(Operation::VerifyEmail, &pending.email)?;
        }

        // The link proves the mailbox; the password proves the person who registered it
        // (security review #110 F2). Without this, a stranger who registered the owner's address
        // with a password of their own had it verified by the owner's first click on the genuine
        // mail, and signed in to a verified account the owner went on to use. Checked before
        // anything is spent, so a mistyped password leaves the link usable, and checked against
        // the dummy hash for a bad link, so a bad link costs what a wrong password does.
        let credential = pending.as_ref().and_then(|row| row.credential.clone());
        let matches = accounts::password::verify(password.to_owned(), credential.clone())
            .await
            .map_err(|error| internal("verifying a password", &error))?;
        let accepted = pending
            .as_ref()
            .is_some_and(|row| row.credential.is_none() || matches);
        if !accepted {
            tracing::info!("verification refused");
            return Err(AuthError::Unauthenticated(Refusal::Link));
        }

        // Spent only if the credential is still the one just checked: a re-registration that
        // replaced it in between makes this refuse.
        let verified = self
            .store()
            .verify_email(hash, Utc::now(), credential.as_deref())
            .await
            .map_err(|error| internal("verifying an address", &error))?;
        let Some(user) = verified else {
            tracing::info!("verification refused at the write");
            return Err(AuthError::Unauthenticated(Refusal::Link));
        };
        // Following the link starts the first session (ADR 0031) — in a transaction of its own,
        // so it re-checks the credential the write above required, as a sign-in does.
        self.start(user, Guard::Credential(credential), Refusal::Link)
            .await
    }

    /// `ChangePassword`'s work, for any transport: replace signed-in `user`'s password, end every
    /// family, and start a fresh one in the same transaction.
    ///
    /// The access token is minted **before** the write (security review of #125, INFO-7), so it
    /// comes back with the session; a transport that does not want it drops it.
    ///
    /// # Errors
    ///
    /// [`AuthError::Invalid`] (sizes, policy), [`AuthError::Limited`],
    /// [`AuthError::PermissionDenied`] ([`WRONG_PASSWORD`]), [`AuthError::FailedPrecondition`]
    /// ([`NO_PASSWORD`]), [`AuthError::Internal`].
    pub async fn change_password(
        &self,
        caller: &Caller,
        user: uuid::Uuid,
        current_password: &str,
        new_password: &str,
    ) -> Result<(Session, AccessToken), AuthError> {
        input_sizes("", current_password, "")?;
        input_sizes("", new_password, "")?;
        // Admission before the policy, as registration orders them: a request that fails the
        // policy still spent its network's budget, and no argon2 runs for either.
        self.admit(caller, Operation::ChangePassword)?;
        let ip = caller.ip;
        accounts::password::check_policy(new_password)
            .map_err(|error| AuthError::Invalid(InvalidInput::Policy(error.to_string())))?;

        let Some(owner) = self
            .store()
            .password_for(user)
            .await
            .map_err(|error| internal("looking up an account", &error))?
        else {
            // A valid access token for a user that no longer exists.
            tracing::info!("password change refused: no such user");
            return Err(AuthError::PermissionDenied(WRONG_PASSWORD));
        };
        if self.accounts.settings().require_email_verification && !owner.verified {
            // #110 F4's rule — with verification required, an unverified account gets no
            // session by any path — holds for the fresh family a change returns too (security
            // review of #125, MEDIUM-1). The uniform answer, before any budget or argon2: it is
            // the caller's own account. The store re-checks under the lock.
            tracing::info!("password change refused: the address is unverified");
            return Err(AuthError::PermissionDenied(WRONG_PASSWORD));
        }
        let Some(credential) = owner.credential else {
            // Nothing to verify, so no password work and no budget: it is the caller's own
            // account, and the answer tells them nothing they do not know.
            return Err(AuthError::FailedPrecondition(NO_PASSWORD));
        };
        // The login failure pair, keyed by the account's own address: an access token buys no
        // guesses a sign-in form would not have. Only a change that happened releases it.
        let attempt = self
            .accounts
            .limiter()
            .begin_login(&owner.email, ip)
            .ok_or(AuthError::Limited)?;
        let matches =
            accounts::password::verify(current_password.to_owned(), Some(credential.clone()))
                .await
                .map_err(|error| internal("verifying a password", &error))?;
        if !matches || owner.deactivated {
            tracing::info!("password change refused");
            return Err(AuthError::PermissionDenied(WRONG_PASSWORD));
        }

        let new_credential = accounts::password::hash(new_password.to_owned())
            .await
            .map_err(|error| internal("hashing a password", &error))?;
        // Every family goes, this device's included, and this one takes its place in the same
        // transaction: keeping the old family would keep any stolen copy of its refresh token.
        let (fresh, session) = self.sessions.mint(user);
        // Signed before the change commits, so a signing failure fails the request with nothing
        // changed, rather than committing a change whose only new session never reaches the
        // caller (security review of #125, INFO-7). The access token of a change that is then
        // refused is dropped unseen.
        let access = self.mint(&session)?;
        let changed = self
            .store()
            .change_password(
                user,
                &credential,
                &new_credential,
                &fresh,
                Utc::now(),
                self.accounts.settings().require_email_verification,
            )
            .await
            .map_err(|error| internal("changing a password", &error))?;
        if !changed {
            // Deactivated or unverified meanwhile, or a concurrent change got there first: the
            // password just verified is no longer the account's.
            tracing::info!("password change refused at the write");
            return Err(AuthError::PermissionDenied(WRONG_PASSWORD));
        }
        attempt.session_issued();
        Ok((session, access))
    }

    /// `RequestPasswordReset`'s work, for any transport: queue a reset request for `email`.
    ///
    /// In order: the raw size; the network budget; canonicalisation; the address budget (on the
    /// address as typed, so a 429 is the same for every account state); one outbox row. Nothing
    /// here reads `users`, so the work — and so the time — is the same for an unknown,
    /// unverified, deactivated or normal address. The sender decides who gets mail.
    ///
    /// # Errors
    ///
    /// [`AuthError::Invalid`] (too long, not an address), [`AuthError::Limited`],
    /// [`AuthError::Internal`].
    pub async fn request_reset(&self, caller: &Caller, email: &str) -> Result<(), AuthError> {
        if email.len() > accounts::email::MAX_RAW_BYTES {
            return Err(AuthError::Invalid(InvalidInput::TooLong));
        }
        self.admit(caller, Operation::ResetRequest)?;
        let email = canonicalize(email)
            .map_err(|error| AuthError::Invalid(InvalidInput::Address(error.to_string())))?;
        self.admit_email(Operation::ResetRequest, &email)?;
        self.store()
            .request_reset(&email)
            .await
            .map_err(|error| internal("queueing a reset request", &error))
    }

    /// `ResetPassword`'s work, for any transport: replace the password of the account `token`'s
    /// link belongs to with `new_password`. Starts no session.
    ///
    /// Cheap checks first and argon2 last: the sizes, the password policy (which says nothing
    /// about the link), the network budget, the link (read only), the address budget, and only
    /// for a live link the hash and the write. A dead link costs no password work, so the
    /// endpoint cannot be used to buy argon2 time without one.
    ///
    /// # Errors
    ///
    /// [`AuthError::Invalid`] (sizes, policy), [`AuthError::Limited`],
    /// [`AuthError::Unauthenticated`] ([`INVALID_RESET_LINK`]), [`AuthError::Internal`].
    pub async fn complete_reset(
        &self,
        caller: &Caller,
        token: &str,
        new_password: &str,
    ) -> Result<(), AuthError> {
        if token.len() > MAX_ONE_TIME_TOKEN_BYTES {
            return Err(AuthError::Invalid(InvalidInput::ResetTokenTooLong));
        }
        input_sizes("", new_password, "")?;
        accounts::password::check_policy(new_password)
            .map_err(|error| AuthError::Invalid(InvalidInput::Policy(error.to_string())))?;
        self.admit(caller, Operation::ResetPassword)?;
        let hash = TokenHash::of(token);
        let Some(pending) = self
            .store()
            .pending_reset(hash, Utc::now())
            .await
            .map_err(|error| internal("looking up a reset link", &error))?
        else {
            tracing::info!("reset refused");
            return Err(AuthError::Unauthenticated(Refusal::ResetLink));
        };
        // Reachable only with a live 256-bit link, so its 429 tells the caller nothing.
        self.admit_email(Operation::ResetPassword, &pending.email)?;
        let credential = accounts::password::hash(new_password.to_owned())
            .await
            .map_err(|error| internal("hashing a password", &error))?;
        let reset = self
            .store()
            .reset_password(hash, &credential, Utc::now())
            .await
            .map_err(|error| internal("resetting a password", &error))?;
        if reset.is_none() {
            // Used, deactivated or re-addressed meanwhile, or a concurrent reset or change won.
            tracing::info!("reset refused at the write");
            return Err(AuthError::Unauthenticated(Refusal::ResetLink));
        }
        Ok(())
    }

    fn admit_email(&self, operation: Operation, email: &CanonicalEmail) -> Result<(), AuthError> {
        if self.accounts.limiter().check_email(operation, email) {
            Ok(())
        } else {
            Err(AuthError::Limited)
        }
    }

    /// The access token for a session.
    ///
    /// # Errors
    ///
    /// [`AuthError::Internal`] if signing fails; the cause is logged.
    pub fn mint(&self, session: &Session) -> Result<AccessToken, AuthError> {
        self.accounts
            .issuer()
            .mint(&session.user_id.to_string(), Utc::now())
            .map_err(|error| internal("minting an access token", &error))
    }

    /// Start a session for `user` and mint its access token, or answer `refused`
    /// (unauthenticated) if the store refused it: the user was deactivated after the caller read
    /// them active (security review #110 F3), or `guard`'s credential was replaced after the
    /// caller checked the password against it.
    async fn start(
        &self,
        user: uuid::Uuid,
        guard: Guard,
        refused: Refusal,
    ) -> Result<(Session, AccessToken), AuthError> {
        let session = match self.sessions.start(user, guard).await {
            Ok(session) => session,
            Err(RefreshError::Refused(why)) => {
                tracing::info!(reason = why.reason(), "session refused at the write");
                return Err(AuthError::Unauthenticated(refused));
            }
            Err(RefreshError::Store(error)) => return Err(internal("starting a session", &error)),
        };
        let access = self.mint(&session)?;
        Ok((session, access))
    }
}

/// The signed-in user: the access token's subject, which this issuer mints as the user's id.
/// Sound only while this issuer is the identity layer's only verifier (see the module docs).
fn signed_in_user(ctx: &RequestContext) -> Result<uuid::Uuid, ConnectError> {
    let principal = ctx.principal()?;
    uuid::Uuid::parse_str(&principal.subject).map_err(|error| {
        // Only a token this service signed reaches here, and it signs user ids: a key used
        // for something else, not a caller's mistake.
        ConnectError::from(internal("reading the principal's user id", &error))
    })
}

/// Log the cause, answer `internal` with nothing in it.
fn internal(what: &str, error: &dyn std::fmt::Display) -> AuthError {
    tracing::error!(%error, "{what} failed");
    AuthError::Internal
}

// Byte checks precede request cloning, trimming, normalization, character scans and hashing.
const fn input_sizes(email: &str, password: &str, name: &str) -> Result<(), AuthError> {
    if email.len() > accounts::email::MAX_RAW_BYTES
        || password.len() > accounts::password::MAX_BYTES
        || name.len() > MAX_NAME * 4
    {
        return Err(AuthError::Invalid(InvalidInput::TooLong));
    }
    Ok(())
}

/// A session as a response body carries it: `(access_token, expires_in, refresh_token)`.
fn tokens(session: &Session, access: AccessToken) -> (String, i64, String) {
    (
        access.token,
        access.expires_in,
        session.refresh_token.as_str().to_owned(),
    )
}

// Each RPC: the raw bounds first (as before, so a request with an oversized field and a bad
// forwarded chain still gets the size answer), then the caller, then the method that does the
// work. The method repeats the bounds, so it holds for a transport that has none of its own.
impl AuthService for Auth {
    #[tracing::instrument(name = "auth.register_account", skip_all)]
    async fn register_account(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, RegisterAccountRequest>,
    ) -> ServiceResult<RegisterAccountResponse> {
        input_sizes(request.email, request.password, request.display_name)?;
        let caller = self.caller_of(&ctx)?;
        match self
            .register(&caller, request.email, request.password, request.display_name)
            .await?
        {
            Registration::VerificationRequired => Response::ok(RegisterAccountResponse {
                verification_required: true,
                ..Default::default()
            }),
            Registration::Session(session, access) => {
                let (access_token, expires_in, refresh_token) = tokens(&session, access);
                Response::ok(RegisterAccountResponse {
                    verification_required: false,
                    access_token,
                    expires_in,
                    refresh_token,
                    ..Default::default()
                })
            }
        }
    }

    #[tracing::instrument(name = "auth.login", skip_all)]
    async fn login(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, LoginRequest>,
    ) -> ServiceResult<LoginResponse> {
        input_sizes(request.email, request.password, "")?;
        let caller = self.caller_of(&ctx)?;
        // `Auth::login`, the inherent method: inherent methods win over the trait's.
        let (session, access) = self.login(&caller, request.email, request.password).await?;
        let (access_token, expires_in, refresh_token) = tokens(&session, access);
        Response::ok(LoginResponse {
            access_token,
            expires_in,
            refresh_token,
            ..Default::default()
        })
    }

    #[tracing::instrument(name = "auth.refresh", skip_all)]
    async fn refresh(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, RefreshRequest>,
    ) -> ServiceResult<RefreshResponse> {
        let caller = self.caller_of(&ctx)?;
        let request = request.to_owned_message();
        let (session, access) = self.refresh(&caller, &request.refresh_token).await?;
        let (access_token, expires_in, refresh_token) = tokens(&session, access);
        Response::ok(RefreshResponse {
            access_token,
            expires_in,
            refresh_token,
            ..Default::default()
        })
    }

    #[tracing::instrument(name = "auth.logout", skip_all)]
    async fn logout(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, LogoutRequest>,
    ) -> ServiceResult<LogoutResponse> {
        let request = request.to_owned_message();
        self.logout(&request.refresh_token).await?;
        Response::ok(LogoutResponse::default())
    }

    #[tracing::instrument(name = "auth.verify_email", skip_all)]
    async fn verify_email(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, VerifyEmailRequest>,
    ) -> ServiceResult<VerifyEmailResponse> {
        if request.token.len() > MAX_ONE_TIME_TOKEN_BYTES {
            return Err(AuthError::Invalid(InvalidInput::VerificationTokenTooLong).into());
        }
        input_sizes("", request.password, "")?;
        let caller = self.caller_of(&ctx)?;
        let (session, access) = self.verify_email(&caller, request.token, request.password).await?;
        let (access_token, expires_in, refresh_token) = tokens(&session, access);
        Response::ok(VerifyEmailResponse {
            access_token,
            expires_in,
            refresh_token,
            ..Default::default()
        })
    }

    #[tracing::instrument(name = "auth.change_password", skip_all)]
    async fn change_password(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, ChangePasswordRequest>,
    ) -> ServiceResult<ChangePasswordResponse> {
        // Who, before anything else: a protected method answers an anonymous caller
        // `unauthenticated`, whatever else is wrong with the request (`tests/__name__/auth.rs`).
        let user = signed_in_user(&ctx)?;
        input_sizes("", request.current_password, "")?;
        input_sizes("", request.new_password, "")?;
        let caller = self.caller_of(&ctx)?;
        let (session, access) = self
            .change_password(&caller, user, request.current_password, request.new_password)
            .await?;
        let (access_token, expires_in, refresh_token) = tokens(&session, access);
        Response::ok(ChangePasswordResponse {
            access_token,
            expires_in,
            refresh_token,
            ..Default::default()
        })
    }

    #[tracing::instrument(name = "auth.sign_out_everywhere", skip_all)]
    async fn sign_out_everywhere(
        &self,
        ctx: RequestContext,
        _request: ServiceRequest<'_, SignOutEverywhereRequest>,
    ) -> ServiceResult<SignOutEverywhereResponse> {
        let user = signed_in_user(&ctx)?;
        // Every family, the caller's included: "everywhere but here" is sign out everywhere and
        // then sign in. No budget: it costs one UPDATE, no password work, and can only hurt the
        // caller's own account. A store error is `internal`, never success — "signed out
        // everywhere" while a session still works is the one answer that is never safe.
        self.sessions
            .revoke_all(user, RevokedReason::SignoutAll)
            .await
            .map_err(|error| internal("signing out everywhere", &error))?;
        Response::ok(SignOutEverywhereResponse::default())
    }

    #[tracing::instrument(name = "auth.request_password_reset", skip_all)]
    async fn request_password_reset(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, RequestPasswordResetRequest>,
    ) -> ServiceResult<RequestPasswordResetResponse> {
        // The raw size before anything else, as every handler bounds its input first.
        if request.email.len() > accounts::email::MAX_RAW_BYTES {
            return Err(AuthError::Invalid(InvalidInput::TooLong).into());
        }
        let caller = self.caller_of(&ctx)?;
        self.request_reset(&caller, request.email).await?;
        // One answer for every address; nothing in it says whether an account exists.
        Response::ok(RequestPasswordResetResponse::default())
    }

    #[tracing::instrument(name = "auth.reset_password", skip_all)]
    async fn reset_password(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, ResetPasswordRequest>,
    ) -> ServiceResult<ResetPasswordResponse> {
        if request.token.len() > MAX_ONE_TIME_TOKEN_BYTES {
            return Err(AuthError::Invalid(InvalidInput::ResetTokenTooLong).into());
        }
        let caller = self.caller_of(&ctx)?;
        self.complete_reset(&caller, request.token, request.new_password).await?;
        // No session (ADR 0031): sign in with the new password.
        Response::ok(ResetPasswordResponse::default())
    }
}
