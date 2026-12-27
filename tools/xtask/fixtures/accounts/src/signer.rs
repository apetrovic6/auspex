//! The token issuer: ES256 access JWTs, the JWKS document, and the verifier for both.
//!
//! ES256 rather than fishing's HS256 (ADR 0031). `crates/oidc` refuses HMAC on purpose — with a
//! public JWK as the "secret", HMAC is the classic key-confusion attack — and a symmetric key
//! would let every service that verifies a token also mint one. With a key pair, other services
//! verify from the published JWKS and cannot sign, and rotation is the JWKS cache `crates/oidc`
//! already has. ES256 rather than `EdDSA` or RS256: RSA is large and buys nothing here, and ES256
//! is the most widely supported JOSE public-key algorithm should anything outside Rust ever
//! verify one.
//!
//! # What a token carries
//!
//! `iss` (the public URL), `aud`, `sub` (the user's id), `iat`, `exp` and `jti`, and a `kid`
//! header that is the key's RFC 7638 thumbprint — derived, never configured, so a `kid` cannot
//! name the wrong key. No email, name or role: roles arrive with RT-62, which decides whether they
//! ride in the token.

use std::fmt;
use std::sync::Arc;

use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use chrono::{DateTime, Utc};
use identity::VerifyCredential;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
use serde_json::{Value, json};

use crate::settings::{AuthSettings, invalid};

/// The one algorithm this issuer signs with, as `oidc::AlgorithmSet` spells it.
pub const ALGORITHM_NAME: &str = "ES256";

/// The DER prefix of a P-256 `SubjectPublicKeyInfo`: SEQUENCE, the `id-ecPublicKey` and
/// `prime256v1` OIDs, and the BIT STRING header for a 65-byte uncompressed point.
///
/// Matching it byte for byte is the whole parse. A P-256 public key in SPKI form has exactly
/// one encoding, so anything else — another curve, a compressed point, an RSA key — is
/// refused by being different, with no ASN.1 parser to get wrong.
const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

/// A freshly minted access token, and what a client is told about its life.
#[derive(Clone)]
pub struct AccessToken {
    /// The compact JWS.
    pub token: String,
    /// Seconds until `exp`, for the response's `expires_in`.
    pub expires_in: i64,
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccessToken")
            .field("token", &"[REDACTED]")
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// A public key this issuer publishes: its JWK coordinates and its thumbprint.
#[derive(Clone, PartialEq, Eq)]
struct PublicKey {
    kid: String,
    x: String,
    y: String,
}

impl PublicKey {
    /// From a 65-byte uncompressed point, `04 || x || y`.
    fn from_point(point: &[u8]) -> Option<Self> {
        if point.len() != 65 || point[0] != 0x04 {
            return None;
        }
        let x = crate::b64url(&point[1..33]);
        let y = crate::b64url(&point[33..]);
        let kid = thumbprint(&[("crv", "P-256"), ("kty", "EC"), ("x", &x), ("y", &y)]);
        Some(Self { kid, x, y })
    }

    fn jwk(&self) -> Value {
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": self.x,
            "y": self.y,
            "kid": self.kid,
            "use": "sig",
            "alg": ALGORITHM_NAME,
        })
    }
}

/// RFC 7638: the SHA-256 of the key's required members, as JSON with the members in
/// lexicographic order and no whitespace, base64url-encoded.
///
/// Takes the members rather than a key so the RFC's own example (an RSA key, §3.1) can test it.
/// Every value here is base64url or a fixed name, so none needs JSON escaping, but it is
/// escaped anyway by `serde_json`, which is what the RFC's "JSON string" means.
fn thumbprint(members: &[(&str, &str)]) -> String {
    let mut sorted = members.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let body: Vec<String> = sorted
        .iter()
        .map(|(name, value)| {
            format!(
                "{}:{}",
                Value::String((*name).to_owned()),
                Value::String((*value).to_owned())
            )
        })
        .collect();
    crate::b64url(&crate::sha256(format!("{{{}}}", body.join(",")).as_bytes()))
}

/// The DER inside a PEM block whose label is exactly `label`, or `None`.
///
/// Strict on purpose: one block, the label asked for, base64 that decodes. `openssl genpkey`
/// writes `PRIVATE KEY` (PKCS#8); an `EC PRIVATE KEY` (SEC1) is a different format and is
/// refused by its label rather than half-understood.
fn pem_body(text: &str, label: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let text = text.trim();
    let inner = text.strip_prefix(&begin)?.strip_suffix(&end)?;
    if inner.contains("-----") {
        return None;
    }
    let joined: String = inner.split_whitespace().collect();
    base64::engine::general_purpose::STANDARD
        .decode(joined)
        .ok()
        .filter(|der| !der.is_empty())
}

/// The point of a P-256 public key PEM, or `None` when it is anything else.
fn public_point(pem: &str) -> Option<Vec<u8>> {
    let der = pem_body(pem, "PUBLIC KEY")?;
    let point = der.strip_prefix(&P256_SPKI_PREFIX[..])?;
    (point.len() == 65).then(|| point.to_vec())
}

/// The issuer: signs access tokens, publishes its keys, and verifies what it signed.
///
/// Built once at startup from [`AuthSettings`] and shared. Cheap to clone.
#[derive(Clone)]
pub struct Issuer {
    inner: Arc<Inner>,
}

struct Inner {
    encoding: EncodingKey,
    kid: String,
    issuer: String,
    audience: String,
    access_ttl: chrono::Duration,
    jwks: Value,
    verifier: Arc<oidc::Verifier>,
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    aud: &'a str,
    sub: &'a str,
    iat: i64,
    exp: i64,
    jti: String,
}

impl Issuer {
    /// Build the issuer from validated settings.
    ///
    /// # Errors
    ///
    /// [`settings::Error::Invalid`] naming the field for a lifetime [`AuthSettings::validate`] would
    /// refuse (each cap included); naming `auth.issuer.signing_key` for a key that is missing,
    /// not a PKCS#8 PEM, or not P-256; naming `auth.issuer.published_keys[i]` for a published
    /// key that is not a P-256 public PEM; and the issuer-URL errors of
    /// [`AuthSettings::issuer_config`]. No message quotes the key.
    pub fn from_settings(settings: &AuthSettings) -> Result<Self, ::settings::Error> {
        // The lifetime rules too, not only in `AuthSettings::validate`: an issuer built from settings
        // some other way must not mint a token that outlives the caps (re-review N4 of #109), and an
        // access token cannot be revoked, so its cap is the bound on every revocation.
        settings.validate_lifetimes()?;
        let config = settings.issuer_config()?;
        let pem = settings.issuer.signing_key.expose();
        if pem.trim().is_empty() {
            return Err(invalid(
                "auth.issuer.signing_key is unset — supply a PKCS#8 PEM P-256 private key through \
                 APP__AUTH__ISSUER__SIGNING_KEY_FILE (generate one with `openssl genpkey \
                 -algorithm EC -pkeyopt ec_paramgen_curve:P-256`). Never commit it"
                    .to_owned(),
            ));
        }
        let der = pem_body(pem, "PRIVATE KEY").ok_or_else(|| {
            invalid(
                "auth.issuer.signing_key is not a PKCS#8 PEM (`-----BEGIN PRIVATE KEY-----`, as \
                 `openssl genpkey` writes it)"
                    .to_owned(),
            )
        })?;
        // The curve check: aws-lc-rs refuses a PKCS#8 key that is not on the curve the
        // algorithm names, so a P-384 or an RSA key fails here and not at the first sign-in.
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der).map_err(|_| {
                invalid("auth.issuer.signing_key is not a P-256 private key".to_owned())
            })?;
        let signing = PublicKey::from_point(pair.public_key().as_ref()).ok_or_else(|| {
            invalid("auth.issuer.signing_key has no usable public point".to_owned())
        })?;
        let encoding = EncodingKey::from_ec_der(&der);

        let mut published = vec![signing.clone()];
        for (index, pem) in settings.issuer.published_keys.iter().enumerate() {
            let key = public_point(pem)
                .and_then(|point| PublicKey::from_point(&point))
                .ok_or_else(|| {
                    invalid(format!(
                        "auth.issuer.published_keys[{index}] is not a P-256 public key PEM \
                         (`-----BEGIN PUBLIC KEY-----`)"
                    ))
                })?;
            // The same key listed twice — the signing key also left in `published_keys`
            // mid-rotation — is one key: a `kid` is the key's thumbprint, so equal `kid`s are
            // equal keys. Published twice it would be an ambiguous `kid`, which the verifier
            // trusts for neither.
            if !published.contains(&key) {
                published.push(key);
            }
        }
        let jwks = json!({ "keys": published.iter().map(PublicKey::jwk).collect::<Vec<_>>() });
        let verifier = oidc::Verifier::local(&config, &jwks)
            .map_err(|error| invalid(format!("auth.issuer: {error}")))?;

        Ok(Self {
            inner: Arc::new(Inner {
                encoding,
                kid: signing.kid,
                issuer: config.issuer,
                audience: config.audience,
                access_ttl: settings.lifetimes().access,
                jwks,
                verifier: Arc::new(verifier),
            }),
        })
    }

    /// Mint an access token for `subject`, valid from `now` for the access TTL.
    ///
    /// # Errors
    ///
    /// Returns an error if signing fails, which with a key that loaded it does not.
    pub fn mint(&self, subject: &str, now: DateTime<Utc>) -> Result<AccessToken, SignError> {
        let inner = &self.inner;
        let iat = now.timestamp();
        let claims = Claims {
            iss: &inner.issuer,
            aud: &inner.audience,
            sub: subject,
            iat,
            exp: iat + inner.access_ttl.num_seconds(),
            jti: uuid::Uuid::new_v4().to_string(),
        };
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(inner.kid.clone());
        let token =
            jsonwebtoken::encode(&header, &claims, &inner.encoding).map_err(|_| SignError)?;
        Ok(AccessToken {
            token,
            expires_in: inner.access_ttl.num_seconds(),
        })
    }

    /// The body of `GET /.well-known/jwks.json`: the signing key and every published key.
    ///
    /// Public material only. There is no `openid-configuration` beside it: that document
    /// declares an `OpenID` provider, and claiming to be one this is not is a lie third-party
    /// tooling would act on (ADR 0031).
    #[must_use]
    pub fn jwks(&self) -> &Value {
        &self.inner.jwks
    }

    /// The `kid` this issuer signs with.
    #[must_use]
    pub fn kid(&self) -> &str {
        &self.inner.kid
    }

    /// The verifier for this issuer's tokens, as the identity seam wants it.
    ///
    /// `oidc::Verifier::local` over [`Self::jwks`]: every check `crates/oidc` makes of a
    /// provider's token it makes of these, and it never does network I/O.
    #[must_use]
    pub fn verifier(&self) -> Arc<dyn VerifyCredential> {
        Arc::clone(&self.inner.verifier) as Arc<dyn VerifyCredential>
    }
}

impl fmt::Debug for Issuer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Issuer")
            .field("kid", &self.inner.kid)
            .field("issuer", &self.inner.issuer)
            .finish_non_exhaustive()
    }
}

/// Signing failed. Carries nothing: `jsonwebtoken`'s message is not repeated, as in `oidc`.
#[derive(Debug, thiserror::Error)]
#[error("could not sign the access token")]
pub struct SignError;

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::settings::{IssuerSettings, SigningKeySetting};
    use crate::testing;

    fn issuer() -> Issuer {
        Issuer::from_settings(&testing::settings()).expect("the test settings build an issuer")
    }

    /// The subject `token` authenticates as, through `identity`'s own layer — the path every
    /// handler's `ctx.principal()?` reads — or `None`.
    async fn verify(issuer: &Issuer, token: &str) -> Option<String> {
        testing::subject_through_the_seam(issuer.verifier(), token).await
    }

    #[test]
    fn the_thumbprint_is_rfc_7638s_own_example() {
        // RFC 7638 §3.1, the RSA key and the thumbprint the RFC computes for it.
        let n = "0vx7agoebGcQSuuPiLJXZptN9nndrQmbXEps2aiAFbWhM78LhWx4cbbfAAtVT86zwu1RK7aPFFxuhDR1L6tSoc_BJECPebWKRXjBZCiFV4n3oknjhMstn64tZ_2W-5JsGY4Hc5n9yBXArwl93lqt7_RN5w6Cf0h4QyQ5v-65YGjQR0_FDW2QvzqY368QQMicAtaSqzs8KJZgnYb9c7d0zgdAZHzu6qMQvRL5hajrn1n91CbOpbISD08qNLyrdkt-bFTWhAI4vMQFh6WeZu0fM4lFd2NcRwr3XPksINHaQ-G_xBniIqbw0Ls1jF44-csFCur-kEgU8awapJzKnqDKgw";
        assert_eq!(
            thumbprint(&[("kty", "RSA"), ("n", n), ("e", "AQAB")]),
            "NzbLsXh8uDCcd-6MNwXF4W_7noWXFZAfHkxZsRGC9Xs"
        );
    }

    #[test]
    fn the_kid_is_derived_from_the_key_and_published() {
        let issuer = issuer();
        let keys = issuer.jwks()["keys"].as_array().expect("a key array");
        assert_eq!(keys.len(), 1);
        let jwk = &keys[0];
        assert_eq!(jwk["kid"], issuer.kid());
        assert_eq!(jwk["kty"], "EC");
        assert_eq!(jwk["crv"], "P-256");
        assert_eq!(jwk["alg"], "ES256");
        assert_eq!(jwk["use"], "sig");
        let x = jwk["x"].as_str().expect("x");
        let y = jwk["y"].as_str().expect("y");
        assert_eq!(
            issuer.kid(),
            thumbprint(&[("kty", "EC"), ("crv", "P-256"), ("x", x), ("y", y)])
        );
        // Public material only: no private scalar, and the PEM's base64 appears nowhere.
        assert!(jwk.get("d").is_none());
    }

    #[tokio::test]
    async fn a_minted_token_verifies_through_the_identity_seam() {
        let issuer = issuer();
        let user = uuid::Uuid::now_v7().to_string();
        let token = issuer.mint(&user, Utc::now()).expect("minted");
        assert_eq!(token.expires_in, 900);
        assert_eq!(
            verify(&issuer, &token.token).await.expect("its own token"),
            user
        );
    }

    #[tokio::test]
    async fn a_minted_token_carries_the_claims_adr_0031_lists_and_no_others() {
        let issuer = issuer();
        let now = Utc::now();
        let token = issuer.mint("user-1", now).expect("minted").token;
        let header = jsonwebtoken::decode_header(&token).expect("a JWS");
        assert_eq!(header.alg, Algorithm::ES256);
        assert_eq!(header.kid.as_deref(), Some(issuer.kid()));
        let payload = token.split('.').nth(1).expect("a payload");
        let payload: Value = {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .expect("base64url");
            serde_json::from_slice(&bytes).expect("JSON")
        };
        let mut names: Vec<&str> = payload
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["aud", "exp", "iat", "iss", "jti", "sub"]);
        assert_eq!(payload["iss"], testing::PUBLIC_URL);
        assert_eq!(payload["aud"], testing::PUBLIC_URL);
        assert_eq!(payload["exp"], now.timestamp() + 900);
    }

    #[tokio::test]
    async fn an_expired_token_is_refused() {
        let issuer = issuer();
        // Past the access TTL and the verifier's 30 s leeway.
        let then = Utc::now() - Duration::seconds(900 + 31);
        let token = issuer.mint("user-1", then).expect("minted").token;
        assert_eq!(verify(&issuer, &token).await, None);
    }

    #[tokio::test]
    async fn a_token_from_another_key_is_refused() {
        let ours = issuer();
        let theirs = Issuer::from_settings(&AuthSettings {
            issuer: IssuerSettings {
                signing_key: SigningKeySetting::new(testing::SIGNING_KEY_B_PEM.to_owned()),
                published_keys: Vec::new(),
            },
            ..testing::settings()
        })
        .expect("key B");
        let token = theirs.mint("intruder", Utc::now()).expect("minted").token;
        assert_eq!(verify(&ours, &token).await, None);
    }

    #[tokio::test]
    async fn rotation_step_two_accepts_tokens_from_the_old_key() {
        // ADR 0031's rotation: key B signs now, A's public half is published. A token A signed
        // before the switch still verifies; B's is the one minted.
        let old = issuer();
        let old_token = old.mint("user-1", Utc::now()).expect("minted").token;
        let rotated = Issuer::from_settings(&AuthSettings {
            issuer: IssuerSettings {
                signing_key: SigningKeySetting::new(testing::SIGNING_KEY_B_PEM.to_owned()),
                published_keys: vec![testing::PUBLIC_A_PEM.to_owned()],
            },
            ..testing::settings()
        })
        .expect("rotated");
        assert_eq!(rotated.jwks()["keys"].as_array().map(Vec::len), Some(2));
        assert_ne!(rotated.kid(), old.kid());
        assert_eq!(
            verify(&rotated, &old_token).await.expect("the old key"),
            "user-1"
        );
        let new_token = rotated.mint("user-2", Utc::now()).expect("minted").token;
        assert_eq!(
            verify(&rotated, &new_token).await.expect("the new key"),
            "user-2"
        );
    }

    #[tokio::test]
    async fn the_signing_key_left_in_published_keys_is_published_once_and_still_verifies() {
        let issuer = Issuer::from_settings(&AuthSettings {
            issuer: IssuerSettings {
                published_keys: vec![testing::PUBLIC_A_PEM.to_owned()],
                ..testing::settings().issuer
            },
            ..testing::settings()
        })
        .expect("built");
        assert_eq!(issuer.jwks()["keys"].as_array().map(Vec::len), Some(1));
        let token = issuer.mint("user-1", Utc::now()).expect("minted").token;
        verify(&issuer, &token).await.expect("not an ambiguous kid");
    }

    #[test]
    fn a_sec1_key_is_refused_by_its_label() {
        let sec1 = testing::SIGNING_KEY_A_PEM
            .replace("BEGIN PRIVATE KEY", "BEGIN EC PRIVATE KEY")
            .replace("END PRIVATE KEY", "END EC PRIVATE KEY");
        let error = Issuer::from_settings(&AuthSettings {
            issuer: IssuerSettings {
                signing_key: SigningKeySetting::new(sec1),
                published_keys: Vec::new(),
            },
            ..testing::settings()
        })
        .expect_err("SEC1 is not PKCS#8");
        assert!(error.to_string().contains("PKCS#8"), "{error}");
    }

    #[test]
    fn debug_shows_the_kid_and_never_the_key() {
        let issuer = issuer();
        let debug = format!("{issuer:?}");
        assert!(debug.contains(issuer.kid()));
        assert!(!debug.contains("PRIVATE"));
        let token = issuer.mint("u", Utc::now()).expect("minted");
        assert!(!format!("{token:?}").contains(&token.token));
    }

    #[test]
    fn an_issuer_built_directly_still_enforces_the_lifetime_caps() {
        // Re-review N4 of #109: the caps lived only in `AuthSettings::validate`, so an issuer
        // built straight from settings minted a one-year, unrevocable access token.
        for (access, refresh) in [
            (crate::settings::MAX_ACCESS_TTL_SECONDS + 1, 2_592_000),
            (900, crate::settings::MAX_REFRESH_TTL_SECONDS + 1),
            (365 * 24 * 60 * 60, 400 * 24 * 60 * 60),
            (30, 2_592_000),
        ] {
            let error = Issuer::from_settings(&AuthSettings {
                access_token_ttl_seconds: access,
                refresh_token_ttl_seconds: refresh,
                refresh_grace_seconds: 0,
                ..testing::settings()
            })
            .expect_err("over a cap, or inside the leeway");
            assert!(error.to_string().contains("ttl_seconds"), "{error}");
        }
    }
}
