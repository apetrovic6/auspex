//! The sole address identity contract, independent of database locale.
//!
//! Store this canonical value, compare it with plain SQL equality, and use it for admission.
//! In particular, U+0130 lowercases to `i` plus a combining dot, not ASCII `i` as some database
//! locales decide. Compatibility spellings that NFKC folds must instead share one identity.

use unicode_normalization::UnicodeNormalization as _;

/// Maximum raw bytes, checked before trimming, allocation or Unicode processing.
pub const MAX_RAW_BYTES: usize = 320;
/// Maximum bytes in the local part (RFC 5321 §4.5.3.1.1).
pub const MAX_LOCAL_BYTES: usize = 64;
/// Maximum bytes in one domain label (RFC 1035 §2.3.4).
pub const MAX_LABEL_BYTES: usize = 63;
/// Maximum bytes in the final canonical address (RFC 5321 §4.5.3.1.3).
pub const MAX_CANONICAL_BYTES: usize = 254;

/// The length and label shape `lettre::Address` accepts, checked here so a value the store keeps
/// is one the sender can deliver to.
///
/// The domain is measured after IDNA, as `lettre::Address` measures it: a Unicode label can
/// have a longer ASCII form. A label starts and ends with a letter or digit, which is what
/// `email_address` enforces and covers the leading/trailing `-` case.
fn within_smtp_limits(local: &str, domain: &str) -> bool {
    if local.len() > MAX_LOCAL_BYTES {
        return false;
    }
    let Ok(ascii_domain) = idna::domain_to_ascii(domain) else {
        return false;
    };
    if local.len() + 1 + ascii_domain.len() > MAX_CANONICAL_BYTES {
        return false;
    }
    ascii_domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= MAX_LABEL_BYTES
            && label
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_alphanumeric())
            && label
                .chars()
                .last()
                .is_some_and(|character| character.is_ascii_alphanumeric())
    })
}

fn collect_bounded(chars: impl Iterator<Item = char>, cap: usize) -> Result<String, InvalidEmail> {
    let mut value = String::with_capacity(cap.min(MAX_RAW_BYTES));
    for character in chars {
        if value.len() + character.len_utf8() > cap {
            return Err(InvalidEmail);
        }
        value.push(character);
    }
    Ok(value)
}

/// An immutable address. Every construction uses [`canonicalize`].
#[derive(Debug, PartialEq, Eq)]
pub struct CanonicalEmail(String);

impl CanonicalEmail {
    /// The exact value stored in the unique email column and used by the limiter.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An address is not usable after canonicalisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("that is not an email address")]
pub struct InvalidEmail;

/// Trim, apply Unicode NFKC, full Unicode lowercase, then NFKC again, and validate.
///
/// The final normalization closes decompositions introduced by lowercase (for example J plus
/// caron), so stored/mailed values can be submitted again without selecting another identity.
/// Full casefold is deliberately not used: final sigma and sharp s keep lowercase semantics.
/// This accepts unquoted Unicode addresses, not the full RFC mailbox grammar. Mail verification
/// proves deliverability. Length and syntax are checked after the complete transformation.
///
/// # Errors
/// [`InvalidEmail`] for malformed or overlong canonical addresses.
pub fn canonicalize(raw: &str) -> Result<CanonicalEmail, InvalidEmail> {
    if raw.len() > MAX_RAW_BYTES {
        return Err(InvalidEmail);
    }
    // Bound intermediate expansion as well as output. Lowercasing at most 1024 bytes is small;
    // attacker-sized NFKC expansion never gets allocated or processed on an async worker.
    let normalized = collect_bounded(raw.trim().nfkc(), 1024)?;
    let value = collect_bounded(normalized.to_lowercase().nfkc(), MAX_CANONICAL_BYTES)?;
    let valid = value.len() <= MAX_CANONICAL_BYTES
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
        && !value.contains(['<', '>', '(', ')', ':', ',', ';', '[', ']', '\\', '"'])
        && value.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && !local.starts_with('.')
                && !local.ends_with('.')
                && !local.contains("..")
                && !domain.contains('@')
                && domain.contains('.')
                && within_smtp_limits(local, domain)
        });
    if valid {
        Ok(CanonicalEmail(value))
    } else {
        Err(InvalidEmail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_identity_uses_nfkc_lowercase_nfkc_not_database_lowercase_or_casefold() {
        assert_eq!(
            canonicalize("  ＯＷＮＥＲ＠Ｅｘａｍｐｌｅ．ＣＯＭ  ")
                .unwrap()
                .as_str(),
            "owner@example.com"
        );
        assert_eq!(
            canonicalize("İ@example.com").unwrap(),
            canonicalize("i\u{0307}@example.com").unwrap()
        );
        assert_ne!(
            canonicalize("İ@example.com").unwrap(),
            canonicalize("i@example.com").unwrap()
        );
        // Full-string lowercase has contextual final sigma; per-character folding does not.
        assert_eq!(
            canonicalize("ΟΣ@example.com").unwrap().as_str(),
            "ος@example.com"
        );
        assert_ne!(
            canonicalize("ΟΣ@example.com").unwrap(),
            canonicalize("οσ@example.com").unwrap()
        );
        assert_eq!(
            canonicalize("é@example.com").unwrap(),
            canonicalize("e\u{0301}@example.com").unwrap()
        );
        assert_eq!(
            canonicalize("J\u{030c}@example.com").unwrap(),
            canonicalize("\u{01f0}@example.com").unwrap()
        );
        assert_eq!(
            canonicalize("ẞ@example.com").unwrap(),
            canonicalize("ß@example.com").unwrap()
        );
        assert_ne!(
            canonicalize("ß@example.com").unwrap(),
            canonicalize("ss@example.com").unwrap()
        );
    }

    #[test]
    fn canonicalisation_is_a_fixed_point_for_tricky_inputs() {
        for raw in [
            "J\u{030c}@example.com",
            "\u{01f0}@example.com",
            "É@example.com",
            "E\u{0301}@example.com",
            "é@example.com",
            "e\u{0301}@example.com",
            "  ＯＷＮＥＲ＠Ｅｘａｍｐｌｅ．ＣＯＭ  ",
            "İ@example.com",
            "i\u{0307}@example.com",
            "ΟΣ@example.com",
            "οσ@example.com",
            "ος@example.com",
            "ẞ@example.com",
            "ß@example.com",
            "straße@example.com",
            "STRASSE@example.com",
        ] {
            let once = canonicalize(raw).unwrap();
            let twice = canonicalize(once.as_str()).unwrap();
            assert_eq!(once, twice, "canonical value was not stable for {raw:?}");
        }
    }

    #[test]
    fn only_addresses_valid_after_canonicalisation_are_accepted() {
        for raw in [
            "",
            "not-an-address",
            "a@@example.com",
            "a@.com",
            "a@example..com",
            "a b@example.com",
            "a\0@example.com",
            "a\u{2002}b@example.com",
            "＜a＞@example.com",
        ] {
            assert!(canonicalize(raw).is_err(), "accepted {raw:?}");
        }
        assert!(canonicalize(&format!("{}@example.com", "x".repeat(243))).is_err());
        // Compatibility characters within the raw-input budget still normalize normally.
        assert!(canonicalize(&format!("{}@example.com", "ｘ".repeat(20))).is_ok());
    }

    #[test]
    fn rfc_5321_limits_are_enforced_at_each_boundary() {
        let domain = "example.com";
        assert!(canonicalize(&format!("{}@{domain}", "a".repeat(64))).is_ok());
        assert!(canonicalize(&format!("{}@{domain}", "a".repeat(65))).is_err());

        let label = "a".repeat(63);
        assert!(canonicalize(&format!("owner@{label}.com")).is_ok());
        assert!(canonicalize(&format!("owner@{}.com", "a".repeat(64))).is_err());
        for bad_label in [
            format!("-{}", "a".repeat(62)),
            format!("{}-", "a".repeat(62)),
        ] {
            assert!(
                canonicalize(&format!("owner@{bad_label}.com")).is_err(),
                "accepted label {bad_label:?}"
            );
        }

        // 64-byte local part plus a 189-byte domain (63 + 63 + 61 labels) is exactly 254.
        let local = "a".repeat(64);
        let domain_254 = format!("{}.{}.{}", "b".repeat(63), "c".repeat(63), "d".repeat(61));
        let at_limit = format!("{local}@{domain_254}");
        assert_eq!(at_limit.len(), MAX_CANONICAL_BYTES);
        assert!(canonicalize(&at_limit).is_ok());
        let over = at_limit.replacen(&"d".repeat(61), &"d".repeat(62), 1);
        assert_eq!(over.len(), MAX_CANONICAL_BYTES + 1);
        assert!(canonicalize(&over).is_err());
    }

    #[test]
    fn a_domain_label_that_only_grows_under_idna_is_refused() {
        // Each "ü" is two UTF-8 bytes but contributes several punycode bytes; the sender measures
        // the ASCII form. The raw address is still inside MAX_RAW_BYTES.
        let long = "ü".repeat(100);
        assert!(
            canonicalize(&format!("owner@{long}.example")).is_err(),
            "accepted a label whose ASCII form exceeds 63 bytes"
        );
    }

    #[test]
    fn raw_size_is_checked_before_trimming_or_expansion() {
        let address = "owner@example.com";
        let at_limit = format!("{address}{}", " ".repeat(MAX_RAW_BYTES - address.len()));
        assert!(canonicalize(&at_limit).is_ok());
        assert!(canonicalize(&(at_limit + " ")).is_err());
        assert!(canonicalize(&format!("{}@example.com", "\u{fdfa}".repeat(100))).is_err());
    }
}
