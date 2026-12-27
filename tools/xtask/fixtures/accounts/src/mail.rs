//! Outbound mail: the `Mailer` seam, the development `LogMailer`, and one-time tokens.
//!
//! Handlers never talk to a mail server (ADR 0031). They insert an `outbound_email` row in the
//! same transaction as the change that causes the mail, and a sender task drains that outbox
//! through a [`Mailer`]. A mail outage then never becomes a slow or failed sign-in, the timing of
//! "forgot password" cannot reveal whether an account exists, and a crash between commit and send
//! loses nothing. The outbox table and the sender live in the service, with the other entities;
//! the seam lives here.
//!
//! **No outbox row holds a secret** (security review #110 F1). A row that sends a link names what
//! the link is for and whom it is for; the *sender* mints the [`OneTimeToken`] when it sends,
//! stores only its hash, and hands the raw token to the [`Mailer`] in the message. The raw token
//! then exists only in memory between minting and sending, and a database reader — a backup, a
//! replica, a reporting role — finds nothing in the outbox that opens a session.
//!
//! SMTP uses required TLS outside explicit development/test profiles.

use std::fmt;
use std::future::Future;

use chrono::{DateTime, Duration, Utc};

use crate::refresh::TokenHash;

mod smtp;
pub use smtp::{
    ConfiguredMailer, EmailSettings, Encryption, Password, SmtpMailer, SmtpSettings, Transport,
};

/// One message to send.
#[derive(Clone, PartialEq, Eq)]
pub struct Message {
    pub to: String,
    pub subject: String,
    /// Plain text. A verification or reset link is a credential until it is used, so `Debug`
    /// never prints this.
    pub body: String,
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("to", &self.to)
            .field("subject", &self.subject)
            .finish_non_exhaustive()
    }
}

/// Sending failed.
///
/// The sender task retries a transient failure with backoff and gives up on a permanent one
/// after the attempt that produced it; the reason is for its log, and is stored on the outbox row
/// (`last_error`), so a transport must never put the message's body in it.
///
/// A failure is **ambiguous** unless the transport marks it [`undelivered`](Self::undelivered):
/// a relay that took the message and then timed out or hung up before its final reply may still
/// deliver it. The sender treats a one-time link in an ambiguous failure as possibly delivered
/// (spent, and still counted against the account's reset-mail cap) rather than as never sent.
#[derive(Debug, thiserror::Error)]
#[error("sending mail failed: {reason}")]
pub struct MailError {
    reason: String,
    permanent: bool,
    undelivered: bool,
}

impl MailError {
    /// A failure another attempt may not repeat: a timeout, a connection error, a 4xx.
    #[must_use]
    pub fn transient(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            permanent: false,
            undelivered: false,
        }
    }

    /// A failure another attempt cannot fix: a 5xx, an address the transport refuses, a message
    /// this build cannot render. Retrying it only mints and deletes tokens.
    #[must_use]
    pub fn permanent(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            permanent: true,
            undelivered: false,
        }
    }

    /// Mark a failure the transport knows left the relay without the message: no connection, a
    /// message refused before sending, or the relay's own refusal reply (a 4xx or 5xx, which
    /// RFC 5321 says means it did not take the message). Without this mark a failure is ambiguous
    /// (see the type).
    #[must_use]
    pub const fn undelivered(mut self) -> Self {
        self.undelivered = true;
        self
    }

    /// Whether the relay may have the message despite the failure: anything not marked
    /// [`undelivered`](Self::undelivered).
    #[must_use]
    pub const fn may_have_been_delivered(&self) -> bool {
        !self.undelivered
    }

    /// Whether the sender must give up on this row after one attempt.
    #[must_use]
    pub const fn is_permanent(&self) -> bool {
        self.permanent
    }

    /// The transport's fixed description, with no relay text, body or link.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// A mail transport.
pub trait Mailer: Send + Sync {
    /// Deliver `message`, or say why not.
    fn send(&self, message: &Message) -> impl Future<Output = Result<(), MailError>> + Send;
}

/// The profiles [`LogMailer`] is allowed in: the repository's development profile and the one
/// tests load, each **set explicitly** in `APP_PROFILE`.
pub const LOG_MAILER_PROFILES: &[&str] = &["local", "test"];

/// Writes each message, link included, to the log, for development and the VM tests.
///
/// Refused unless `APP_PROFILE` is *set* to one of [`LOG_MAILER_PROFILES`]. In a deployment, a
/// verification or reset link in the log is a session for whoever reads the log, and logs are
/// often shipped to a third party.
///
/// The guard fails **closed**. `local` is also what `settings::profile()` resolves an unset or
/// empty `APP_PROFILE` to, so checking the resolved profile would wave through exactly the
/// deployment the guard exists for: one that forgot to set it. The raw variable is checked
/// instead, and a development launcher that wants the log mailer sets `APP_PROFILE=local`.
#[derive(Debug, Clone, Copy)]
pub struct LogMailer {
    _private: (),
}

impl LogMailer {
    /// A log mailer, if the process's `APP_PROFILE` is set to a profile it may run in.
    ///
    /// # Errors
    ///
    /// As [`Self::for_profile`].
    pub fn from_environment() -> Result<Self, ::settings::Error> {
        Self::for_profile(std::env::var(::settings::PROFILE_VAR).ok().as_deref())
    }

    /// A log mailer, if `profile` (the raw `APP_PROFILE`, `None` when unset) is one it may run
    /// in. Separate from the lookup so the decision is testable without setting a variable.
    ///
    /// # Errors
    ///
    /// [`settings::Error::Invalid`] naming the profile, for an unset or empty one, or for any
    /// profile not in [`LOG_MAILER_PROFILES`].
    pub fn for_profile(profile: Option<&str>) -> Result<Self, ::settings::Error> {
        match profile {
            Some(profile) if LOG_MAILER_PROFILES.contains(&profile) => Ok(Self { _private: () }),
            Some(profile) if !profile.is_empty() => Err(::settings::Error::Invalid(format!(
                "auth.email: the log mailer writes verification links to the log, and is allowed \
                 only in the {LOG_MAILER_PROFILES:?} profiles, not {profile:?} — configure a mail \
                 transport for this deployment"
            ))),
            _ => Err(::settings::Error::Invalid(format!(
                "auth.email: the log mailer writes verification links to the log, and {var} is \
                 unset — set {var} to one of {LOG_MAILER_PROFILES:?} explicitly to use it, or \
                 configure a mail transport for this deployment",
                var = ::settings::PROFILE_VAR
            ))),
        }
    }
}

impl Mailer for LogMailer {
    fn send(&self, message: &Message) -> impl Future<Output = Result<(), MailError>> + Send {
        tracing::info!(
            to = %message.to,
            subject = %message.subject,
            body = %message.body,
            "mail (log mailer: not sent)"
        );
        std::future::ready(Ok(()))
    }
}

/// What a one-time token is for: `one_time_tokens.purpose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Following the link sets `email_verified_at`. 24 hours.
    VerifyEmail,
    /// Following the link allows one password reset. `[auth] reset_token_ttl_seconds`, 30 minutes
    /// by default.
    ResetPassword,
}

impl Purpose {
    /// The column's spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VerifyEmail => "verify_email",
            Self::ResetPassword => "reset_password",
        }
    }

    /// How long a token for this purpose is valid by default: ADR 0031's lifetimes. Verification
    /// links always use this; a reset link uses `[auth] reset_token_ttl_seconds`
    /// ([`crate::settings::Lifetimes::reset`]), whose default this is.
    #[must_use]
    pub const fn lifetime(self) -> Duration {
        match self {
            Self::VerifyEmail => Duration::hours(24),
            Self::ResetPassword => Duration::minutes(30),
        }
    }
}

/// A one-time token: 32 random bytes, single use, stored as their SHA-256.
pub struct OneTimeToken {
    /// What goes in the link. Never stored.
    pub token: String,
    /// What the row is keyed by.
    pub hash: TokenHash,
    pub purpose: Purpose,
    pub expires_at: DateTime<Utc>,
}

impl OneTimeToken {
    /// A fresh token for `purpose`, valid for `lifetime` from `now`: [`Purpose::lifetime`] for a
    /// verification link, the configured reset lifetime for a reset link.
    #[must_use]
    pub fn generate(purpose: Purpose, now: DateTime<Utc>, lifetime: Duration) -> Self {
        let token = crate::b64url(&crate::random_bytes::<32>());
        Self {
            hash: TokenHash::of(&token),
            token,
            purpose,
            expires_at: now + lifetime,
        }
    }
}

impl fmt::Debug for OneTimeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OneTimeToken")
            .field("purpose", &self.purpose)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The mail a registration sends: the verification link.
#[must_use]
pub fn verify_email(to: &str, link: &str) -> Message {
    Message {
        to: to.to_owned(),
        subject: "Confirm your email address".to_owned(),
        body: format!(
            "Follow this link to confirm your address and finish signing up:\n\n{link}\n\n\
             It works once, for 24 hours. If you did not sign up, ignore this message."
        ),
    }
}

/// The mail an already-registered address gets instead, so registration can answer the same way
/// whether or not the address is taken (ADR 0031).
#[must_use]
pub fn already_registered(to: &str) -> Message {
    Message {
        to: to.to_owned(),
        subject: "Someone tried to sign up with your address".to_owned(),
        body: "Someone tried to create an account with this email address, which already has \
               one. If it was you, sign in instead. If it was not, nothing has changed and you \
               can ignore this message."
            .to_owned(),
    }
}

/// The mail a password reset request sends an account's address: the reset link.
///
/// Sent only to an address with an account that is not deactivated — the sender resolves that,
/// never the request (ADR 0031) — so it says nothing about who asked. `minutes` is the link's
/// lifetime. Only the newest delivered link works, because a delivered link spends the older
/// ones: hence "use the most recent email".
#[must_use]
pub fn reset_password(to: &str, link: &str, minutes: i64) -> Message {
    Message {
        to: to.to_owned(),
        subject: "Reset your password".to_owned(),
        body: format!(
            "Someone asked to reset the password of the account with this email address. If it \
             was you, follow this link to choose a new one:\n\n{link}\n\n\
             It works once, for {minutes} minutes. If you asked more than once, use the link in \
             the most recent email: it replaces the earlier ones. Every device signed in to the \
             account is signed out when the password is reset.\n\n\
             If you did not ask, ignore this message: your password has not changed."
        ),
    }
}

/// The notice a password change sends the account's address, queued in the transaction that
/// changed it, so it exists if and only if the change committed.
///
/// It carries no token, no address the request came from and no time: nothing in it is worth
/// anything to whoever reads the mailbox, and the only action it offers — `forgot_url`, where a
/// reset starts — needs that mailbox anyway. Whoever changed the password with a stolen session
/// is the person this is meant to be read *against*: the owner learns of it, and the link is how
/// they take the account back.
#[must_use]
pub fn password_changed(to: &str, forgot_url: &str) -> Message {
    Message {
        to: to.to_owned(),
        subject: "Your password was changed".to_owned(),
        body: format!(
            "The password of the account with this email address was just changed, and every \
             other device signed in to it was signed out.\n\n\
             If that was you, there is nothing to do.\n\n\
             If it was not, reset your password now:\n\n{forgot_url}\n"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_mailer_is_refused_outside_development_and_test() {
        LogMailer::for_profile(Some("local")).expect("development");
        LogMailer::for_profile(Some("test")).expect("tests");
        for profile in ["production", "staging", "Local", " local"] {
            let error = LogMailer::for_profile(Some(profile)).expect_err(profile);
            assert!(error.to_string().contains("auth.email"), "{error}");
        }
    }

    #[test]
    fn the_log_mailer_fails_closed_when_the_profile_is_unset() {
        // An unset or empty APP_PROFILE resolves to `local` everywhere else, which is why the
        // guard must not look at the resolved profile.
        assert_eq!(::settings::DEFAULT_PROFILE, "local");
        for unset in [None, Some("")] {
            let error = LogMailer::for_profile(unset).expect_err("an unset profile");
            let error = error.to_string();
            assert!(
                error.contains("auth.email") && error.contains("APP_PROFILE is unset"),
                "{error}"
            );
        }
    }

    #[test]
    fn the_log_mailer_reads_the_raw_variable() {
        // The test process may or may not have APP_PROFILE set; either way the answer must be
        // the decision on the raw value, never the resolved default.
        let raw = std::env::var(::settings::PROFILE_VAR).ok();
        assert_eq!(
            LogMailer::from_environment().is_ok(),
            LogMailer::for_profile(raw.as_deref()).is_ok()
        );
    }

    #[tokio::test]
    async fn the_log_mailer_sends_nothing_and_succeeds() {
        let mailer = LogMailer::for_profile(Some("test")).expect("tests");
        mailer
            .send(&verify_email("a@example.com", "https://x/verify?t=1"))
            .await
            .expect("logged");
    }

    #[test]
    fn one_time_tokens_are_single_purpose_with_adr_0031s_lifetimes() {
        let now = Utc::now();
        let verify =
            OneTimeToken::generate(Purpose::VerifyEmail, now, Purpose::VerifyEmail.lifetime());
        assert_eq!(verify.expires_at - now, Duration::hours(24));
        let reset = OneTimeToken::generate(
            Purpose::ResetPassword,
            now,
            Purpose::ResetPassword.lifetime(),
        );
        assert_eq!(reset.expires_at - now, Duration::minutes(30));
        let configured =
            OneTimeToken::generate(Purpose::ResetPassword, now, Duration::seconds(300));
        assert_eq!(
            configured.expires_at - now,
            Duration::seconds(300),
            "the lifetime given, not the purpose's default"
        );
        assert_eq!(verify.hash, TokenHash::of(&verify.token));
        assert_ne!(verify.token, reset.token);
        // 32 bytes, base64url without padding.
        assert_eq!(verify.token.len(), 43);
    }

    #[test]
    fn neither_a_link_nor_a_token_reaches_debug() {
        let message = verify_email("a@example.com", "https://x/verify?t=SECRET");
        assert!(!format!("{message:?}").contains("SECRET"));
        let token = OneTimeToken::generate(Purpose::VerifyEmail, Utc::now(), Duration::hours(1));
        assert!(!format!("{token:?}").contains(&token.token));
    }

    #[test]
    fn reset_tokens_are_32_random_bytes_in_base64url() {
        // T4: 256 bits from the one CSPRNG, unpadded base64url, kept only as their SHA-256.
        let now = Utc::now();
        let tokens: Vec<_> = (0..64)
            .map(|_| OneTimeToken::generate(Purpose::ResetPassword, now, Duration::minutes(30)))
            .collect();
        for token in &tokens {
            assert_eq!(token.token.len(), 43, "32 bytes, unpadded");
            assert!(
                token
                    .token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
                "base64url: {}",
                token.token
            );
            assert_eq!(token.hash, TokenHash::of(&token.token));
            assert_eq!(token.purpose, Purpose::ResetPassword);
        }
        let distinct: std::collections::HashSet<_> =
            tokens.iter().map(|token| &token.token).collect();
        assert_eq!(distinct.len(), tokens.len(), "no two alike");
    }

    #[test]
    fn the_reset_mail_carries_its_link_and_lifetime_and_debug_prints_neither() {
        let link = "https://app.example.com/auth/password/reset?token=SECRET";
        let mail = reset_password("a@example.com", link, 30);
        assert_eq!(mail.to, "a@example.com");
        assert!(mail.body.contains(link), "{}", mail.body);
        assert!(mail.body.contains("30 minutes"), "{}", mail.body);
        assert!(mail.body.contains("most recent"), "{}", mail.body);
        let debug = format!("{mail:?}");
        assert!(!debug.contains("SECRET"), "{debug}");
        for other in [
            verify_email("a@example.com", "l").subject,
            already_registered("a@example.com").subject,
            password_changed("a@example.com", "f").subject,
        ] {
            assert_ne!(mail.subject, other, "distinct from every other mail");
        }
    }

    #[test]
    fn the_password_changed_notice_carries_the_forgot_link_and_no_token() {
        let forgot = "https://app.example.com/auth/password/forgot";
        let notice = password_changed("a@example.com", forgot);
        assert_eq!(notice.to, "a@example.com");
        assert!(notice.body.contains(forgot), "{}", notice.body);
        // No link with a credential in it: a query string is where one would travel.
        assert!(!notice.body.contains('?'), "{}", notice.body);
        assert!(!notice.body.contains("token"), "{}", notice.body);
        assert!(
            !format!("{notice:?}").contains(forgot),
            "Debug prints no body"
        );
        assert_ne!(
            notice.subject,
            already_registered("a@example.com").subject,
            "distinct from every other mail"
        );
        assert_ne!(notice.subject, verify_email("a@example.com", "l").subject);
    }

    #[test]
    fn the_two_registration_mails_are_distinct() {
        // The responses are identical; the mails differ, and go to the mailbox's owner.
        assert_ne!(
            verify_email("a@example.com", "l").subject,
            already_registered("a@example.com").subject
        );
    }

    #[test]
    fn a_failure_is_ambiguous_unless_marked_undelivered() {
        // RT-96: a transport that cannot say whether the relay kept the message must not let the
        // sender forget the link it carried.
        for error in [MailError::transient("t"), MailError::permanent("p")] {
            let permanent = error.is_permanent();
            assert!(error.may_have_been_delivered(), "{error}");
            let undelivered = error.undelivered();
            assert!(!undelivered.may_have_been_delivered(), "{undelivered}");
            assert_eq!(undelivered.is_permanent(), permanent, "the class is kept");
        }
    }
}
