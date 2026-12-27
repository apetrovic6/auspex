//! Encrypted cookies for the BFF.
//!
//! Two cookies, both AES-256-GCM with a random 12-byte nonce per write:
//!
//! - **Flow cookie** `__Host-login-flow`: `State` + PKCE verifier. `SameSite=Lax`,
//!   `Path=/`, `Max-Age=600`, encrypted. The `__Host-` prefix requires `Secure` and no
//!   `Domain` (RFC 6265bis §5.5.8).
//! - **Session cookie** `__Host-session`: the refresh token — the `IdP`'s, or, on a service that
//!   is its own issuer (`crates/accounts`), the product's own opaque one. `SameSite=Strict`,
//!   `Path=/`, encrypted. No max-age, so it lasts until the browser closes or logout clears it.
//!
//! # Key
//!
//! `auth.cookie_key` is standard padded base64 encoding of 32 random bytes.
//! Generate it with `openssl rand -base64 32`. Missing or invalid keys are rejected
//! as `settings::Error::Invalid` at configuration load.

use std::fmt;

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use axum::http::{HeaderMap, header};
use base64::Engine;
use serde::{Deserialize, Serialize};

/// 32 bytes for AES-256-GCM.
const KEY_LEN: usize = 32;
/// 12 bytes for AES-GCM nonce.
const NONCE_LEN: usize = 12;

/// Secret configuration value containing a standard padded base64 cookie key.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct CookieKeySetting(String);

impl CookieKeySetting {
    /// Wrap configured text, for a caller whose settings type holds the key itself
    /// (`accounts::AuthSettings::cookie_key`).
    #[must_use]
    pub const fn new(text: String) -> Self {
        Self(text)
    }

    /// Decode a configured AES-256-GCM key.
    ///
    /// # Errors
    ///
    /// Rejects missing values, noncanonical standard padded base64, and decoded
    /// values that are not exactly 32 bytes. Errors never include the secret.
    pub fn decode(&self) -> Result<CookieKey, KeyError> {
        if self.0.is_empty() {
            return Err(KeyError::Missing);
        }
        let mut bytes = [0_u8; KEY_LEN + 1];
        let len = base64::engine::general_purpose::STANDARD
            .decode_slice(self.0.as_bytes(), &mut bytes)
            .map_err(|_| KeyError::InvalidEncoding)?;
        if len != KEY_LEN {
            return Err(KeyError::WrongLength);
        }
        let mut key = [0_u8; KEY_LEN];
        key.copy_from_slice(&bytes[..KEY_LEN]);
        Ok(CookieKey(key))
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

/// A 32-byte cookie encryption key.
#[derive(Clone)]
pub struct CookieKey([u8; KEY_LEN]);

impl CookieKey {
    /// For tests: a fixed key derived from a seed byte.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn fixed(seed: u8) -> Self {
        let mut key = [seed; KEY_LEN];
        // Derive a non-trivial key from the seed.
        for (factor, byte) in (1_u8..).zip(key.iter_mut()) {
            *byte = seed.wrapping_mul(factor);
        }
        Self(key)
    }

    fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        let cipher = LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, &self.0).expect("a 32-byte key is valid"),
        );
        let mut nonce = [0_u8; NONCE_LEN];
        aws_lc_rs::rand::fill(&mut nonce).expect("the system CSPRNG is available");
        let mut output = Vec::with_capacity(NONCE_LEN + plaintext.len() + 16);
        output.extend_from_slice(&nonce);
        output.extend_from_slice(plaintext);
        let tag = cipher
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::empty(),
                &mut output[NONCE_LEN..],
            )
            .expect("AES-256-GCM encryption is infallible");
        output.extend_from_slice(tag.as_ref());
        output
    }

    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, OpenError> {
        if sealed.len() < NONCE_LEN + 16 {
            // 16 is the GCM tag size. Anything shorter is not a valid AEAD ciphertext.
            return Err(OpenError::TooShort);
        }
        let (nonce, ciphertext) = sealed.split_at(NONCE_LEN);
        let cipher = LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, &self.0).expect("a 32-byte key is valid"),
        );
        let mut plaintext = ciphertext.to_vec();
        let opened = cipher
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce).map_err(|_| OpenError::Decrypt)?,
                Aad::empty(),
                &mut plaintext,
            )
            .map_err(|_| OpenError::Decrypt)?;
        let len = opened.len();
        plaintext.truncate(len);
        Ok(plaintext)
    }
}

impl fmt::Debug for CookieKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CookieKey([REDACTED])")
    }
}

impl fmt::Display for CookieKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Why the configured cookie key cannot be decoded.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("missing cookie key; generate one with `openssl rand -base64 32`")]
    Missing,
    #[error("cookie key must be standard padded base64 encoding of exactly 32 bytes")]
    InvalidEncoding,
    #[error("cookie key must decode to exactly 32 bytes")]
    WrongLength,
}

/// Why a sealed cookie cannot be opened.
#[derive(Debug)]
pub(crate) enum OpenError {
    TooShort,
    Decrypt,
}

/// A cookie is malformed, cannot be authenticated, or contains an invalid value.
#[derive(Debug, thiserror::Error)]
#[error("invalid encrypted cookie")]
pub struct InvalidCookie;

// -------------------------------------------------------------------------------------------------
// Cookie value types
// -------------------------------------------------------------------------------------------------

/// The encrypted value stored in `__Host-session`.
#[derive(Clone, Serialize, Deserialize)]
pub struct SessionValue {
    /// The refresh token: the OIDC provider's, or the product's own issuer's (`crates/accounts`).
    pub refresh_token: String,
}

// Redacted: the refresh token is the session itself, and a `?session` in a log line must not be
// a usable copy of it (design §3.1: no log yields a usable token). `RefreshToken` and
// `AccessToken` in `crates/accounts` redact theirs the same way.
impl fmt::Debug for SessionValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionValue")
            .field("refresh_token", &"[REDACTED]")
            .finish()
    }
}

impl SessionValue {
    #[must_use]
    pub const fn new(refresh_token: String) -> Self {
        Self { refresh_token }
    }

    /// Encrypt and encode the session value.
    ///
    /// # Panics
    ///
    /// Panics if JSON serialization fails; this value contains only a serializable string.
    #[must_use]
    pub fn to_cookie_value(&self, key: &CookieKey) -> String {
        let json = serde_json::to_vec(self).expect("a SessionValue serialises");
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.seal(&json))
    }

    /// Decode and authenticate a session cookie.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidCookie`] for invalid encoding, failed authentication, or invalid JSON.
    pub fn from_cookie_value(value: &str, key: &CookieKey) -> Result<Self, InvalidCookie> {
        let sealed = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|_| InvalidCookie)?;
        let json = key.open(&sealed).map_err(|_| InvalidCookie)?;
        serde_json::from_slice(&json).map_err(|_| InvalidCookie)
    }

    /// The session a request carries in `__Host-session`, if there is one and it opens with
    /// `key`.
    ///
    /// Reads **every** `Cookie` field: HTTP/2 lets a client send its cookies as several header
    /// fields (RFC 9113 §8.2.3), and reading only the first loses a session that sits in another.
    /// The first `__Host-session` found, in field order, is the one opened, as it was when only
    /// one field was read.
    #[must_use]
    pub fn from_headers(headers: &HeaderMap, key: &CookieKey) -> Option<Self> {
        let value = cookie_value(headers, "__Host-session")?;
        Self::from_cookie_value(value, key).ok()
    }
}

/// The value of the first cookie called `name`, across every `Cookie` header field in order.
///
/// A field that is not visible ASCII is skipped rather than ending the search: it cannot carry a
/// sealed value, which is base64url, and the cookie may still be in a later field.
pub(crate) fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|field| field.to_str().ok())
        .find_map(|field| parse_cookie(field, name))
}

fn parse_cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some(value) = trimmed.strip_prefix(&prefix) {
            return Some(value);
        }
    }
    None
}

/// The encrypted value stored in `__Host-login-flow`.
#[derive(Clone, Serialize, Deserialize)]
pub struct FlowValue {
    /// The `OAuth2` `state` parameter — a random string checked on callback.
    pub state: String,
    /// The PKCE code verifier.
    pub code_verifier: String,
    /// The PKCE code challenge method (S256).
    pub code_challenge_method: String,
}

// Redacted for `SessionValue`'s reason: `state` and the verifier are short-lived, but they are
// what a callback checks, so neither belongs in a log. The method is public.
impl fmt::Debug for FlowValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlowValue")
            .field("state", &"[REDACTED]")
            .field("code_verifier", &"[REDACTED]")
            .field("code_challenge_method", &self.code_challenge_method)
            .finish()
    }
}

impl FlowValue {
    #[must_use]
    pub fn new(state: String, code_verifier: String) -> Self {
        Self {
            state,
            code_verifier,
            code_challenge_method: "S256".to_owned(),
        }
    }

    /// Encrypt and encode the login flow value.
    ///
    /// # Panics
    ///
    /// Panics if JSON serialization fails; this value contains only serializable strings.
    #[must_use]
    pub fn to_cookie_value(&self, key: &CookieKey) -> String {
        let json = serde_json::to_vec(self).expect("a FlowValue serialises");
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.seal(&json))
    }

    /// Decode and authenticate a login flow cookie.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidCookie`] for invalid encoding, failed authentication, or invalid JSON.
    pub fn from_cookie_value(value: &str, key: &CookieKey) -> Result<Self, InvalidCookie> {
        let sealed = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|_| InvalidCookie)?;
        let json = key.open(&sealed).map_err(|_| InvalidCookie)?;
        serde_json::from_slice(&json).map_err(|_| InvalidCookie)
    }
}

// -------------------------------------------------------------------------------------------------
// Cookie setting/clearing helpers
// -------------------------------------------------------------------------------------------------

/// Build a `Set-Cookie` header value for the flow cookie.
pub(crate) fn set_flow_cookie(value: &str, max_age_secs: u64) -> String {
    format!(
        "__Host-login-flow={value}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={max_age_secs}"
    )
}

/// Build a `Set-Cookie` header value to clear the flow cookie.
pub(crate) fn clear_flow_cookie() -> String {
    "__Host-login-flow=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0".to_owned()
}

/// Build a `Set-Cookie` header value for the session cookie.
///
/// Public so a service that is its own issuer sets the same cookie, byte for byte, as the OIDC
/// BFF does (ADR 0029's attributes).
#[must_use]
pub fn set_session_cookie(value: &str) -> String {
    format!("__Host-session={value}; HttpOnly; Secure; SameSite=Strict; Path=/")
}

/// Build a `Set-Cookie` header value to clear the session cookie.
#[must_use]
pub fn clear_session_cookie() -> String {
    "__Host-session=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_decodes_standard_padded_key() {
        let bytes = [0xff_u8; KEY_LEN];
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let setting: CookieKeySetting =
            serde_json::from_value(serde_json::Value::String(encoded)).unwrap();
        assert_eq!(setting.decode().unwrap().0, bytes);
    }

    #[test]
    fn setting_rejects_missing_key() {
        assert!(matches!(
            CookieKeySetting::default().decode(),
            Err(KeyError::Missing)
        ));
    }

    #[test]
    fn setting_rejects_invalid_or_noncanonical_base64() {
        let padded = base64::engine::general_purpose::STANDARD.encode([0xff_u8; KEY_LEN]);
        let unpadded = padded.trim_end_matches('=').to_owned();
        let url_safe = base64::engine::general_purpose::URL_SAFE.encode([0xff_u8; KEY_LEN]);
        let mut noncanonical = padded.clone().into_bytes();
        noncanonical[padded.len() - 2] = b'9';
        let noncanonical = String::from_utf8(noncanonical).unwrap();
        for secret in [
            "not a base64 secret".to_owned(),
            unpadded,
            url_safe,
            noncanonical,
        ] {
            let error = CookieKeySetting(secret.clone()).decode().unwrap_err();
            assert!(matches!(error, KeyError::InvalidEncoding));
            assert!(!error.to_string().contains(&secret));
            assert!(!format!("{error:?}").contains(&secret));
        }
    }

    #[test]
    fn setting_rejects_wrong_decoded_lengths() {
        for len in [0, 1, KEY_LEN - 1, KEY_LEN + 1, KEY_LEN * 2] {
            let encoded = base64::engine::general_purpose::STANDARD.encode(vec![42_u8; len]);
            assert!(
                CookieKeySetting(encoded).decode().is_err(),
                "decoded length {len}"
            );
        }
    }

    #[test]
    fn key_formatting_redacts_secrets() {
        let bytes = [0xff_u8; KEY_LEN];
        let secret = base64::engine::general_purpose::STANDARD.encode(bytes);
        let setting = CookieKeySetting(secret.clone());
        let key = setting.decode().unwrap();
        for formatted in [
            format!("{setting}"),
            format!("{setting:?}"),
            format!("{setting:#?}"),
            format!("{key}"),
            format!("{key:?}"),
            format!("{key:#?}"),
            format!("{:?}", CookieKeySetting::default()),
            format!("{}", CookieKeySetting::default()),
        ] {
            assert!(formatted.contains("[REDACTED]"));
            assert!(!formatted.contains(&secret));
            assert!(!formatted.contains(&format!("{bytes:?}")));
        }
    }

    #[test]
    fn round_trip_session_value() {
        let key = CookieKey::fixed(7);
        let value = SessionValue::new("rt_test_token_123".to_owned());
        let encoded = value.to_cookie_value(&key);
        let decoded = SessionValue::from_cookie_value(&encoded, &key).expect("round trip");
        assert_eq!(decoded.refresh_token, "rt_test_token_123");
    }

    #[test]
    fn round_trip_flow_value() {
        let key = CookieKey::fixed(7);
        let value = FlowValue::new("state_abc".to_owned(), "verifier_xyz".to_owned());
        let encoded = value.to_cookie_value(&key);
        let decoded = FlowValue::from_cookie_value(&encoded, &key).expect("round trip");
        assert_eq!(decoded.state, "state_abc");
        assert_eq!(decoded.code_verifier, "verifier_xyz");
    }

    #[test]
    fn tampered_cookie_fails() {
        let key = CookieKey::fixed(7);
        let value = SessionValue::new("rt_test".to_owned());
        let encoded = value.to_cookie_value(&key);
        let sealed = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .unwrap();
        for index in [0, NONCE_LEN, sealed.len() - 1] {
            let mut tampered = sealed.clone();
            tampered[index] ^= 1;
            assert!(key.open(&tampered).is_err(), "tamper at byte {index}");
            let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(tampered);
            assert!(SessionValue::from_cookie_value(&encoded, &key).is_err());
        }
    }

    #[test]
    fn wrong_key_fails() {
        let key_a = CookieKey::fixed(7);
        let key_b = CookieKey::fixed(42);
        let value = SessionValue::new("rt_test".to_owned());
        let encoded = value.to_cookie_value(&key_a);
        assert!(SessionValue::from_cookie_value(&encoded, &key_b).is_err());
    }

    #[test]
    fn flow_cookie_header_has_correct_attributes() {
        let header = set_flow_cookie("val", 600);
        assert!(header.contains("__Host-login-flow=val"));
        assert!(header.contains("HttpOnly"));
        assert!(header.contains("Secure"));
        assert!(header.contains("SameSite=Lax"));
        assert!(header.contains("Path=/"));
        assert!(header.contains("Max-Age=600"));
    }

    #[test]
    fn session_cookie_header_has_correct_attributes() {
        let header = set_session_cookie("val");
        assert!(header.contains("__Host-session=val"));
        assert!(header.contains("HttpOnly"));
        assert!(header.contains("Secure"));
        assert!(header.contains("SameSite=Strict"));
        assert!(header.contains("Path=/"));
        assert!(!header.contains("Max-Age"), "session cookie has no Max-Age");
    }

    #[test]
    fn clear_flow_cookie() {
        let header = super::clear_flow_cookie();
        assert!(header.contains("Max-Age=0"));
        assert!(header.contains("__Host-login-flow="));
    }

    #[test]
    fn clear_session_cookie() {
        let header = super::clear_session_cookie();
        assert!(header.contains("Max-Age=0"));
        assert!(header.contains("__Host-session="));
    }

    // Moved from `routes.rs` with `parse_cookie`, unchanged.
    #[test]
    fn parse_cookie_extracts_value() {
        assert_eq!(
            parse_cookie("__Host-session=abc123; Path=/", "__Host-session"),
            Some("abc123")
        );
        assert_eq!(
            parse_cookie("a=1; __Host-session=abc123; b=2", "__Host-session"),
            Some("abc123")
        );
        assert_eq!(parse_cookie("a=1; b=2", "__Host-session"), None);
    }

    /// The exact strings, now that another crate builds its cookie with them: a change to an
    /// attribute is a change to ADR 0029's contract for every service that sets it.
    #[test]
    fn the_session_cookie_strings_are_0029s() {
        assert_eq!(
            set_session_cookie("val"),
            "__Host-session=val; HttpOnly; Secure; SameSite=Strict; Path=/"
        );
        assert_eq!(
            super::clear_session_cookie(),
            "__Host-session=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0"
        );
    }

    fn cookie_fields(fields: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for field in fields {
            headers.append(header::COOKIE, field.parse().unwrap());
        }
        headers
    }

    /// W19: over HTTP/2 a browser may send its cookies as several `Cookie` fields.
    #[test]
    fn the_session_is_found_in_a_second_cookie_header() {
        let key = CookieKey::fixed(7);
        let sealed = SessionValue::new("rt_second".to_owned()).to_cookie_value(&key);
        let headers = cookie_fields(&["theme=dark; lang=hr", &format!("__Host-session={sealed}")]);
        let session =
            SessionValue::from_headers(&headers, &key).expect("found in the second field");
        assert_eq!(session.refresh_token, "rt_second");
    }

    #[test]
    fn from_headers_reads_one_field_as_before() {
        let key = CookieKey::fixed(7);
        let sealed = SessionValue::new("rt_one".to_owned()).to_cookie_value(&key);
        let headers = cookie_fields(&[&format!("a=1; __Host-session={sealed}; b=2")]);
        let session = SessionValue::from_headers(&headers, &key).expect("found");
        assert_eq!(session.refresh_token, "rt_one");
        assert!(
            SessionValue::from_headers(&HeaderMap::new(), &key).is_none(),
            "no Cookie field"
        );
        assert!(
            SessionValue::from_headers(&cookie_fields(&["a=1", "b=2"]), &key).is_none(),
            "no session cookie in any field"
        );
    }

    #[test]
    fn from_headers_opens_the_first_session_cookie_only() {
        let key = CookieKey::fixed(7);
        let sealed = SessionValue::new("rt_later".to_owned()).to_cookie_value(&key);
        // The first one found is the one opened, as when one field was read: a later valid one
        // does not rescue an earlier bad one.
        let headers = cookie_fields(&[
            "__Host-session=garbage",
            &format!("__Host-session={sealed}"),
        ]);
        assert!(SessionValue::from_headers(&headers, &key).is_none());
        // A cookie under another key does not open.
        let headers = cookie_fields(&[&format!("__Host-session={sealed}")]);
        assert!(SessionValue::from_headers(&headers, &CookieKey::fixed(42)).is_none());
    }

    #[test]
    fn a_field_that_is_not_visible_ascii_is_skipped() {
        let key = CookieKey::fixed(7);
        let sealed = SessionValue::new("rt_after".to_owned()).to_cookie_value(&key);
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            axum::http::HeaderValue::from_bytes(b"name=\xff").unwrap(),
        );
        headers.append(
            header::COOKIE,
            format!("__Host-session={sealed}").parse().unwrap(),
        );
        let session =
            SessionValue::from_headers(&headers, &key).expect("found after the opaque field");
        assert_eq!(session.refresh_token, "rt_after");
    }

    /// The values a cookie seals never reach a log through `Debug`.
    #[test]
    fn cookie_values_redact_their_secrets_in_debug() {
        let session = SessionValue::new("rt_secret_refresh_token".to_owned());
        let flow = FlowValue::new("state_secret".to_owned(), "verifier_secret".to_owned());
        for formatted in [
            format!("{session:?}"),
            format!("{session:#?}"),
            format!("{flow:?}"),
            format!("{flow:#?}"),
            format!("{:?}", Some(&session)),
        ] {
            assert!(formatted.contains("[REDACTED]"), "{formatted}");
            for secret in ["rt_secret_refresh_token", "state_secret", "verifier_secret"] {
                assert!(!formatted.contains(secret), "{secret} in {formatted}");
            }
        }
        assert!(
            format!("{flow:?}").contains("S256"),
            "the method is not a secret"
        );
    }

    #[test]
    fn a_setting_built_with_new_decodes_as_a_configured_one() {
        let encoded = base64::engine::general_purpose::STANDARD.encode([9_u8; KEY_LEN]);
        let key = CookieKeySetting::new(encoded).decode().expect("32 bytes");
        assert_eq!(key.0, [9_u8; KEY_LEN]);
        assert!(matches!(
            CookieKeySetting::new(String::new()).decode(),
            Err(KeyError::Missing)
        ));
    }

    /// W15: the two cookies are sealed with the same key, so a flow cookie's value replayed as
    /// `__Host-session` must not open as a session. The JSON shapes differ, so it does not.
    #[test]
    fn a_flow_value_does_not_open_as_a_session() {
        let key = CookieKey::fixed(7);
        let flow = FlowValue::new("state".to_owned(), "verifier".to_owned()).to_cookie_value(&key);
        assert!(SessionValue::from_cookie_value(&flow, &key).is_err());
        let headers = cookie_fields(&[&format!("__Host-session={flow}")]);
        assert!(SessionValue::from_headers(&headers, &key).is_none());
        let session = SessionValue::new("rt".to_owned()).to_cookie_value(&key);
        assert!(FlowValue::from_cookie_value(&session, &key).is_err());
    }
}
