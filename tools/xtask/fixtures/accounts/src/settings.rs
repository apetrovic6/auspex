//! The `[auth]` section of an issuing service (`docs/adr/0031`).
//!
//! Validated by [`AuthSettings::validate`] from the service's `config::load`, before a pool or a
//! socket exists, the way `add-auth-oidc`'s section is: a service with no signing key stops with
//! a message naming the setting, rather than starting and refusing every sign-in — which, from
//! outside, would look like an outage nobody can find.

use std::fmt;

use chrono::Duration;
use serde::Deserialize;

use crate::signer::{self, Issuer};

/// `[auth]`: who this issuer is, how long what it mints lives, and whether an address must be
/// proven before it can sign in.
///
/// Every field is defaulted, so a settings literal or a file that predates a key still
/// deserializes and is then refused **by name** in [`Self::validate`], not by a serde "missing
/// field" that names no remedy.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthSettings {
    /// The public origin this service is reached at, e.g. `https://app.example.com`. A minted
    /// token's `iss`. Names a deployment, so it arrives as `APP__AUTH__PUBLIC_URL` and is not in
    /// the committed file.
    #[serde(default)]
    pub public_url: String,
    /// A minted token's `aud`. Empty means [`Self::public_url`]: the service is both the issuer
    /// and the thing its tokens grant access to. One `aud` per issuer: every service configured
    /// with this audience accepts every token this issuer mints, so per-service audiences are not
    /// possible with it.
    #[serde(default)]
    pub audience: String,
    /// Seconds an access token lives. 15 minutes by default — also how long a revoked session
    /// keeps working, because access tokens are not revocable (ADR 0031).
    #[serde(default = "default_access_ttl")]
    pub access_token_ttl_seconds: i64,
    /// Seconds a refresh token lives unused. 30 days by default.
    #[serde(default = "default_refresh_ttl")]
    pub refresh_token_ttl_seconds: i64,
    /// Seconds a rotated refresh token is still accepted, when its family has a live member.
    /// See [`crate::refresh`] for why the window exists and why it alone is not enough.
    #[serde(default = "default_grace")]
    pub refresh_grace_seconds: i64,
    /// Seconds a password reset link works, counted from when the sender mints it (which is when
    /// it sends it). 30 minutes by default (ADR 0031), from [`MIN_RESET_TTL_SECONDS`] to
    /// [`MAX_RESET_TTL_SECONDS`]. Flat in `[auth]` beside the other lifetimes; a verification
    /// link's 24 hours is fixed.
    #[serde(default = "default_reset_ttl")]
    pub reset_token_ttl_seconds: i64,
    /// Whether a password account must prove its address before it gets a session. `true` by
    /// default (decided 2026-11-14). `false` brings back address enumeration through
    /// registration, and lets a pre-hijack account be used by its creator; ADR 0031 says so in
    /// full, and the generator writes the value explicitly so the choice is visible.
    #[serde(default = "default_require_verification")]
    pub require_email_verification: bool,
    /// Per-replica anonymous admission and replacement suppression budgets.
    #[serde(default)]
    pub rate_limit: crate::rate_limit::Config,
    /// `[auth.issuer]`: the keys.
    #[serde(default)]
    pub issuer: IssuerSettings,
    /// Required outbound transport. No implicit fallback to logging.
    #[serde(default)]
    pub email: crate::mail::EmailSettings,
    /// `[auth.sweeper]`: how often expired rows are deleted, and how long they are kept first.
    #[serde(default)]
    pub sweeper: SweeperSettings,
    /// The key `__Host-session` is sealed with, for an issuer that serves its own sign-in pages
    /// (`--web`): ADR 0029's AES-256-GCM key, standard padded base64 of 32 bytes
    /// (`openssl rand -base64 32`). A deployment secret, supplied as `APP__AUTH__COOKIE_KEY_FILE`
    /// and never committed.
    ///
    /// A field whatever the crate's features, so that turning `web` on — which feature
    /// unification does for every service a workspace test run builds — never changes how a
    /// service parses its settings. Which kind of issuer reads it is decided by code instead:
    /// [`Self::validate_issuer`] refuses it by name (an issuer without web pages has nothing to
    /// seal), and only `validate_web`, which the web routes need for their key, accepts it.
    #[serde(default)]
    pub cookie_key: CookieKeySetting,
}

/// `[auth] cookie_key` as configured, which no `Debug` or `Display` ever prints.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct CookieKeySetting(String);

impl CookieKeySetting {
    /// Wrap the configured text. For tests and for an embedder that has the key from elsewhere.
    #[must_use]
    pub const fn new(text: String) -> Self {
        Self(text)
    }

    /// Whether a key was configured at all.
    #[must_use]
    pub const fn is_set(&self) -> bool {
        !self.0.is_empty()
    }
}

impl fmt::Debug for CookieKeySetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CookieKeySetting([REDACTED])")
    }
}

impl fmt::Display for CookieKeySetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// What serving the web needs from `[auth]`, checked.
///
/// The only way to get it is
/// [`AuthSettings::validate_web`] (or [`AuthSettings::validate_web_issuer`]), so a web route that
/// takes it cannot run on settings nobody validated for the web.
#[cfg(feature = "web")]
#[derive(Debug, Clone)]
pub struct WebSettings {
    /// The decoded `cookie_key`.
    pub cookie_key: oidc::bff::cookies::CookieKey,
    /// `public_url`'s origin, ASCII-serialized with no trailing slash: the exact string
    /// `oidc::bff::csrf::same_origin` compares `Origin` with. Not `public_url` itself, which may
    /// end in `/` and would then refuse every request that relies on the `Origin` fallback.
    pub public_origin: String,
}

/// `[auth.issuer]`: the key this service signs with, and the keys it only publishes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuerSettings {
    /// A PKCS#8 PEM P-256 private key. A deployment secret, supplied through
    /// `APP__AUTH__ISSUER__SIGNING_KEY_FILE` like ADR 0029's `cookie_key`; generated with
    /// `openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256`. Never generated by this
    /// crate or by the generator: a key is a deployment's, and a generator that wrote one would
    /// break [ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)'s deterministic replay.
    #[serde(default)]
    pub signing_key: SigningKeySetting,
    /// Public PEMs (`-----BEGIN PUBLIC KEY-----`) published in the JWKS and accepted, never used
    /// to sign. Rotation is three deploys (ADR 0031): publish the new key here, switch
    /// `signing_key` and publish the old one here, then drop the old one after an access TTL.
    #[serde(default)]
    pub published_keys: Vec<String>,
}

/// The signing key's PEM text, which no `Debug` or `Display` ever prints.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct SigningKeySetting(String);

impl SigningKeySetting {
    /// Wrap a PEM. For tests and for an embedder that has the key from somewhere else.
    #[must_use]
    pub const fn new(pem: String) -> Self {
        Self(pem)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SigningKeySetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SigningKeySetting([REDACTED])")
    }
}

impl fmt::Display for SigningKeySetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// The longest access TTL [`AuthSettings::validate`] accepts: one hour.
pub const MAX_ACCESS_TTL_SECONDS: i64 = 60 * 60;

/// The longest refresh TTL [`AuthSettings::validate`] accepts: 365 days.
pub const MAX_REFRESH_TTL_SECONDS: i64 = 365 * 24 * 60 * 60;

/// The shortest reset-link lifetime [`AuthSettings::validate`] accepts: five minutes, about the
/// least a mail can be relied on to arrive and be read in.
pub const MIN_RESET_TTL_SECONDS: i64 = 5 * 60;

/// The longest reset-link lifetime [`AuthSettings::validate`] accepts: one hour.
pub const MAX_RESET_TTL_SECONDS: i64 = 60 * 60;

const fn default_reset_ttl() -> i64 {
    30 * 60
}

const fn default_access_ttl() -> i64 {
    900
}

const fn default_refresh_ttl() -> i64 {
    30 * 24 * 60 * 60
}

const fn default_grace() -> i64 {
    10
}

const fn default_require_verification() -> bool {
    true
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            public_url: String::new(),
            audience: String::new(),
            access_token_ttl_seconds: default_access_ttl(),
            refresh_token_ttl_seconds: default_refresh_ttl(),
            refresh_grace_seconds: default_grace(),
            reset_token_ttl_seconds: default_reset_ttl(),
            require_email_verification: default_require_verification(),
            rate_limit: crate::rate_limit::Config::default(),
            issuer: IssuerSettings::default(),
            email: crate::mail::EmailSettings::default(),
            sweeper: SweeperSettings::default(),
            cookie_key: CookieKeySetting::default(),
        }
    }
}

/// `[auth.sweeper]`: the periodic task that deletes expired refresh tokens and spent or expired
/// one-time tokens (ADR 0031, RT-125).
///
/// Every field is defaulted, and the defaults are what a product should run. What the sweeper
/// deletes, and why that never costs reuse detection, is written where the SQL is
/// (`auth/sweeper.rs` in the issuing service); this is only the dials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweeperSettings {
    /// Seconds between passes. One hour by default: the tables only grow with sessions and
    /// links, so a few thousand dead rows waiting an hour cost nothing, and a pass over the refresh tokens
    /// reads an index range, not the table (the one-time tokens, a table held to about the retention, are
    /// scanned whole).
    #[serde(default = "default_sweep_interval")]
    pub interval_seconds: i64,
    /// Seconds a row is kept **after** it stopped being usable (a refresh token's expiry, a
    /// one-time token's expiry or use). A week by default, as long as a sent mail's row is kept.
    /// See [`MIN_SWEEP_RETENTION_SECONDS`] for the floor.
    #[serde(default = "default_sweep_retention")]
    pub retention_seconds: i64,
    /// Rows one delete statement removes. Each statement is its own short transaction, so this
    /// bounds the locks and the write-ahead log a single statement holds.
    #[serde(default = "default_sweep_batch")]
    pub batch_size: i64,
}

/// The shortest sweep interval [`AuthSettings::validate`] accepts: a minute.
pub const MIN_SWEEP_INTERVAL_SECONDS: i64 = 60;
/// The longest sweep interval accepted: a day.
pub const MAX_SWEEP_INTERVAL_SECONDS: i64 = 24 * 60 * 60;
/// The shortest retention accepted: a day.
///
/// The reset-mail cap counts one-time tokens minted in the last **hour** by their id, on replica
/// clocks that are only assumed to agree, so a row must outlive that window by a wide margin; and
/// a refresh token's evidence must outlive the grace window (seconds) by more than any clock
/// disagreement.
pub const MIN_SWEEP_RETENTION_SECONDS: i64 = 24 * 60 * 60;

// The reset cap counts the last hour of links; the grace window is below the access TTL (at most an
// hour). A floor under either would let the sweeper shorten them. Evaluated when the crate compiles,
// so a change to any of the constants cannot slip past a test run.
const _: () = {
    assert!(MIN_SWEEP_RETENTION_SECONDS > 3600 * 2);
    assert!(MIN_SWEEP_RETENTION_SECONDS > MAX_ACCESS_TTL_SECONDS);
    assert!(MIN_SWEEP_RETENTION_SECONDS > MAX_RESET_TTL_SECONDS);
};
/// The longest retention accepted: a year.
pub const MAX_SWEEP_RETENTION_SECONDS: i64 = 365 * 24 * 60 * 60;
/// The fewest rows a delete statement may take: below this a backlog would never drain.
pub const MIN_SWEEP_BATCH: i64 = 100;
/// The most rows a delete statement may take: above this it stops being a short transaction.
pub const MAX_SWEEP_BATCH: i64 = 10_000;

const fn default_sweep_interval() -> i64 {
    60 * 60
}

const fn default_sweep_retention() -> i64 {
    7 * 24 * 60 * 60
}

const fn default_sweep_batch() -> i64 {
    1000
}

impl Default for SweeperSettings {
    fn default() -> Self {
        Self {
            interval_seconds: default_sweep_interval(),
            retention_seconds: default_sweep_retention(),
            batch_size: default_sweep_batch(),
        }
    }
}

impl SweeperSettings {
    /// Refuse a dial outside its range, naming it.
    ///
    /// # Errors
    ///
    /// [`settings::Error::Invalid`] for an interval outside
    /// [`MIN_SWEEP_INTERVAL_SECONDS`]..=[`MAX_SWEEP_INTERVAL_SECONDS`], a retention outside
    /// [`MIN_SWEEP_RETENTION_SECONDS`]..=[`MAX_SWEEP_RETENTION_SECONDS`], or a batch outside
    /// [`MIN_SWEEP_BATCH`]..=[`MAX_SWEEP_BATCH`].
    pub fn validate(&self) -> Result<(), ::settings::Error> {
        let in_range = |name: &str, value: i64, low: i64, high: i64, unit: &str| {
            if (low..=high).contains(&value) {
                Ok(())
            } else {
                Err(invalid(format!(
                    "auth.sweeper.{name} must be in {low}..={high} ({unit}), got {value}"
                )))
            }
        };
        in_range(
            "interval_seconds",
            self.interval_seconds,
            MIN_SWEEP_INTERVAL_SECONDS,
            MAX_SWEEP_INTERVAL_SECONDS,
            "a minute to a day",
        )?;
        in_range(
            "retention_seconds",
            self.retention_seconds,
            MIN_SWEEP_RETENTION_SECONDS,
            MAX_SWEEP_RETENTION_SECONDS,
            "a day to a year",
        )?;
        in_range(
            "batch_size",
            self.batch_size,
            MIN_SWEEP_BATCH,
            MAX_SWEEP_BATCH,
            "rows per delete statement",
        )
    }

    /// The pause between passes. Meaningful after [`Self::validate`]; a negative value is zero.
    #[must_use]
    pub fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::try_from(self.interval_seconds).unwrap_or(0))
    }

    /// How long a row is kept after it stopped being usable. Meaningful after
    /// [`Self::validate`]; a value past chrono's range is the longest duration, which keeps
    /// everything (the safe direction).
    #[must_use]
    pub fn retention(&self) -> Duration {
        Duration::try_seconds(self.retention_seconds).unwrap_or(Duration::MAX)
    }
}

/// The lifetimes, after [`AuthSettings::validate`].
#[derive(Debug, Clone, Copy)]
pub struct Lifetimes {
    pub access: Duration,
    pub refresh: Duration,
    pub grace: Duration,
    /// A password reset link's, from when it is minted.
    pub reset: Duration,
}

impl AuthSettings {
    /// Refuse a configuration that cannot issue, or would issue something other than it says.
    ///
    /// fishing's rules, ported with one change: the access TTL is held against the verifier's
    /// real leeway ([`oidc::LEEWAY_SECONDS`], 30 s), not jsonwebtoken's 60.
    ///
    /// # Errors
    ///
    /// [`settings::Error::Invalid`] naming the field, for: an unset or unusable `public_url`; an
    /// access TTL above [`MAX_ACCESS_TTL_SECONDS`] or a refresh TTL above
    /// [`MAX_REFRESH_TTL_SECONDS`]; an access TTL at or inside the leeway (it would validate for
    /// far longer than it claims); a
    /// refresh TTL not above the access TTL (a session that can never be renewed); a negative
    /// grace window or one at or past the access TTL; a missing, unparsable or non-P-256
    /// signing key; an unusable published key; a `cookie_key`, which an issuer without web
    /// pages has no use for.
    pub fn validate(&self, profile: Option<&str>) -> Result<(), ::settings::Error> {
        self.validate_issuer()?;
        self.email.validate(profile)
    }

    /// Validate domain settings without transport I/O or a process-environment dependency.
    ///
    /// # Errors
    /// Invalid issuer, lifetimes or admission budgets, or a `cookie_key`, as in
    /// [`Self::validate`].
    pub fn validate_issuer(&self) -> Result<(), ::settings::Error> {
        if self.cookie_key.is_set() {
            // A key set for a service that serves no web pages is a deployment aimed at the
            // wrong service, or one that expects pages this service does not have.
            return Err(invalid(
                "auth.cookie_key is set, but this issuer serves no web pages: `cargo xtask \
                 add-auth-accounts <service> --web` installs them. Otherwise unset \
                 APP__AUTH__COOKIE_KEY_FILE"
                    .to_owned(),
            ));
        }
        self.validate_issuer_domain()
    }

    /// Every issuer check but the `cookie_key` refusal: what a web issuer shares with the rest.
    fn validate_issuer_domain(&self) -> Result<(), ::settings::Error> {
        self.rate_limit.validate()?;
        self.validate_lifetimes()?;
        self.sweeper.validate()?;
        self.issuer_config()?;
        Issuer::from_settings(self).map(|_| ())
    }

    pub(crate) fn validate_lifetimes(&self) -> Result<(), ::settings::Error> {
        // The upper bounds come first, so no rule below (and nothing after `validate`) ever does
        // arithmetic on a value that could overflow.
        //
        // An access token cannot be revoked (ADR 0031), so its TTL is also how long a logout, a
        // password reset or a deactivation takes to bite. A value meant as minutes and written
        // as seconds would quietly make all three no-ops for days.
        if self.access_token_ttl_seconds > MAX_ACCESS_TTL_SECONDS {
            return Err(invalid(format!(
                "auth.access_token_ttl_seconds must be at most {MAX_ACCESS_TTL_SECONDS} (one \
                 hour), got {} — an access token cannot be revoked, so this is also how long a \
                 logout, a password reset or a deactivation takes to take effect",
                self.access_token_ttl_seconds
            )));
        }
        if self.refresh_token_ttl_seconds > MAX_REFRESH_TTL_SECONDS {
            return Err(invalid(format!(
                "auth.refresh_token_ttl_seconds must be at most {MAX_REFRESH_TTL_SECONDS} (365 \
                 days), got {}",
                self.refresh_token_ttl_seconds
            )));
        }
        let leeway = i64::try_from(oidc::LEEWAY_SECONDS).unwrap_or(i64::MAX);
        if self.access_token_ttl_seconds <= leeway {
            return Err(invalid(format!(
                "auth.access_token_ttl_seconds must be greater than {leeway} (the verifier's \
                 clock leeway), got {} — a token that short validates for about twice its stated \
                 life",
                self.access_token_ttl_seconds
            )));
        }
        if self.refresh_token_ttl_seconds <= self.access_token_ttl_seconds {
            return Err(invalid(format!(
                "auth.refresh_token_ttl_seconds ({}) must exceed auth.access_token_ttl_seconds \
                 ({}), or a session can never be renewed",
                self.refresh_token_ttl_seconds, self.access_token_ttl_seconds
            )));
        }
        if self.refresh_grace_seconds < 0 {
            return Err(invalid(format!(
                "auth.refresh_grace_seconds cannot be negative, got {}",
                self.refresh_grace_seconds
            )));
        }
        // A window outstaying the access token is incoherent: a client refreshing that fast
        // still held an unexpired access token, so it had no reason to refresh, and the wider
        // the window the longer a replayed token keeps being accepted.
        if self.refresh_grace_seconds >= self.access_token_ttl_seconds {
            return Err(invalid(format!(
                "auth.refresh_grace_seconds ({}) must be below auth.access_token_ttl_seconds \
                 ({}), or a replayed token stays acceptable for longer than the token it renews \
                 lives",
                self.refresh_grace_seconds, self.access_token_ttl_seconds
            )));
        }
        // The upper bound for the reason the access TTL has one: a value meant as minutes and
        // written as seconds would turn a 30-minute link into a 21-day one.
        if !(MIN_RESET_TTL_SECONDS..=MAX_RESET_TTL_SECONDS).contains(&self.reset_token_ttl_seconds)
        {
            return Err(invalid(format!(
                "auth.reset_token_ttl_seconds must be in \
                 {MIN_RESET_TTL_SECONDS}..={MAX_RESET_TTL_SECONDS} (five minutes to one hour), \
                 got {} — a reset link is a credential until it is used",
                self.reset_token_ttl_seconds
            )));
        }
        Ok(())
    }

    /// The verifier configuration for this issuer's own tokens: `iss` is the public URL, `aud`
    /// the audience, and the one algorithm is ES256.
    ///
    /// # Errors
    ///
    /// [`settings::Error::Invalid`] naming `auth.public_url` or `auth.audience`.
    pub fn issuer_config(&self) -> Result<oidc::Config, ::settings::Error> {
        if self.public_url.trim().is_empty() {
            return Err(invalid(
                "auth.public_url is unset — set APP__AUTH__PUBLIC_URL to the public https origin \
                 this service is reached at, e.g. https://app.example.com. It is the `iss` of \
                 every token this service mints, and it names a deployment, so it is not in the \
                 committed file"
                    .to_owned(),
            ));
        }
        let url = url_path(&self.public_url);
        if url.is_some_and(|path| !path.is_empty() && path != "/") {
            return Err(invalid(
                "auth.public_url must be an origin, with no path: it is the issuer of this \
                 service's tokens and, with `--web`, the origin its cookies are bound to"
                    .to_owned(),
            ));
        }
        let config = oidc::Config {
            issuer: self.public_url.clone(),
            audience: self.audience().to_owned(),
            algorithms: oidc::AlgorithmSet::from_strs(&[signer::ALGORITHM_NAME.to_owned()])
                .map_err(|error| invalid(format!("auth: {error}")))?,
        };
        config
            .validate()
            .map_err(|error| invalid(format!("auth.public_url: {error}")))?;
        Ok(config)
    }

    /// [`Self::validate`] for an issuer that serves its own sign-in pages (`--web`): every issuer
    /// and mail check, and what the web adds. Returns what the web routes need.
    ///
    /// # Errors
    ///
    /// As [`Self::validate_web_issuer`], and the mail transport's, as [`Self::validate`].
    #[cfg(feature = "web")]
    pub fn validate_web(&self, profile: Option<&str>) -> Result<WebSettings, ::settings::Error> {
        let web = self.validate_web_issuer()?;
        self.email.validate(profile)?;
        Ok(web)
    }

    /// [`Self::validate_issuer`] for a web issuer: the same domain checks, with `cookie_key`
    /// required instead of refused, and `public_url` held to ADR 0029's browser-origin rule
    /// (`oidc::bff::parse_public_url`: https, or http on loopback only, no userinfo, path, query
    /// or fragment).
    ///
    /// The only way to a [`WebSettings`], so the routes that take one cannot start on settings
    /// validated as a plain issuer's — and those refuse a key, so a web service cannot pass
    /// either check by accident.
    ///
    /// # Errors
    ///
    /// [`settings::Error::Invalid`] as [`Self::validate_issuer`] for everything but the key, then
    /// naming `auth.public_url` or `auth.cookie_key`. The message never contains the key.
    #[cfg(feature = "web")]
    pub fn validate_web_issuer(&self) -> Result<WebSettings, ::settings::Error> {
        self.validate_issuer_domain()?;
        let url = oidc::bff::parse_public_url(&self.public_url).map_err(|error| {
            invalid(format!(
                "auth.public_url {error}: with the web routes it is the origin browsers use, \
                 the one the CSRF check compares `Origin` with"
            ))
        })?;
        let cookie_key = oidc::bff::cookies::CookieKeySetting::new(self.cookie_key.0.clone())
            .decode()
            .map_err(|error| {
                invalid(format!(
                    "auth.cookie_key: {error} — set APP__AUTH__COOKIE_KEY_FILE to a file holding \
                     it"
                ))
            })?;
        Ok(WebSettings {
            cookie_key,
            public_origin: url.origin().ascii_serialization(),
        })
    }

    /// `aud`: the configured audience, or the public URL when none is.
    #[must_use]
    pub fn audience(&self) -> &str {
        if self.audience.trim().is_empty() {
            &self.public_url
        } else {
            &self.audience
        }
    }

    /// The lifetimes as durations. Meaningful after [`Self::validate`].
    ///
    /// Never panics. A value past chrono's range (possible only before validation) becomes zero,
    /// which fails closed: tokens born expired, and no grace window.
    #[must_use]
    pub fn lifetimes(&self) -> Lifetimes {
        let seconds = |value: i64| Duration::try_seconds(value).unwrap_or_else(Duration::zero);
        Lifetimes {
            access: seconds(self.access_token_ttl_seconds),
            refresh: seconds(self.refresh_token_ttl_seconds),
            grace: seconds(self.refresh_grace_seconds),
            reset: seconds(self.reset_token_ttl_seconds),
        }
    }
}

/// The path of an absolute URL, or `None` when it is not one (the issuer rule then says why).
fn url_path(text: &str) -> Option<&str> {
    let rest = text.split_once("://")?.1;
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    Some(rest.find('/').map_or("", |at| &rest[at..]))
}

pub(crate) const fn invalid(message: String) -> ::settings::Error {
    ::settings::Error::Invalid(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    fn valid() -> AuthSettings {
        testing::settings()
    }

    fn message(settings: &AuthSettings) -> String {
        settings
            .validate(Some("test"))
            .expect_err("must be refused")
            .to_string()
    }

    #[test]
    fn unknown_auth_keys_and_a_misspelled_rate_limit_table_are_refused() {
        for unknown in [
            serde_json::json!({"require_email_confirmation": false}),
            serde_json::json!({"ratelimit": {"login_ip": 1}}),
        ] {
            assert!(serde_json::from_value::<AuthSettings>(unknown).is_err());
        }
        assert!(serde_json::from_value::<AuthSettings>(
            serde_json::json!({"require_email_verification": true, "rate_limit": {"login_ip": 1}})
        ).is_ok());
    }

    #[test]
    fn the_shipped_defaults_are_valid_once_a_deployment_supplies_its_two_values() {
        // Guards the defaults as much as the function: a default that violates its own rules
        // should fail here, not at a product's first startup.
        valid()
            .validate(Some("test"))
            .expect("defaults plus public_url and a key");
        let defaults = AuthSettings::default();
        assert_eq!(defaults.access_token_ttl_seconds, 900);
        assert_eq!(defaults.refresh_token_ttl_seconds, 2_592_000);
        assert_eq!(defaults.refresh_grace_seconds, 10);
        assert!(defaults.require_email_verification);
    }

    #[test]
    fn an_empty_section_deserializes_with_verification_required() {
        let settings: AuthSettings = serde_json::from_str("{}").expect("every field defaults");
        assert!(settings.require_email_verification);
        assert_eq!(settings.access_token_ttl_seconds, 900);
    }

    #[test]
    fn a_missing_public_url_is_refused_by_name() {
        let settings = AuthSettings {
            public_url: String::new(),
            ..valid()
        };
        assert!(message(&settings).contains("APP__AUTH__PUBLIC_URL"));
    }

    #[test]
    fn a_public_url_with_a_path_or_in_cleartext_is_refused() {
        for url in [
            "https://app.example.com/api",
            "http://app.example.com",
            "app.example.com",
        ] {
            let settings = AuthSettings {
                public_url: url.to_owned(),
                ..valid()
            };
            assert!(
                message(&settings).contains("auth.public_url"),
                "{url} must be refused naming the field"
            );
        }
        for url in [
            "https://app.example.com",
            "https://app.example.com/",
            "http://localhost:8080",
        ] {
            let settings = AuthSettings {
                public_url: url.to_owned(),
                ..valid()
            };
            settings
                .validate(Some("test"))
                .unwrap_or_else(|error| panic!("{url}: {error}"));
        }
    }

    #[test]
    fn the_audience_defaults_to_the_public_url() {
        let settings = valid();
        assert_eq!(settings.audience(), settings.public_url);
        let settings = AuthSettings {
            audience: "api://ledger".to_owned(),
            ..valid()
        };
        assert_eq!(settings.audience(), "api://ledger");
    }

    #[test]
    fn an_access_ttl_inside_the_verifier_leeway_is_refused() {
        // The boundary is the verifier's 30 s, not jsonwebtoken's 60.
        for seconds in [-1, 0, 30] {
            let settings = AuthSettings {
                access_token_ttl_seconds: seconds,
                refresh_grace_seconds: 0,
                ..valid()
            };
            assert!(message(&settings).contains("auth.access_token_ttl_seconds"));
        }
        let settings = AuthSettings {
            access_token_ttl_seconds: 31,
            refresh_grace_seconds: 0,
            ..valid()
        };
        settings
            .validate(Some("test"))
            .expect("one second past the leeway");
    }

    #[test]
    fn a_refresh_ttl_not_above_the_access_ttl_is_refused() {
        // The transposition: two individually fine numbers, swapped.
        for refresh in [900, 899, 60] {
            let settings = AuthSettings {
                refresh_token_ttl_seconds: refresh,
                ..valid()
            };
            assert!(message(&settings).contains("must exceed"));
        }
    }

    #[test]
    fn the_grace_window_must_sit_inside_the_access_ttl() {
        let settings = AuthSettings {
            refresh_grace_seconds: -1,
            ..valid()
        };
        assert!(message(&settings).contains("cannot be negative"));
        let settings = AuthSettings {
            refresh_grace_seconds: 900,
            ..valid()
        };
        assert!(message(&settings).contains("must be below"));
        // Zero is legitimate: strict detection, for a deployment with no parallel refreshes.
        let settings = AuthSettings {
            refresh_grace_seconds: 0,
            ..valid()
        };
        settings.validate(Some("test")).expect("a zero window");
    }

    #[test]
    fn lifetimes_have_upper_bounds_at_their_boundaries() {
        // At the bound: accepted.
        let settings = AuthSettings {
            access_token_ttl_seconds: MAX_ACCESS_TTL_SECONDS,
            refresh_token_ttl_seconds: MAX_REFRESH_TTL_SECONDS,
            ..valid()
        };
        settings
            .validate(Some("test"))
            .expect("both at their bound");
        // One past: refused, naming the field and the bound.
        let settings = AuthSettings {
            access_token_ttl_seconds: MAX_ACCESS_TTL_SECONDS + 1,
            ..valid()
        };
        let error = message(&settings);
        assert!(
            error.contains("auth.access_token_ttl_seconds") && error.contains("at most 3600"),
            "{error}"
        );
        let settings = AuthSettings {
            refresh_token_ttl_seconds: MAX_REFRESH_TTL_SECONDS + 1,
            ..valid()
        };
        let error = message(&settings);
        assert!(
            error.contains("auth.refresh_token_ttl_seconds") && error.contains("at most 31536000"),
            "{error}"
        );
        // The review's case: a year-long access token, which nothing could revoke.
        let settings = AuthSettings {
            access_token_ttl_seconds: 365 * 24 * 60 * 60,
            ..valid()
        };
        assert!(message(&settings).contains("auth.access_token_ttl_seconds"));
    }

    #[test]
    fn huge_lifetimes_are_refused_by_name_and_never_panic() {
        // `i64::MAX` used to panic inside `validate` (chrono's `Duration::seconds`), and
        // `i64::MAX / 1000 - 1` passed it and then panicked at every sign-in.
        for huge in [i64::MAX, i64::MAX / 1000 - 1, i64::MAX / 1000 + 1] {
            let settings = AuthSettings {
                refresh_token_ttl_seconds: huge,
                ..valid()
            };
            assert!(message(&settings).contains("auth.refresh_token_ttl_seconds"));
            let settings = AuthSettings {
                access_token_ttl_seconds: huge,
                refresh_token_ttl_seconds: huge,
                refresh_grace_seconds: huge,
                ..valid()
            };
            assert!(message(&settings).contains("auth.access_token_ttl_seconds"));
            // Before validation, too: no panic.
            let _ = settings.lifetimes();
        }
        // Past chrono's range, `lifetimes` answers zero, which fails closed.
        let settings = AuthSettings {
            refresh_token_ttl_seconds: i64::MAX,
            ..valid()
        };
        assert_eq!(settings.lifetimes().refresh, Duration::zero());
        for negative in [i64::MIN, -1] {
            let settings = AuthSettings {
                refresh_grace_seconds: negative,
                ..valid()
            };
            assert!(message(&settings).contains("cannot be negative"));
            let settings = AuthSettings {
                access_token_ttl_seconds: negative,
                ..valid()
            };
            assert!(message(&settings).contains("auth.access_token_ttl_seconds"));
        }
    }

    #[test]
    fn the_reset_link_lifetime_is_bounded_to_five_minutes_through_an_hour() {
        assert_eq!(AuthSettings::default().reset_token_ttl_seconds, 1800);
        assert_eq!(valid().lifetimes().reset, Duration::minutes(30));
        for (seconds, accepted) in [
            (299, false),
            (300, true),
            (3600, true),
            (3601, false),
            (0, false),
            (-1, false),
            (i64::MIN, false),
            (i64::MAX, false),
        ] {
            let settings = AuthSettings {
                reset_token_ttl_seconds: seconds,
                ..valid()
            };
            match settings.validate(Some("test")) {
                Ok(()) => {
                    assert!(accepted, "{seconds} must be refused");
                    assert_eq!(settings.lifetimes().reset, Duration::seconds(seconds));
                }
                Err(error) => {
                    assert!(!accepted, "{seconds} must be accepted: {error}");
                    let error = error.to_string();
                    assert!(
                        error.contains("auth.reset_token_ttl_seconds")
                            && error.contains("300..=3600"),
                        "{error}"
                    );
                }
            }
        }
        // Flat in `[auth]`, as the other lifetimes are: there is no `[auth.reset]` table.
        let parsed: AuthSettings =
            serde_json::from_value(serde_json::json!({"reset_token_ttl_seconds": 600}))
                .expect("a known key");
        assert_eq!(parsed.reset_token_ttl_seconds, 600);
        for refused in [
            serde_json::json!({"reset_token_ttl_seconds": "thirty minutes"}),
            serde_json::json!({"reset_token_ttl_seconds": 1800.5}),
            serde_json::json!({"reset": {"token_ttl_seconds": 1800}}),
        ] {
            assert!(
                serde_json::from_value::<AuthSettings>(refused.clone()).is_err(),
                "{refused}"
            );
        }
    }

    #[tokio::test]
    async fn a_lifetime_past_the_clock_issues_an_expired_token_instead_of_panicking() {
        // `Lifetimes` is public, so a caller can build one validation never saw.
        use crate::refresh::{Sessions, Store as _};
        let store = testing::MemoryStore::new();
        let sessions = Sessions::new(
            store.clone(),
            Lifetimes {
                access: Duration::seconds(900),
                refresh: Duration::MAX,
                grace: Duration::seconds(10),
                reset: Duration::minutes(30),
            },
        );
        let session = sessions
            .start(uuid::Uuid::now_v7(), crate::refresh::Guard::Active)
            .await
            .expect("started");
        assert!(session.expires_at <= chrono::Utc::now());
        let row = store
            .find(session.refresh_token.hash())
            .await
            .expect("found")
            .expect("a row");
        assert!(row.expires_at <= chrono::Utc::now(), "born expired");
    }

    #[test]
    fn a_missing_or_unusable_signing_key_is_refused_by_name() {
        for pem in [
            String::new(),
            "not a key".to_owned(),
            testing::P384_PEM.to_owned(),
            testing::PUBLIC_B_PEM.to_owned(),
        ] {
            let settings = AuthSettings {
                issuer: IssuerSettings {
                    signing_key: SigningKeySetting::new(pem),
                    published_keys: Vec::new(),
                },
                ..valid()
            };
            assert!(message(&settings).contains("auth.issuer.signing_key"));
        }
    }

    #[test]
    fn an_unusable_published_key_is_refused_by_name() {
        for pem in [testing::P384_PUBLIC_PEM, testing::SIGNING_KEY_B_PEM, "junk"] {
            let settings = AuthSettings {
                issuer: IssuerSettings {
                    published_keys: vec![pem.to_owned()],
                    ..valid().issuer
                },
                ..valid()
            };
            assert!(message(&settings).contains("auth.issuer.published_keys[0]"));
        }
    }

    #[test]
    fn the_key_never_appears_in_debug_or_in_an_error() {
        let settings = valid();
        let debug = format!("{settings:?}");
        assert!(!debug.contains("PRIVATE KEY"), "{debug}");
        assert!(debug.contains("[REDACTED]"));
        let broken = AuthSettings {
            issuer: IssuerSettings {
                signing_key: SigningKeySetting::new(
                    testing::SIGNING_KEY_A_PEM.replace("MIG", "XXX"),
                ),
                published_keys: Vec::new(),
            },
            ..valid()
        };
        let error = message(&broken);
        assert!(!error.contains("XXX"), "{error}");
    }

    #[test]
    fn email_profile_is_injected_and_domain_validation_does_not_require_transport() {
        let mut settings = valid();
        settings.email = crate::mail::EmailSettings {
            transport: Some(crate::mail::Transport::Log),
            ..Default::default()
        };
        settings
            .validate(Some("test"))
            .expect("explicit test profile");
        assert!(
            settings
                .validate(None)
                .unwrap_err()
                .to_string()
                .contains("APP_PROFILE")
        );
        assert!(settings.validate(Some("production")).is_err());
        settings.email = crate::mail::EmailSettings::default();
        settings
            .validate_issuer()
            .expect("the domain issuer has no transport or environment dependency");
        assert!(
            settings
                .validate(Some("test"))
                .unwrap_err()
                .to_string()
                .contains("transport is unset")
        );
    }

    fn with_cookie_key(key: &str) -> AuthSettings {
        AuthSettings {
            cookie_key: CookieKeySetting::new(key.to_owned()),
            ..valid()
        }
    }

    /// Design §11 W22, the half without web pages: a stray key is refused at load, by name,
    /// whatever features the crate was built with (the field exists either way).
    #[test]
    fn an_issuer_without_web_pages_refuses_a_cookie_key_by_name() {
        let settings = testing::web_settings();
        for error in [
            settings.validate(Some("test")).expect_err("validate"),
            settings.validate_issuer().expect_err("validate_issuer"),
        ] {
            let error = error.to_string();
            assert!(error.contains("auth.cookie_key"), "{error}");
            assert!(error.contains("--web"), "names the remedy: {error}");
            assert!(!error.contains(testing::COOKIE_KEY), "{error}");
        }
        valid().validate(Some("test")).expect("no key, no refusal");
        let parsed: AuthSettings =
            serde_json::from_value(serde_json::json!({ "cookie_key": testing::COOKIE_KEY }))
                .expect("a field in every build, so features never change parsing");
        assert!(parsed.cookie_key.is_set());
        assert!(parsed.validate_issuer().is_err());
    }

    #[test]
    fn the_cookie_key_never_appears_in_debug_or_display() {
        let settings = testing::web_settings();
        let formatted = format!(
            "{settings:?} {settings:#?} {} {:?}",
            settings.cookie_key, settings.cookie_key
        );
        assert!(!formatted.contains(testing::COOKIE_KEY), "{formatted}");
        assert!(formatted.contains("[REDACTED]"));
    }

    #[cfg(feature = "web")]
    #[test]
    fn the_web_test_settings_serve_the_web_with_the_vm_tests_key() {
        let web = testing::web_settings()
            .validate_web(Some("test"))
            .expect("the test key and a loopback origin");
        assert_eq!(web.public_origin, testing::PUBLIC_URL);
        let sealed =
            oidc::bff::cookies::SessionValue::new("rt".to_owned()).to_cookie_value(&web.cookie_key);
        let again = with_cookie_key(testing::COOKIE_KEY)
            .validate_web_issuer()
            .expect("the same key");
        assert_eq!(
            oidc::bff::cookies::SessionValue::from_cookie_value(&sealed, &again.cookie_key)
                .expect("opens")
                .refresh_token,
            "rt"
        );
        let debug = format!("{web:?}");
        assert!(!debug.contains(testing::COOKIE_KEY), "{debug}");
    }

    /// Design §11 W22, the web half: a web issuer without a key, or with a bad one, is refused
    /// at load, by name.
    #[cfg(feature = "web")]
    #[test]
    fn a_missing_or_malformed_cookie_key_is_refused_by_name_without_echoing_it() {
        use base64::Engine as _;
        let standard = base64::engine::general_purpose::STANDARD;
        for (key, what) in [
            (String::new(), "missing"),
            ("not base64 at all!".to_owned(), "bad base64"),
            (standard.encode([7_u8; 31]), "31 bytes"),
            (standard.encode([7_u8; 33]), "33 bytes"),
            (
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7_u8; 32]),
                "unpadded",
            ),
        ] {
            let error = with_cookie_key(&key)
                .validate_web(Some("test"))
                .expect_err(what)
                .to_string();
            assert!(error.contains("auth.cookie_key"), "{what}: {error}");
            assert!(
                error.contains("APP__AUTH__COOKIE_KEY_FILE"),
                "{what}: {error}"
            );
            if !key.is_empty() {
                assert!(!error.contains(&key), "{what}: the key is echoed: {error}");
            }
        }
        with_cookie_key(&standard.encode([7_u8; 32]))
            .validate_web_issuer()
            .expect("32 bytes, padded standard base64");
    }

    #[cfg(feature = "web")]
    #[test]
    fn serving_the_web_needs_a_browser_origin_and_returns_it_without_a_slash() {
        for url in [
            "http://example.com",
            "https://user@app.example.com",
            "https://app.example.com.",
            " https://app.example.com",
        ] {
            let settings = AuthSettings {
                public_url: url.to_owned(),
                ..testing::web_settings()
            };
            let error = settings.validate_web_issuer().expect_err(url).to_string();
            assert!(error.contains("auth.public_url"), "{url}: {error}");
        }
        for (url, origin) in [
            ("https://app.example.com", "https://app.example.com"),
            ("https://app.example.com/", "https://app.example.com"),
            (
                "https://app.example.com:8443",
                "https://app.example.com:8443",
            ),
            ("https://app.example.com:443/", "https://app.example.com"),
            ("http://localhost:3002", "http://localhost:3002"),
            ("http://127.0.0.1:3002/", "http://127.0.0.1:3002"),
        ] {
            let web = AuthSettings {
                public_url: url.to_owned(),
                ..testing::web_settings()
            }
            .validate_web_issuer()
            .unwrap_or_else(|error| panic!("{url}: {error}"));
            assert_eq!(web.public_origin, origin, "{url}");
            // The string `same_origin` compares `Origin` with: a browser sends no slash.
            let mut headers = http::HeaderMap::new();
            headers.insert("origin", origin.parse().unwrap());
            assert!(
                oidc::bff::csrf::same_origin(&headers, &web.public_origin),
                "{url}"
            );
        }
    }

    #[cfg(feature = "web")]
    #[test]
    fn a_web_issuer_still_gets_every_issuer_check() {
        let error = AuthSettings {
            access_token_ttl_seconds: 10,
            ..testing::web_settings()
        }
        .validate_web_issuer()
        .expect_err("the leeway rule still applies")
        .to_string();
        assert!(error.contains("auth.access_token_ttl_seconds"), "{error}");
        let mut no_transport = testing::web_settings();
        no_transport.email = crate::mail::EmailSettings::default();
        assert!(
            no_transport.validate_web(Some("test")).is_err(),
            "mail as for validate"
        );
        no_transport
            .validate_web_issuer()
            .expect("the domain checks need no transport");
    }

    #[test]
    fn the_sweeper_defaults_are_valid_and_what_the_adr_says() {
        let defaults = SweeperSettings::default();
        defaults
            .validate()
            .expect("the defaults satisfy their own rules");
        assert_eq!(defaults.interval_seconds, 3600);
        assert_eq!(defaults.retention_seconds, 7 * 24 * 3600);
        assert_eq!(defaults.batch_size, 1000);
        assert_eq!(
            valid().sweeper,
            defaults,
            "a service that says nothing gets them"
        );
        assert_eq!(defaults.interval(), std::time::Duration::from_secs(3600));
        assert_eq!(defaults.retention(), Duration::days(7));
    }

    #[test]
    fn every_sweeper_dial_is_bounded_on_both_sides_and_refused_by_name() {
        let defaults = SweeperSettings::default();
        let cases = [
            (
                "interval_seconds",
                MIN_SWEEP_INTERVAL_SECONDS,
                MAX_SWEEP_INTERVAL_SECONDS,
            ),
            (
                "retention_seconds",
                MIN_SWEEP_RETENTION_SECONDS,
                MAX_SWEEP_RETENTION_SECONDS,
            ),
            ("batch_size", MIN_SWEEP_BATCH, MAX_SWEEP_BATCH),
        ];
        for (name, low, high) in cases {
            let set = |value: i64| match name {
                "interval_seconds" => SweeperSettings {
                    interval_seconds: value,
                    ..defaults
                },
                "retention_seconds" => SweeperSettings {
                    retention_seconds: value,
                    ..defaults
                },
                _ => SweeperSettings {
                    batch_size: value,
                    ..defaults
                },
            };
            for ok in [low, high] {
                set(ok)
                    .validate()
                    .unwrap_or_else(|e| panic!("{name}={ok}: {e}"));
            }
            for bad in [i64::MIN, -1, 0, low - 1, high + 1, i64::MAX] {
                let error = set(bad).validate().expect_err(name).to_string();
                assert!(error.contains(&format!("auth.sweeper.{name}")), "{error}");
            }
        }
    }

    #[test]
    fn a_bad_sweeper_dial_stops_the_whole_section_and_unknown_keys_are_refused() {
        let mut settings = valid();
        settings.sweeper.retention_seconds = 3600;
        let error = message(&settings);
        assert!(error.contains("auth.sweeper.retention_seconds"), "{error}");
        settings
            .validate_issuer()
            .expect_err("the issuer's own check refuses it too");

        let parsed: AuthSettings =
            serde_json::from_value(serde_json::json!({"sweeper": {"interval_seconds": 600}}))
                .expect("a partial table keeps the other defaults");
        assert_eq!(parsed.sweeper.interval_seconds, 600);
        assert_eq!(parsed.sweeper.retention_seconds, 7 * 24 * 3600);
        for unknown in [
            serde_json::json!({"sweeper": {"retention": 1}}),
            serde_json::json!({"sweeper": {"interval_seconds": "hourly"}}),
            serde_json::json!({"sweepers": {}}),
        ] {
            assert!(serde_json::from_value::<AuthSettings>(unknown).is_err());
        }
    }
}
