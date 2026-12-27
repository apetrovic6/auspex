//! The browser's half of an issuer that serves its own sign-in pages (`--web`, ADR 0031).
//!
//! Primitives only: the service's `src/auth/web.rs` holds the routes and calls the same `Auth`
//! methods the RPCs do, so a page is a thin layer over them. What is here has no account in it:
//!
//! - [`cookies`] and [`csrf`]: ADR 0029's sealed `__Host-session` cookie and its CSRF rule,
//!   re-exported from `oidc::bff` so an issuer's web session and an OIDC `--web` one are the same
//!   cookie, byte for byte, checked by the same function. The cookie seals this issuer's own
//!   opaque refresh token; an access token never goes into one.
//! - [`html`]: a single-pass template renderer that escapes every value it is given.
//! - [`locale`]: the `Accept-Language` preferences, bounded, for `i18n::negotiate`.
//! - [`headers`]: the security headers every page and JSON answer carries, and the page's
//!   [`headers::Csp`].

pub use oidc::bff::{cookies, csrf};

pub mod headers;
pub mod html;
pub mod locale;
