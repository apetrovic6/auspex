//! The headers on every `/auth/*` answer.
//!
//! A page gets [`page_headers`]: its [`Csp`], `no-store` (a page can hold a link's token), no
//! `Referer` (so the token cannot leave in one), no framing, no sniffing, its own browsing context
//! group, and the language it is in. A JSON answer gets [`json_headers`]. HSTS is the TLS
//! terminator's, as for the API.

use http::header::{self, HeaderMap, HeaderName, HeaderValue};

/// A page's `Content-Security-Policy`.
///
/// [`Csp::default`] is the policy every page starts from: nothing but this origin's own
/// stylesheet, script and images, forms that post only here, no framing, no `<base>`. A page that
/// needs more says so with [`Csp::allow`] — slice 7 adds Google's origins to the sign-in page
/// **only** — so the token pages keep this exact policy, which no third party can widen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Csp {
    directives: Vec<(&'static str, Vec<&'static str>)>,
}

impl Default for Csp {
    fn default() -> Self {
        Self {
            directives: vec![
                ("default-src", vec!["'none'"]),
                ("style-src", vec!["'self'"]),
                ("script-src", vec!["'self'"]),
                ("img-src", vec!["'self'"]),
                ("form-action", vec!["'self'"]),
                ("frame-ancestors", vec!["'none'"]),
                ("base-uri", vec!["'none'"]),
            ],
        }
    }
}

/// The source that allows nothing, and only stands alone.
const NONE: &str = "'none'";

impl Csp {
    /// This policy, with `source` also allowed for `directive` (added after the others when the
    /// policy has no such directive yet). Both are `'static`: a policy is written in code,
    /// never assembled from a request.
    ///
    /// `'none'` is a list's only member by CSP's grammar, so the first real source replaces it
    /// (`frame-ancestors 'none'` plus `https://x` is `frame-ancestors https://x`, never
    /// `'none' https://x`), and allowing `'none'` itself adds nothing.
    ///
    /// # Panics
    ///
    /// In debug builds, for a directive or source that could end the directive or the policy
    /// (`;`, `,`, whitespace, a control character) or is empty.
    #[must_use]
    pub fn allow(mut self, directive: &'static str, source: &'static str) -> Self {
        debug_assert!(is_token(directive), "a CSP directive name: {directive:?}");
        debug_assert!(is_token(source), "a CSP source: {source:?}");
        if source == NONE {
            return self;
        }
        if let Some((_, sources)) = self
            .directives
            .iter_mut()
            .find(|(name, _)| *name == directive)
        {
            sources.retain(|listed| *listed != NONE);
            if !sources.contains(&source) {
                sources.push(source);
            }
        } else {
            self.directives.push((directive, vec![source]));
        }
        self
    }

    /// The header value.
    #[must_use]
    pub fn value(&self) -> String {
        self.directives
            .iter()
            .map(|(name, sources)| format!("{name} {}", sources.join(" ")))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b';' && b != b',')
}

/// Every page's headers, with `csp` and in language `lang`.
///
/// They are the [`Csp`], `Cache-Control: no-store`, `Referrer-Policy: no-referrer`,
/// `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`,
/// `Cross-Origin-Opener-Policy: same-origin`, and `Content-Language: <lang>` with
/// `Vary: Accept-Language`, since the language came from that header.
///
/// `lang` is the negotiated locale's tag (`i18n`'s, so always well formed); one that is not a
/// language tag is left out of `Content-Language` rather than written into a header.
#[must_use]
pub fn page_headers(csp: &Csp, lang: &str) -> HeaderMap {
    let mut headers = json_headers();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&csp.value()).unwrap_or_else(|_| {
            // Unreachable: every directive and source is a visible-ASCII token. Fail closed.
            HeaderValue::from_static("default-src 'none'")
        }),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    if is_language_tag(lang)
        && let Ok(value) = HeaderValue::from_str(lang)
    {
        headers.insert(header::CONTENT_LANGUAGE, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Language"));
    headers
}

/// A JSON answer's headers (`/auth/session`, `/auth/logout`): `Cache-Control: no-store` and
/// `X-Content-Type-Options: nosniff`.
#[must_use]
pub fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers
}

fn is_language_tag(tag: &str) -> bool {
    (1..=35).contains(&tag.len())
        && tag.split('-').all(|subtag| {
            (1..=8).contains(&subtag.len()) && subtag.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        headers
            .get(name)
            .map(|value| value.to_str().expect("ASCII"))
    }

    #[test]
    fn the_default_policy_is_the_designs() {
        assert_eq!(
            Csp::default().value(),
            "default-src 'none'; style-src 'self'; script-src 'self'; img-src 'self'; \
             form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
        );
    }

    #[test]
    fn allow_widens_one_policy_and_no_other() {
        let login = Csp::default()
            .allow("script-src", "https://accounts.google.com/gsi/client")
            .allow("frame-src", "https://accounts.google.com/gsi/")
            .allow("script-src", "https://accounts.google.com/gsi/client");
        assert_eq!(
            login.value(),
            "default-src 'none'; style-src 'self'; \
             script-src 'self' https://accounts.google.com/gsi/client; img-src 'self'; \
             form-action 'self'; frame-ancestors 'none'; base-uri 'none'; \
             frame-src https://accounts.google.com/gsi/"
        );
        assert_ne!(login, Csp::default());
        assert!(!Csp::default().value().contains("google"));
    }

    #[test]
    fn the_first_real_source_replaces_none() {
        let framed = Csp::default().allow("frame-ancestors", "https://embedder.example");
        assert!(
            framed
                .value()
                .contains("; frame-ancestors https://embedder.example;"),
            "{}",
            framed.value()
        );
        assert!(
            !framed.value().contains("'none' https://"),
            "{}",
            framed.value()
        );
        let open = Csp::default().allow("default-src", "'self'");
        assert!(
            open.value().starts_with("default-src 'self'; "),
            "{}",
            open.value()
        );
        assert_eq!(
            Csp::default().allow("base-uri", "'none'"),
            Csp::default(),
            "allowing 'none' adds nothing"
        );
        assert_eq!(
            Csp::default().allow("object-src", "'none'"),
            Csp::default(),
            "nor a directive of its own"
        );
    }

    #[test]
    #[should_panic(expected = "a CSP source")]
    fn a_source_cannot_end_the_directive() {
        let _ = Csp::default().allow("script-src", "'self'; script-src *");
    }

    #[test]
    fn a_page_carries_every_header() {
        let headers = page_headers(&Csp::default(), "hr");
        assert_eq!(
            get(&headers, "content-security-policy"),
            Some(Csp::default().value().as_str())
        );
        assert_eq!(get(&headers, "cache-control"), Some("no-store"));
        assert_eq!(get(&headers, "referrer-policy"), Some("no-referrer"));
        assert_eq!(get(&headers, "x-content-type-options"), Some("nosniff"));
        assert_eq!(get(&headers, "x-frame-options"), Some("DENY"));
        assert_eq!(
            get(&headers, "cross-origin-opener-policy"),
            Some("same-origin")
        );
        assert_eq!(get(&headers, "content-language"), Some("hr"));
        assert_eq!(get(&headers, "vary"), Some("Accept-Language"));
        assert_eq!(headers.len(), 8, "{headers:?}");
        assert_eq!(
            get(
                &page_headers(&Csp::default(), "zh-Hant-TW"),
                "content-language"
            ),
            Some("zh-Hant-TW")
        );
    }

    #[test]
    fn a_tag_that_is_not_one_is_not_written() {
        for bad in [
            "",
            "hr\r\nSet-Cookie: x=1",
            "hr HR",
            "toolongsubtag",
            "hr-",
            "ž",
        ] {
            let headers = page_headers(&Csp::default(), bad);
            assert_eq!(get(&headers, "content-language"), None, "{bad:?}");
            assert_eq!(get(&headers, "vary"), Some("Accept-Language"));
        }
    }

    #[test]
    fn a_json_answer_is_not_stored_or_sniffed() {
        let headers = json_headers();
        assert_eq!(get(&headers, "cache-control"), Some("no-store"));
        assert_eq!(get(&headers, "x-content-type-options"), Some("nosniff"));
        assert_eq!(headers.len(), 2);
    }
}
