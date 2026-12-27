//! The browser's half of this issuer: its sign-in pages and ADR 0029's session cookie.
//!
//! Written by `cargo xtask add-auth-accounts <service> --web` (design: RT-64 slice 3, ADR 0031).
//! Every route is a thin layer over the same [`Auth`] methods the `auth.v1.AuthService` RPCs
//! call, with the same limiter, so a budget spent here is spent for the RPCs and the reverse.
//! What this layer adds: the caller from the socket and `X-Forwarded-For`, form decoding,
//! sealing and opening `__Host-session`, the answer's status and words, the security headers,
//! and ending the session a sign-in replaces. It never calls the limiter, and reads the store
//! only for the name `POST /auth/session` answers with and for whose session a password change
//! comes from ([`SqlStore::session_owner`], before the budgeted core call).
//!
//! | Route | Calls | Answer |
//! |---|---|---|
//! | `GET /auth/login` | — | the sign-in and registration page |
//! | `POST /auth/password/login` | [`Auth::login`] | 303 `/` with the cookie; 401 page |
//! | `POST /auth/password/register` | [`Auth::register`] | 303 `/auth/login?registered=1`, or `/` with the cookie when verification is off |
//! | `GET /auth/verify-email?token=` | — | the password form, the token hidden |
//! | `POST /auth/verify-email` | [`Auth::verify_email`] | 303 `/` with the cookie; 401 page |
//! | `GET /auth/password/forgot` | — | the address form; `?sent=1` adds the fixed "if an account exists" notice |
//! | `POST /auth/password/forgot` | [`Auth::request_reset`] | 303 `/auth/password/forgot?sent=1` for every address |
//! | `GET /auth/password/reset?token=` | — | the new-password form, the token hidden |
//! | `POST /auth/password/reset` | [`Auth::complete_reset`] | 303 `/auth/login?reset=1`, no cookie; 401 invalid-link page |
//! | `GET /auth/password/change` | — | the change form |
//! | `POST /auth/password/change` | [`SqlStore::session_owner`], [`Auth::change_password`] | 303 `/?changed=1` with the fresh family's cookie; 401 without a live session |
//! | `POST /auth/session` | [`Auth::refresh`] | `{access_token, expires_in, name}`, the rotated cookie |
//! | `POST /auth/logout` | [`Auth::logout`] | `{"end_session_endpoint":null}`, the cookie cleared |
//! | `GET /auth/assets/*` | — | `auth.css`, `strip-token.js` |
//!
//! Every `POST` passes ADR 0029's CSRF rule first (`Sec-Fetch-Site: same-origin`, or an `Origin`
//! equal to `public_url`'s), or is 403 with no body. No `GET` reads or writes anything, so a
//! mail scanner that follows a link spends nothing. There is no `next` parameter: every success
//! goes to a fixed path. A refresh token never appears in a body: it travels sealed in the
//! cookie, which page script cannot read. A link's token is written back only into its own
//! page's hidden input, and only when it has a link token's shape.

use std::net::SocketAddr;
use std::sync::Arc;

use accounts::Session;
use accounts::refresh::TokenHash;
use accounts::web::cookies::{self, CookieKey, SessionValue};
use accounts::web::headers::{self, Csp};
use accounts::web::html::Html;
use axum::extract::rejection::FormRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Form, Json, Router, middleware};
use chrono::Utc;
use i18n::{Key, Locale};
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};

use super::Accounts;
use super::pages::{self, ChangePage, Field, FormError, LoginPage};
use super::service::{Auth, AuthError, Caller, InvalidInput, Refusal, Registration};
use super::store::SqlStore;

/// The largest form body read, in bytes: every field the core accepts fits many times over.
pub const BODY_LIMIT: usize = 16 * 1024;

/// The longest link token a page echoes back into its form: a real one is 43 bytes of base64url.
const MAX_LINK_TOKEN: usize = 64;

/// What every route shares.
struct Web {
    auth: Auth,
    store: SqlStore,
    cookie_key: CookieKey,
    /// How long a reset link works, in whole minutes, as the forgot page says.
    reset_minutes: i64,
}

/// The `/auth/*` routes, for `startup::build_router` to merge beside the JWKS.
///
/// Built over its own [`Auth`] on the same pool and a clone of the same [`Accounts`], whose
/// limiter is shared, so the RPCs and these routes spend one set of budgets.
pub fn routes(accounts: &Accounts, db: DatabaseConnection) -> Router {
    let settings = accounts.web();
    let web = Arc::new(Web {
        auth: Auth::new(db.clone(), accounts.clone()),
        store: SqlStore::new(db),
        cookie_key: settings.cookie_key.clone(),
        reset_minutes: accounts.settings().reset_token_ttl_seconds / 60,
    });
    let origin = settings.public_origin.clone();
    // On each POST only: a `GET` from a mail link is a cross-site navigation, and must render.
    let csrf =
        || middleware::from_fn_with_state(origin.clone(), accounts::web::csrf::csrf_middleware);
    Router::new()
        .route("/auth/login", get(login_page))
        .route(
            "/auth/password/login",
            post(password_login).route_layer(csrf()),
        )
        .route(
            "/auth/password/register",
            post(register).route_layer(csrf()),
        )
        .route(
            "/auth/verify-email",
            post(verify_email).route_layer(csrf()).get(verify_page),
        )
        .route(
            "/auth/password/forgot",
            post(forgot).route_layer(csrf()).get(forgot_page),
        )
        .route(
            "/auth/password/reset",
            post(reset).route_layer(csrf()).get(reset_page),
        )
        .route(
            "/auth/password/change",
            post(change_password).route_layer(csrf()).get(change_page),
        )
        .route("/auth/session", post(session).route_layer(csrf()))
        .route("/auth/logout", post(logout).route_layer(csrf()))
        .route("/auth/assets/auth.css", get(stylesheet))
        .route("/auth/assets/strip-token.js", get(script))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(web)
}

// -------------------------------------------------------------------------------------------------
// The forms
// -------------------------------------------------------------------------------------------------

// No `Debug`: a password must not reach a log line through a `?form`.
#[derive(Deserialize)]
struct SignInForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
struct RegisterForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Deserialize)]
struct VerifyForm {
    #[serde(default)]
    token: String,
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
struct ForgotForm {
    #[serde(default)]
    email: String,
}

#[derive(Deserialize)]
struct ResetForm {
    #[serde(default)]
    token: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    confirm_password: String,
}

#[derive(Deserialize)]
struct ChangeForm {
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    confirm_password: String,
}

/// The socket peer, which `into_make_service_with_connect_info` attaches (and a test layers on).
type Peer = Option<Extension<ConnectInfo<SocketAddr>>>;

// -------------------------------------------------------------------------------------------------
// The pages
// -------------------------------------------------------------------------------------------------

async fn login_page(headers: HeaderMap, uri: Uri) -> Response {
    let locale = locale_of(&headers);
    let notice = uri.query().and_then(|query| {
        query.split('&').find_map(|pair| match pair {
            "registered=1" => Some(Key::AuthCheckMailbox),
            "reset=1" => Some(Key::AuthResetDone),
            "ended=1" => Some(Key::AuthSessionEnded),
            _ => None,
        })
    });
    page(
        StatusCode::OK,
        locale,
        pages::login(
            locale,
            &LoginPage {
                notice,
                ..LoginPage::default()
            },
        ),
    )
}

/// The verification link's page. A syntax check only: the token is not looked up, so the page
/// says nothing about it, and a scanner fetching the link spends nothing (design W5).
async fn verify_page(headers: HeaderMap, uri: Uri) -> Response {
    let locale = locale_of(&headers);
    link_token(&uri).map_or_else(
        || invalid_link(StatusCode::OK, locale),
        |token| {
            page(
                StatusCode::OK,
                locale,
                pages::verify_email(locale, token, None),
            )
        },
    )
}

/// The forgotten-password form. `?sent=1` is where every accepted request lands: one fixed
/// notice, which carries no address and says the same whether an account exists or not.
async fn forgot_page(State(web): State<Arc<Web>>, headers: HeaderMap, uri: Uri) -> Response {
    let locale = locale_of(&headers);
    let sent = uri
        .query()
        .is_some_and(|query| query.split('&').any(|pair| pair == "sent=1"));
    page(
        StatusCode::OK,
        locale,
        pages::forgot(locale, sent.then_some(web.reset_minutes), "", None),
    )
}

/// The reset link's page, as the verification link's: a syntax check only, so the token is not
/// looked up and a scanner fetching the link spends nothing (design W5). The token goes only into
/// the hidden input, and only when it has a link token's shape.
async fn reset_page(headers: HeaderMap, uri: Uri) -> Response {
    let locale = locale_of(&headers);
    link_token(&uri).map_or_else(
        || invalid_reset_link(StatusCode::OK, locale),
        |token| page(StatusCode::OK, locale, pages::reset(locale, token, None)),
    )
}

/// The change form. It reads no cookie: the `POST` checks the session, as it must anyway.
async fn change_page(headers: HeaderMap) -> Response {
    let locale = locale_of(&headers);
    page(
        StatusCode::OK,
        locale,
        pages::change_password(locale, &ChangePage::default()),
    )
}

async fn stylesheet() -> Response {
    asset("text/css; charset=utf-8", pages::CSS)
}

async fn script() -> Response {
    asset("text/javascript; charset=utf-8", pages::STRIP_TOKEN_JS)
}

// -------------------------------------------------------------------------------------------------
// The forms' posts
// -------------------------------------------------------------------------------------------------

async fn password_login(
    State(web): State<Arc<Web>>,
    headers: HeaderMap,
    peer: Peer,
    form: Result<Form<SignInForm>, FormRejection>,
) -> Response {
    let locale = locale_of(&headers);
    let form = match form {
        Ok(Form(form)) => form,
        Err(rejection) => return unreadable(locale, &rejection),
    };
    let outcome = match web.caller(&headers, peer) {
        Ok(caller) => web.auth.login(&caller, &form.email, &form.password).await,
        Err(error) => Err(error),
    };
    match outcome {
        Ok((session, _)) => web.signed_in(&headers, &session).await,
        Err(error) => {
            let (status, message, fields) = refusal(&error);
            let echoed = echo(&form.email);
            page(
                status,
                locale,
                pages::login(
                    locale,
                    &LoginPage {
                        sign_in_email: echoed,
                        sign_in_error: Some(FormError { message, fields }),
                        ..LoginPage::default()
                    },
                ),
            )
        }
    }
}

async fn register(
    State(web): State<Arc<Web>>,
    headers: HeaderMap,
    peer: Peer,
    form: Result<Form<RegisterForm>, FormRejection>,
) -> Response {
    let locale = locale_of(&headers);
    let form = match form {
        Ok(Form(form)) => form,
        Err(rejection) => return unreadable(locale, &rejection),
    };
    let outcome = match web.caller(&headers, peer) {
        Ok(caller) => {
            web.auth
                .register(&caller, &form.email, &form.password, &form.display_name)
                .await
        }
        Err(error) => Err(error),
    };
    match outcome {
        // Whatever happened to the address — new, taken (its owner is mailed), an unverified one
        // replaced, or a replacement suppressed — the same redirect, with no cookie (design §5).
        Ok(Registration::VerificationRequired) => see_other("/auth/login?registered=1"),
        Ok(Registration::Session(session, _)) => web.signed_in(&headers, &session).await,
        Err(error) => {
            let (status, message, fields) = refusal(&error);
            page(
                status,
                locale,
                pages::login(
                    locale,
                    &LoginPage {
                        register_email: echo(&form.email),
                        register_name: echo(&form.display_name),
                        register_error: Some(FormError { message, fields }),
                        ..LoginPage::default()
                    },
                ),
            )
        }
    }
}

async fn verify_email(
    State(web): State<Arc<Web>>,
    headers: HeaderMap,
    peer: Peer,
    form: Result<Form<VerifyForm>, FormRejection>,
) -> Response {
    let locale = locale_of(&headers);
    let form = match form {
        Ok(Form(form)) => form,
        Err(rejection) => return unreadable(locale, &rejection),
    };
    let outcome = match web.caller(&headers, peer) {
        Ok(caller) => {
            web.auth
                .verify_email(&caller, &form.token, &form.password)
                .await
        }
        Err(error) => Err(error),
    };
    match outcome {
        Ok((session, _)) => web.signed_in(&headers, &session).await,
        // The token stays in the form: a mistyped password leaves the link usable. Only a token
        // that could be one is written back into the page.
        Err(error) if is_link_token(&form.token) => {
            let (status, message, _) = refusal(&error);
            page(
                status,
                locale,
                pages::verify_email(locale, &form.token, Some(message)),
            )
        }
        Err(error) => invalid_link(refusal(&error).0, locale),
    }
}

/// `POST /auth/password/forgot`: queue a reset request. Every address the core accepts lands on
/// the same fixed page, whatever account it has or has not (design §5); the core's one outbox
/// row is the same for each, and the sender decides who gets mail. Only the input's own faults
/// (400) and a budget keyed by network or the address as typed (429) answer otherwise.
async fn forgot(
    State(web): State<Arc<Web>>,
    headers: HeaderMap,
    peer: Peer,
    form: Result<Form<ForgotForm>, FormRejection>,
) -> Response {
    let locale = locale_of(&headers);
    let form = match form {
        Ok(Form(form)) => form,
        Err(rejection) => return unreadable(locale, &rejection),
    };
    let outcome = match web.caller(&headers, peer) {
        Ok(caller) => web.auth.request_reset(&caller, &form.email).await,
        Err(error) => Err(error),
    };
    match outcome {
        Ok(()) => see_other("/auth/password/forgot?sent=1"),
        Err(error) => {
            let (status, message, fields) = refusal(&error);
            page(
                status,
                locale,
                pages::forgot(
                    locale,
                    None,
                    echo(&form.email),
                    Some(FormError { message, fields }),
                ),
            )
        }
    }
}

/// `POST /auth/password/reset`: set a new password through a reset link. Starts no session and
/// sets no cookie (4b: sign in with the new password), so the browser's own session, if it has
/// one, is left to the core's revocation (design Q10).
///
/// The two passwords must match. That is a comparison of the form's own fields, with no account
/// or link in it, made before the core is called: a mismatch does no work and says nothing about
/// the link. A refusal that leaves the link usable (the policy, a mismatch, a budget) keeps it in
/// the form; a dead link is the invalid-link page, which offers a new one.
async fn reset(
    State(web): State<Arc<Web>>,
    headers: HeaderMap,
    peer: Peer,
    form: Result<Form<ResetForm>, FormRejection>,
) -> Response {
    let locale = locale_of(&headers);
    let form = match form {
        Ok(Form(form)) => form,
        Err(rejection) => return unreadable(locale, &rejection),
    };
    let link = is_link_token(&form.token);
    if form.password != form.confirm_password {
        return if link {
            page(
                StatusCode::BAD_REQUEST,
                locale,
                pages::reset(locale, &form.token, Some(PASSWORDS_DIFFER)),
            )
        } else {
            invalid_reset_link(StatusCode::BAD_REQUEST, locale)
        };
    }
    let outcome = match web.caller(&headers, peer) {
        Ok(caller) => {
            web.auth
                .complete_reset(&caller, &form.token, &form.password)
                .await
        }
        Err(error) => Err(error),
    };
    match outcome {
        Ok(()) => see_other("/auth/login?reset=1"),
        Err(AuthError::Unauthenticated(_)) => invalid_reset_link(StatusCode::UNAUTHORIZED, locale),
        Err(error) if link => {
            let (status, message, fields) = refusal(&error);
            page(
                status,
                locale,
                pages::reset(locale, &form.token, Some(FormError { message, fields })),
            )
        }
        Err(error) => invalid_reset_link(refusal(&error).0, locale),
    }
}

/// The two new passwords are not the same: the form's own check, on reset and change.
const PASSWORDS_DIFFER: FormError = FormError {
    message: Key::AuthPasswordsDiffer,
    fields: &[Field::Confirm],
};

/// `POST /auth/password/change`: replace the signed-in user's password, as `ChangePassword` does
/// for the RPCs, with the session from the cookie instead of an access token.
///
/// Who: [`SqlStore::session_owner`] of the cookie's refresh token, which must be unrevoked,
/// unexpired and of an active user, or the answer is 401 and nothing else runs. Then the two
/// passwords must match (a comparison, as for reset), then [`Auth::change_password`] with its
/// budgets and the current password's check. The core ends every family, this one included, and
/// starts a fresh one in the same transaction: that family's cookie replaces this one, and every
/// other browser is signed out at its next `/auth/session` (design §3.3).
///
/// A 401 here leaves the cookie alone: the cookie may be one a tab just rotated, whose successor
/// the browser already holds, and `/auth/session` is the one route that ends a session in the
/// browser.
async fn change_password(
    State(web): State<Arc<Web>>,
    headers: HeaderMap,
    peer: Peer,
    form: Result<Form<ChangeForm>, FormRejection>,
) -> Response {
    let locale = locale_of(&headers);
    let form = match form {
        Ok(Form(form)) => form,
        Err(rejection) => return unreadable(locale, &rejection),
    };
    let caller = match web.caller(&headers, peer) {
        Ok(caller) => caller,
        Err(error) => return change_refused(locale, &error),
    };
    let Some(cookie) = SessionValue::from_headers(&headers, &web.cookie_key) else {
        return no_session(locale);
    };
    let user = match web
        .store
        .session_owner(TokenHash::of(&cookie.refresh_token), Utc::now())
        .await
    {
        Ok(Some(user)) => user,
        Ok(None) => return no_session(locale),
        Err(error) => {
            tracing::error!(%error, "looking up a session's owner failed");
            return change_refused(locale, &AuthError::Internal);
        }
    };
    if form.password != form.confirm_password {
        return change_form(StatusCode::BAD_REQUEST, locale, PASSWORDS_DIFFER);
    }
    match web
        .auth
        .change_password(&caller, user, &form.current_password, &form.password)
        .await
    {
        // The access token the core minted for the RPC's body is dropped: the SPA asks
        // `/auth/session` for one, with the cookie set here.
        Ok((session, _)) => {
            let mut response = see_other("/?changed=1");
            web.set_cookie(&mut response, &session);
            response
        }
        Err(error) => change_refused(locale, &error),
    }
}

/// The change form again, with a core refusal's status and words.
fn change_refused(locale: Locale, error: &AuthError) -> Response {
    let (status, message, fields) = refusal(error);
    change_form(status, locale, FormError { message, fields })
}

fn change_form(status: StatusCode, locale: Locale, error: FormError) -> Response {
    page(
        status,
        locale,
        pages::change_password(locale, &ChangePage { error: Some(error) }),
    )
}

/// 401 for a change without a live session: sign in again.
fn no_session(locale: Locale) -> Response {
    page(
        StatusCode::UNAUTHORIZED,
        locale,
        pages::message(locale, Key::AuthChangeTitle, Key::AuthSessionEnded),
    )
}

// -------------------------------------------------------------------------------------------------
// The session, for the SPA (ADR 0029's contract)
// -------------------------------------------------------------------------------------------------

#[derive(Serialize)]
struct SessionBody {
    access_token: String,
    expires_in: i64,
    name: String,
}

#[derive(Serialize)]
struct LogoutBody {
    end_session_endpoint: Option<String>,
}

/// `POST /auth/session`: rotate the cookie's family, and answer with an access token for it.
///
/// No cookie, or one that does not open, is 401 with the cookie cleared, and touches no budget or
/// database. A refused refresh is the same 401: the session ended, so the SPA signs out (and a
/// stale tab's 401 may clear a cookie a sign-in just set: W18, accepted). 429 and 500 keep the
/// cookie, so the SPA retries.
async fn session(State(web): State<Arc<Web>>, headers: HeaderMap, peer: Peer) -> Response {
    let caller = match web.caller(&headers, peer) {
        Ok(caller) => caller,
        Err(error) => return json_status(refusal(&error).0),
    };
    let Some(cookie) = SessionValue::from_headers(&headers, &web.cookie_key) else {
        return session_ended();
    };
    match web.auth.refresh(&caller, &cookie.refresh_token).await {
        Ok((session, access)) => {
            // After the rotation, so a failure here must not drop the successor: the name is
            // cosmetic, the cookie is the session.
            let name = match web.store.display_name(session.user_id).await {
                Ok(name) => name.unwrap_or_default(),
                Err(error) => {
                    tracing::warn!(%error, "could not read the signed-in user's name");
                    String::new()
                }
            };
            let mut response = (
                headers::json_headers(),
                Json(SessionBody {
                    access_token: access.token,
                    expires_in: access.expires_in,
                    name,
                }),
            )
                .into_response();
            web.set_cookie(&mut response, &session);
            response
        }
        Err(AuthError::Unauthenticated(_)) => session_ended(),
        Err(error) => json_status(refusal(&error).0),
    }
}

/// `POST /auth/logout`: end the cookie's family, and always clear the cookie.
///
/// A store error is 500, and still clears it: the browser is signed out, which is what the user
/// asked for, and the family left live until it expires matters only to a copy of the cookie
/// (design §3.4). An unknown or spent token is 200.
async fn logout(State(web): State<Arc<Web>>, headers: HeaderMap) -> Response {
    let status = match SessionValue::from_headers(&headers, &web.cookie_key) {
        Some(cookie) => match web.auth.logout(&cookie.refresh_token).await {
            Ok(()) => StatusCode::OK,
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
        },
        None => StatusCode::OK,
    };
    let mut response = (
        status,
        headers::json_headers(),
        Json(LogoutBody {
            end_session_endpoint: None,
        }),
    )
        .into_response();
    clear_cookie(&mut response);
    response
}

// -------------------------------------------------------------------------------------------------
// Shared
// -------------------------------------------------------------------------------------------------

impl Web {
    /// The caller, from the socket peer and every `X-Forwarded-For` line, as the RPCs read it.
    fn caller(&self, headers: &HeaderMap, peer: Peer) -> Result<Caller, AuthError> {
        let Some(Extension(ConnectInfo(peer))) = peer else {
            tracing::error!("a web request without a socket peer: serve with connect info");
            return Err(AuthError::Internal);
        };
        self.auth.caller(
            peer.ip(),
            headers
                .get_all("x-forwarded-for")
                .iter()
                .map(HeaderValue::as_bytes),
        )
    }

    /// A sign-in succeeded: set the new family's cookie, end the family of the cookie it
    /// replaces, and go to `/`.
    ///
    /// The replaced family is revoked after the new one was inserted, best effort: a failure is
    /// logged and the new session stands. Otherwise every account switch would leave a live
    /// family behind, reachable by any copy of the old cookie (design §3.3, Q3).
    async fn signed_in(&self, headers: &HeaderMap, session: &Session) -> Response {
        let mut response = see_other("/");
        self.set_cookie(&mut response, session);
        if let Some(replaced) = SessionValue::from_headers(headers, &self.cookie_key)
            && let Err(error) = self.auth.logout(&replaced.refresh_token).await
        {
            tracing::warn!(?error, "could not end the session this sign-in replaced");
        }
        response
    }

    fn set_cookie(&self, response: &mut Response, session: &Session) {
        let sealed = SessionValue::new(session.refresh_token.as_str().to_owned())
            .to_cookie_value(&self.cookie_key);
        if let Ok(value) = HeaderValue::from_str(&cookies::set_session_cookie(&sealed)) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
}

fn clear_cookie(response: &mut Response) {
    if let Ok(value) = HeaderValue::from_str(&cookies::clear_session_cookie()) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

/// 401 with the cookie cleared: the session is over, or there was none.
fn session_ended() -> Response {
    let mut response = json_status(StatusCode::UNAUTHORIZED);
    clear_cookie(&mut response);
    response
}

fn json_status(status: StatusCode) -> Response {
    (status, headers::json_headers()).into_response()
}

/// A fixed redirect: never built from the request (no `next`, design W12).
fn see_other(target: &'static str) -> Response {
    let mut response = (StatusCode::SEE_OTHER, headers::json_headers()).into_response();
    response
        .headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(target));
    response
}

/// A page, with every page's headers (design §4.3).
fn page(status: StatusCode, locale: Locale, body: Html) -> Response {
    let mut headers = headers::page_headers(&Csp::default(), locale.as_str());
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    (status, headers, body.into_string()).into_response()
}

fn invalid_link(status: StatusCode, locale: Locale) -> Response {
    page(
        status,
        locale,
        pages::message(locale, Key::AuthInvalidLinkTitle, Key::AuthInvalidLink),
    )
}

/// A reset link that does not work, or could not be one: the page offers a new one.
fn invalid_reset_link(status: StatusCode, locale: Locale) -> Response {
    page(status, locale, pages::invalid_reset_link(locale))
}

/// A form that could not be read: too large (413), or not a form at all (400).
fn unreadable(locale: Locale, rejection: &FormRejection) -> Response {
    let (status, text) = if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        (StatusCode::PAYLOAD_TOO_LARGE, Key::AuthRequestTooLarge)
    } else {
        (StatusCode::BAD_REQUEST, Key::AuthBadRequest)
    };
    page(
        status,
        locale,
        pages::message(locale, Key::AuthErrorTitle, text),
    )
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

/// The status, the words and the fields of a core refusal. The words come from the variant,
/// never from the core's English text (design §10), and depend on nothing but the variant, so
/// every refusal of a kind is the same page.
const fn refusal(error: &AuthError) -> (StatusCode, Key, &'static [Field]) {
    match error {
        AuthError::Invalid(input) => {
            let (message, fields): (Key, &'static [Field]) = match input {
                InvalidInput::TooLong => (Key::AuthInputTooLong, &[]),
                InvalidInput::Address(_) => (Key::AuthInvalidAddress, &[Field::Email]),
                InvalidInput::Policy(_) => (Key::AuthPasswordPolicy, &[Field::Password]),
                InvalidInput::NameTooLong => (Key::AuthNameTooLong, &[Field::Name]),
                InvalidInput::VerificationTokenTooLong => (Key::AuthInvalidLink, &[]),
                InvalidInput::ResetTokenTooLong => (Key::AuthInvalidResetLink, &[]),
                InvalidInput::ForwardedFor(_) => (Key::AuthBadRequest, &[]),
            };
            (StatusCode::BAD_REQUEST, message, fields)
        }
        AuthError::Unauthenticated(refusal) => {
            let (message, fields): (Key, &'static [Field]) = match refusal {
                Refusal::Credentials => (
                    Key::AuthInvalidCredentials,
                    &[Field::Email, Field::Password],
                ),
                Refusal::Link => (Key::AuthInvalidLink, &[Field::Password]),
                Refusal::Refresh => (Key::AuthSessionEnded, &[]),
                Refusal::ResetLink => (Key::AuthInvalidResetLink, &[]),
            };
            (StatusCode::UNAUTHORIZED, message, fields)
        }
        AuthError::PermissionDenied(_) => (
            StatusCode::FORBIDDEN,
            Key::AuthWrongPassword,
            &[Field::CurrentPassword],
        ),
        AuthError::FailedPrecondition(_) => (StatusCode::CONFLICT, Key::AuthNoPassword, &[]),
        AuthError::AlreadyExists => (
            StatusCode::CONFLICT,
            Key::AuthAlreadyRegistered,
            &[Field::Email],
        ),
        AuthError::Limited => (StatusCode::TOO_MANY_REQUESTS, Key::AuthTooMany, &[]),
        AuthError::Internal => (StatusCode::INTERNAL_SERVER_ERROR, Key::AuthServerError, &[]),
    }
}

/// The page's language: the first of `Accept-Language`'s, bounded, that the product has, or
/// English (ADR 0015, with this page as the shell).
fn locale_of(headers: &HeaderMap) -> Locale {
    let accept = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    i18n::negotiate(accounts::web::locale::preferences(accept))
}

/// What a form echoes back into its field: the input as typed, unless it is past what the core
/// accepts, which is then not written back at all.
const fn echo(input: &str) -> &str {
    if input.len() <= accounts::email::MAX_RAW_BYTES {
        input
    } else {
        ""
    }
}

/// The `token` a link's query carries, if it could be a link's ([`is_link_token`]).
fn link_token(uri: &Uri) -> Option<&str> {
    uri.query()
        .and_then(|query| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix("token="))
        })
        .filter(|token| is_link_token(token))
}

/// Whether `token` could be a link's: 1 to 64 bytes of base64url. Only such a token is written
/// back into a page.
fn is_link_token(token: &str) -> bool {
    (1..=MAX_LINK_TOKEN).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
