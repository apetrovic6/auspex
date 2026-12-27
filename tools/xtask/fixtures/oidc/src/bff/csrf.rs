//! CSRF protection for the BFF's POST endpoints.
//!
//! Two checks, tried in order:
//!
//! 1. `Sec-Fetch-Site: same-origin` — the Fetch Metadata header modern browsers send. It
//!    cannot be forged by a cross-site request because the browser controls it.
//! 2. When absent (older browsers, non-browser clients), an `Origin` header that equals the
//!    configured public origin. If neither header is present with a cross-site value, a request
//!    with no `Origin` from a non-browser client is also rejected.
//!
//! Either check passing is enough. A request that fails CSRF gets a 403 with no body.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// axum middleware that checks CSRF on POST requests.
pub async fn csrf_middleware(
    State(public_origin): State<String>,
    request: Request,
    next: Next,
) -> Response {
    if same_origin(request.headers(), &public_origin) {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// Whether a request with `headers` comes from `public_origin`: the rule [`csrf_middleware`]
/// applies, for a caller that is not a route layer.
///
/// `public_origin` is an ASCII-serialized origin, as `url::Url::origin().ascii_serialization()`
/// gives it, with no trailing slash.
///
/// `Sec-Fetch-Site` decides when present, and only `same-origin` passes: `same-site` (a sibling
/// subdomain), `cross-site` and `none` all fail, whatever `Origin` says. Without it, `Origin`
/// must equal `public_origin` exactly; `null`, another origin, or no `Origin` fails. Nothing
/// read from forwarded headers or the request URI takes part (ADR 0029).
#[must_use]
pub fn same_origin(headers: &HeaderMap, public_origin: &str) -> bool {
    // 1. Fetch Metadata: `Sec-Fetch-Site: same-origin` means this is a same-origin request.
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        return site == "same-origin";
    }

    // 2. When absent, check the `Origin` header.
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
        return origin == public_origin;
    }

    // No Sec-Fetch-Site and no Origin: reject.
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers() -> axum::http::HeaderMap {
        axum::http::HeaderMap::new()
    }

    #[test]
    fn same_origin_sec_fetch_site_passes() {
        let mut h = headers();
        h.insert("sec-fetch-site", "same-origin".parse().unwrap());
        let uri = "https://example.com";
        assert!(same_origin(&h, uri));
    }

    #[test]
    fn cross_site_sec_fetch_site_fails() {
        let mut h = headers();
        h.insert("sec-fetch-site", "cross-site".parse().unwrap());
        let uri = "https://example.com";
        assert!(!same_origin(&h, uri));
    }

    #[test]
    fn matching_origin_passes_when_no_sec_fetch_site() {
        let mut h = headers();
        h.insert("origin", "https://example.com".parse().unwrap());
        let uri = "https://example.com";
        assert!(same_origin(&h, uri));
    }

    #[test]
    fn foreign_origin_fails() {
        let mut h = headers();
        h.insert("origin", "https://evil.com".parse().unwrap());
        let uri = "https://example.com";
        assert!(!same_origin(&h, uri));
    }

    #[test]
    fn neither_header_fails() {
        let h = headers();
        let uri = "https://example.com";
        assert!(!same_origin(&h, uri));
    }

    #[test]
    fn cross_site_sec_fetch_wins_over_good_origin() {
        let mut h = headers();
        h.insert("sec-fetch-site", "cross-site".parse().unwrap());
        h.insert("origin", "https://example.com".parse().unwrap());
        let uri = "https://example.com";
        assert!(!same_origin(&h, uri));
    }

    /// The whole table design §11 W1 names, against the public function another crate calls.
    #[test]
    fn same_origin_table() {
        // (the request's headers, whether it passes, what the case is)
        type Case = (&'static [(&'static str, &'static str)], bool, &'static str);
        let public = "https://app.example.com";
        let cases: &[Case] = &[
            (&[("sec-fetch-site", "same-origin")], true, "same-origin"),
            (
                &[
                    ("sec-fetch-site", "same-origin"),
                    ("origin", "https://evil.example"),
                ],
                true,
                "fetch metadata decides when present",
            ),
            (
                &[("sec-fetch-site", "same-site")],
                false,
                "a sibling subdomain",
            ),
            (&[("sec-fetch-site", "cross-site")], false, "cross-site"),
            (
                &[("sec-fetch-site", "none")],
                false,
                "a user-initiated navigation",
            ),
            (
                &[
                    ("sec-fetch-site", "same-site"),
                    ("origin", "https://app.example.com"),
                ],
                false,
                "same-site with a good Origin",
            ),
            (
                &[("sec-fetch-site", "SAME-ORIGIN")],
                false,
                "the value is case-sensitive",
            ),
            (
                &[("origin", "https://app.example.com")],
                true,
                "the Origin fallback",
            ),
            (
                &[("origin", "https://evil.example")],
                false,
                "a foreign Origin",
            ),
            (&[("origin", "null")], false, "an opaque Origin"),
            (
                &[("origin", "https://app.example.com/")],
                false,
                "an Origin is never a URL",
            ),
            (
                &[("origin", "http://app.example.com")],
                false,
                "another scheme",
            ),
            (
                &[("origin", "https://app.example.com:444")],
                false,
                "another port",
            ),
            (
                &[("referer", "https://app.example.com/")],
                false,
                "Referer is not read",
            ),
            (&[], false, "neither header"),
        ];
        for (fields, expected, what) in cases {
            let mut h = headers();
            for (name, value) in *fields {
                h.insert(*name, value.parse().unwrap());
            }
            assert_eq!(same_origin(&h, public), *expected, "{what}");
        }
    }
}
