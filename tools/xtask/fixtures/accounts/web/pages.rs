//! The sign-in pages, rendered from the templates beside this file (`src/auth/pages/*.html`).
//!
//! Written by `cargo xtask add-auth-accounts --web`. Restyle a page by editing its template or
//! `auth.css` (ADR 0031): every value reaches a template through [`html::render`], which escapes
//! it and refuses a placeholder where escaping is not enough. Every word comes from the `auth.*`
//! translations in `crates/i18n/locales/pages/auth/`, in the language `Accept-Language` chose.
//!
//! What a page says depends only on what the caller sent and which refusal the core gave, never
//! on an account: the sign-in page looks the same for every refused sign-in (design §5).

use accounts::web::html::{self, Html, Value};
use i18n::{Key, Locale};

const LAYOUT: &str = include_str!("pages/layout.html");
const LOGIN: &str = include_str!("pages/login.html");
const VERIFY_EMAIL: &str = include_str!("pages/verify_email.html");
const FORGOT: &str = include_str!("pages/forgot.html");
const RESET: &str = include_str!("pages/reset.html");
const CHANGE_PASSWORD: &str = include_str!("pages/change_password.html");
const MESSAGE: &str = include_str!("pages/message.html");

/// `/auth/assets/auth.css`.
pub const CSS: &str = include_str!("pages/auth.css");
/// `/auth/assets/strip-token.js`: drops a link's token from the address bar and history.
pub const STRIP_TOKEN_JS: &str = include_str!("pages/strip-token.js");

const ALERT: &str = r#"<div role="alert" id="{{id}}" class="error"><p>{{message}}</p></div>"#;
const NOTICE: &str = r#"<div role="status" class="notice"><p>{{message}}</p></div>"#;
const STRIP_TOKEN: &str = r#"<script src="/auth/assets/strip-token.js" defer></script>"#;
const REQUEST_A_NEW_LINK: &str = r#"<p><a href="/auth/password/forgot">{{text}}</a></p>"#;

/// A field a form error is about, so it gets `aria-invalid` and points at the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Email,
    /// The password being checked at sign-in or verification, or the new one being set.
    Password,
    Name,
    /// The change form's current password.
    CurrentPassword,
    /// The new password, typed again.
    Confirm,
}

/// A form's error: what it says, and which fields it is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormError {
    pub message: Key,
    pub fields: &'static [Field],
}

/// The sign-in page: a notice, the password form, the providers' slot, the registration form.
#[derive(Debug, Default)]
pub struct LoginPage<'a> {
    /// A fixed notice (`?registered=1`, `?reset=1`, `?ended=1`).
    pub notice: Option<Key>,
    /// The sign-in form's address, echoed after a refusal so the user need not retype it. The
    /// same for every refusal, so it reveals nothing.
    pub sign_in_email: &'a str,
    pub sign_in_error: Option<FormError>,
    pub register_email: &'a str,
    pub register_name: &'a str,
    pub register_error: Option<FormError>,
    /// Sign-in buttons of other providers (slice 7's Google), rendered between the two forms.
    /// Empty here.
    pub providers: Html,
}

/// The password change page: the form, and a refused `POST`'s error.
#[derive(Debug, Default)]
pub struct ChangePage {
    pub error: Option<FormError>,
}

fn t(key: Key, locale: Locale) -> String {
    i18n::translate(key, locale)
}

/// A whole page: the layout around `content`, titled `title`.
fn page(locale: Locale, title: Key, head: &Html, content: &Html) -> Html {
    html::render(
        LAYOUT,
        &[
            ("lang", Value::Text(locale.as_str())),
            ("title", Value::Text(&t(title, locale))),
            ("head", Value::Html(head)),
            ("content", Value::Html(content)),
        ],
    )
}

fn alert(id: &str, message: Key, locale: Locale) -> Html {
    html::render(
        ALERT,
        &[
            ("id", Value::Text(id)),
            ("message", Value::Text(&t(message, locale))),
        ],
    )
}

/// `error`'s alert, or nothing.
fn alert_for(id: &str, error: Option<&FormError>, locale: Locale) -> Html {
    error.map_or_else(Html::default, |error| alert(id, error.message, locale))
}

/// `(aria-invalid, aria-describedby)` for `field`: the alert's id when `error` is about it, plus
/// any hint the field always points at.
fn aria(
    field: Field,
    error: Option<&FormError>,
    alert_id: &str,
    hint: Option<&str>,
) -> (&'static str, String) {
    let invalid = error.is_some_and(|error| error.fields.contains(&field));
    let described = [hint, invalid.then_some(alert_id)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    (if invalid { "true" } else { "false" }, described)
}

/// `GET /auth/login`, and the sign-in and registration forms' refusals.
#[must_use]
pub fn login(locale: Locale, page_values: &LoginPage<'_>) -> Html {
    let notice = page_values.notice.map_or_else(Html::default, |key| {
        html::render(NOTICE, &[("message", Value::Text(&t(key, locale)))])
    });
    let sign_in = page_values.sign_in_error.as_ref();
    let register = page_values.register_error.as_ref();
    let (sign_in_invalid, sign_in_described) = aria(Field::Email, sign_in, "sign-in-error", None);
    let (name_invalid, name_described) = aria(Field::Name, register, "register-error", None);
    let (email_invalid, email_described) = aria(Field::Email, register, "register-error", None);
    let (password_invalid, password_described) = aria(
        Field::Password,
        register,
        "register-error",
        Some("register-password-hint"),
    );
    let content = html::render(
        LOGIN,
        &[
            ("notice", Value::Html(&notice)),
            (
                "sign_in_title",
                Value::Text(&t(Key::AuthSignInTitle, locale)),
            ),
            (
                "sign_in_error",
                Value::Html(&alert_for("sign-in-error", sign_in, locale)),
            ),
            ("email", Value::Text(&t(Key::AuthEmail, locale))),
            ("password", Value::Text(&t(Key::AuthPassword, locale))),
            ("sign_in_email", Value::Text(page_values.sign_in_email)),
            ("sign_in_invalid", Value::Text(sign_in_invalid)),
            ("sign_in_described", Value::Text(&sign_in_described)),
            (
                "sign_in_button",
                Value::Text(&t(Key::AuthSignInButton, locale)),
            ),
            ("forgot_link", Value::Text(&t(Key::AuthForgotLink, locale))),
            ("providers", Value::Html(&page_values.providers)),
            (
                "register_heading",
                Value::Text(&t(Key::AuthRegisterHeading, locale)),
            ),
            (
                "register_error",
                Value::Html(&alert_for("register-error", register, locale)),
            ),
            (
                "display_name",
                Value::Text(&t(Key::AuthDisplayName, locale)),
            ),
            ("register_name", Value::Text(page_values.register_name)),
            ("register_name_invalid", Value::Text(name_invalid)),
            ("register_name_described", Value::Text(&name_described)),
            ("register_email", Value::Text(page_values.register_email)),
            ("register_email_invalid", Value::Text(email_invalid)),
            ("register_email_described", Value::Text(&email_described)),
            (
                "new_password",
                Value::Text(&t(Key::AuthNewPassword, locale)),
            ),
            ("register_password_invalid", Value::Text(password_invalid)),
            (
                "register_password_described",
                Value::Text(&password_described),
            ),
            (
                "password_hint",
                Value::Text(&t(Key::AuthPasswordHint, locale)),
            ),
            (
                "register_button",
                Value::Text(&t(Key::AuthRegisterButton, locale)),
            ),
        ],
    );
    page(locale, Key::AuthSignInTitle, &Html::default(), &content)
}

/// `GET /auth/verify-email?token=`: the password field, the token in a hidden input. `error` is a
/// refused `POST`'s message; the token stays, so a mistyped password leaves the link usable.
#[must_use]
pub fn verify_email(locale: Locale, token: &str, error: Option<Key>) -> Html {
    let error = error.map(|message| FormError {
        message,
        fields: &[Field::Password],
    });
    let (invalid, described) = aria(Field::Password, error.as_ref(), "verify-error", None);
    let content = html::render(
        VERIFY_EMAIL,
        &[
            (
                "verify_intro",
                Value::Text(&t(Key::AuthVerifyIntro, locale)),
            ),
            (
                "error",
                Value::Html(&alert_for("verify-error", error.as_ref(), locale)),
            ),
            ("token", Value::Text(token)),
            ("password", Value::Text(&t(Key::AuthPassword, locale))),
            ("invalid", Value::Text(invalid)),
            ("described", Value::Text(&described)),
            (
                "verify_button",
                Value::Text(&t(Key::AuthVerifyButton, locale)),
            ),
        ],
    );
    let head = html::render(STRIP_TOKEN, &[]);
    page(locale, Key::AuthVerifyTitle, &head, &content)
}

/// `GET /auth/password/forgot`: the address form.
///
/// `sent` is the reset link's lifetime in minutes on `?sent=1`, where the fixed "if an account
/// exists" notice is shown above the form; `email` and `error` are a refused `POST`'s.
#[must_use]
pub fn forgot(locale: Locale, sent: Option<i64>, email: &str, error: Option<FormError>) -> Html {
    let notice = sent.map_or_else(Html::default, |minutes| {
        let text = i18n::translate_with!(Key::AuthForgotSent, locale, minutes = minutes);
        html::render(NOTICE, &[("message", Value::Text(&text))])
    });
    let (invalid, described) = aria(Field::Email, error.as_ref(), "forgot-error", None);
    let content = html::render(
        FORGOT,
        &[
            ("notice", Value::Html(&notice)),
            (
                "forgot_intro",
                Value::Text(&t(Key::AuthForgotIntro, locale)),
            ),
            (
                "error",
                Value::Html(&alert_for("forgot-error", error.as_ref(), locale)),
            ),
            ("email", Value::Text(&t(Key::AuthEmail, locale))),
            ("value", Value::Text(email)),
            ("invalid", Value::Text(invalid)),
            ("described", Value::Text(&described)),
            (
                "forgot_button",
                Value::Text(&t(Key::AuthForgotButton, locale)),
            ),
            (
                "back_to_sign_in",
                Value::Text(&t(Key::AuthBackToSignIn, locale)),
            ),
        ],
    );
    page(locale, Key::AuthForgotTitle, &Html::default(), &content)
}

/// The two new-password fields' values, for the reset and change forms.
fn new_password_values(
    locale: Locale,
    error: Option<&FormError>,
    alert_id: &str,
    hint_id: &str,
) -> [(&'static str, String); 7] {
    let (password_invalid, password_described) =
        aria(Field::Password, error, alert_id, Some(hint_id));
    let (confirm_invalid, confirm_described) = aria(Field::Confirm, error, alert_id, None);
    [
        ("new_password", t(Key::AuthNewPassword, locale)),
        ("password_invalid", password_invalid.to_owned()),
        ("password_described", password_described),
        ("password_hint", t(Key::AuthPasswordHint, locale)),
        ("confirm_password", t(Key::AuthConfirmPassword, locale)),
        ("confirm_invalid", confirm_invalid.to_owned()),
        ("confirm_described", confirm_described),
    ]
}

/// `GET /auth/password/reset?token=`: the new password twice, the token in a hidden input.
/// `error` is a refused `POST`'s that left the link usable; the token stays.
#[must_use]
pub fn reset(locale: Locale, token: &str, error: Option<FormError>) -> Html {
    let fields = new_password_values(locale, error.as_ref(), "reset-error", "reset-password-hint");
    let alert = alert_for("reset-error", error.as_ref(), locale);
    let button = t(Key::AuthResetButton, locale);
    let mut values = vec![
        ("error", Value::Html(&alert)),
        ("token", Value::Text(token)),
        ("reset_button", Value::Text(&button)),
    ];
    values.extend(
        fields
            .iter()
            .map(|(name, value)| (*name, Value::Text(value))),
    );
    let content = html::render(RESET, &values);
    let head = html::render(STRIP_TOKEN, &[]);
    page(locale, Key::AuthResetTitle, &head, &content)
}

/// `GET /auth/password/change`: the current password, and the new one twice.
#[must_use]
pub fn change_password(locale: Locale, page_values: &ChangePage) -> Html {
    let error = page_values.error.as_ref();
    let fields = new_password_values(locale, error, "change-error", "change-password-hint");
    let (current_invalid, current_described) =
        aria(Field::CurrentPassword, error, "change-error", None);
    let alert = alert_for("change-error", error, locale);
    let current = t(Key::AuthCurrentPassword, locale);
    let button = t(Key::AuthChangeButton, locale);
    let mut values = vec![
        ("error", Value::Html(&alert)),
        ("current_password", Value::Text(&current)),
        ("current_invalid", Value::Text(current_invalid)),
        ("current_described", Value::Text(&current_described)),
        ("change_button", Value::Text(&button)),
    ];
    values.extend(
        fields
            .iter()
            .map(|(name, value)| (*name, Value::Text(value))),
    );
    let content = html::render(CHANGE_PASSWORD, &values);
    page(locale, Key::AuthChangeTitle, &Html::default(), &content)
}

/// A page that only says something, with a way back to sign in: an invalid link, a refused
/// request the forms cannot show (too large, unreadable), or an error on this side.
#[must_use]
pub fn message(locale: Locale, title: Key, text: Key) -> Html {
    message_with(locale, title, text, &Html::default())
}

/// A reset link that does not work: the message page, with a way to request a new link.
#[must_use]
pub fn invalid_reset_link(locale: Locale) -> Html {
    let request = html::render(
        REQUEST_A_NEW_LINK,
        &[("text", Value::Text(&t(Key::AuthForgotTitle, locale)))],
    );
    message_with(
        locale,
        Key::AuthInvalidLinkTitle,
        Key::AuthInvalidResetLink,
        &request,
    )
}

fn message_with(locale: Locale, title: Key, text: Key, links: &Html) -> Html {
    let content = html::render(
        MESSAGE,
        &[
            ("text", Value::Text(&t(text, locale))),
            ("links", Value::Html(links)),
            (
                "back_to_sign_in",
                Value::Text(&t(Key::AuthBackToSignIn, locale)),
            ),
        ],
    );
    page(locale, title, &Html::default(), &content)
}
