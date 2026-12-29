//! Publishing one message to an ntfy server.
//!
//! **JSON publishing**: one `POST` to the server's base URL with the topic, title and message in
//! the body. So nothing untrusted is ever a header, and the topic (anyone who knows it can read
//! it) is never in a URL, where an error could quote it. No retry, redirects are not followed
//! (the shared client does not), and no error quotes the URL, the topic or the answer.

use std::path::Path;
use std::time::Duration;

use http::{Method, header};
use hyper::body::Bytes;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::Cancelled;
use crate::forge::{self, Token};
use crate::http::{Call, HttpClient, base_url};
use crate::text::capped;

/// How long one publish may take.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// The most of the server's answer that is read; what it says is not used.
const BODY_CAP: usize = 64 * 1024;

/// Where to publish. Its `Debug` shows neither the URL nor the topic.
#[derive(Clone, PartialEq, Eq)]
pub struct Target {
    url: Url,
    topic: String,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target").finish_non_exhaustive()
    }
}

impl Target {
    /// `url` as the other HTTP sections take it (`http` or `https`, no credentials) and `topic`
    /// of 1 to 64 of `A-Za-z0-9_-`. With `with_token`, the URL must be `https` or this machine.
    ///
    /// # Errors
    ///
    /// Which of the two is wrong, naming its key and quoting neither value.
    pub fn new(url: &str, topic: &str, with_token: bool) -> Result<Self, String> {
        let url = base_url(url).map_err(|e| format!("`ntfy.url`: {e}"))?;
        // ntfy takes JSON at its root only: posted to `/<topic>`, the JSON itself would be
        // published as the message, and answered with 200.
        if url.path() != "/" {
            return Err(
                "`ntfy.url` is the server's address with nothing after the host, such as \
                 https://ntfy.example.org; the topic goes in `ntfy.topic`"
                    .to_owned(),
            );
        }
        // Refused here, where nothing is quoted: the client's own error names the whole URL.
        if url.as_str().parse::<http::Uri>().is_err() {
            return Err("`ntfy.url`: not an address that can be requested".to_owned());
        }
        if with_token && !token_safe(&url) {
            return Err(
                "`ntfy.url`: must be https: the token is sent with every message".to_owned(),
            );
        }
        let ok = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-');
        if !(1..=64).contains(&topic.len()) || !topic.bytes().all(ok) {
            return Err("`ntfy.topic` must be 1 to 64 letters, digits, `_` or `-`".to_owned());
        }
        Ok(Self {
            url,
            topic: topic.to_owned(),
        })
    }
}

/// Whether a token may be sent to `url`: over https, or to this machine.
fn token_safe(url: &Url) -> bool {
    url.scheme() == "https" || forge::is_loopback(url)
}

/// Publishes `message` under `title`. `token_file` is read now, and refused if others can reach
/// it; its token is sent as `Authorization: Bearer`. `timeout` covers the read and the request.
///
/// # Errors
///
/// `Err(Cancelled)` through `cancel`; otherwise one line saying why it was not delivered.
pub async fn publish(
    client: &HttpClient,
    target: &Target,
    token_file: Option<&Path>,
    title: &str,
    message: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Result<(), String>, Cancelled> {
    // `Target::new` refuses this when told of the token; a token handed over here is held to it too.
    if token_file.is_some() && !token_safe(&target.url) {
        return Ok(Err(
            "ntfy: a token is not sent over plain http to another machine".to_owned(),
        ));
    }
    let path = token_file.map(Path::to_path_buf);
    let token = async move {
        let Some(path) = path else { return Ok(None) };
        let read =
            tokio::task::spawn_blocking(move || forge::read_secret_file("ntfy token file", &path));
        match read.await {
            Ok(token) => token.map(Some),
            Err(e) => Err(format!("ntfy token file: cannot read it: {e}")),
        }
    };
    within(
        timeout,
        send(client, target, token, title, message, timeout, cancel),
    )
    .await
}

/// `send`, given up after `timeout`.
async fn within(
    timeout: Duration,
    send: impl Future<Output = Result<Result<(), String>, Cancelled>>,
) -> Result<Result<(), String>, Cancelled> {
    tokio::time::timeout(timeout, send)
        .await
        .unwrap_or_else(|_| Ok(Err("ntfy: no answer in time".to_owned())))
}

/// [`publish`] once there is a way to get the token.
async fn send(
    client: &HttpClient,
    target: &Target,
    token: impl Future<Output = Result<Option<Token>, String>>,
    title: &str,
    message: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Result<(), String>, Cancelled> {
    let token = match token.await {
        Ok(token) => token,
        Err(why) => return Ok(Err(why)),
    };
    let authorization = match token.as_ref().map(Token::bearer).transpose() {
        Ok(a) => a,
        Err(why) => return Ok(Err(why)),
    };
    let body = serde_json::json!({
        "topic": target.topic,
        "title": title,
        "message": message,
    });
    let answer = client
        .send_body(
            &Call {
                method: Method::POST,
                url: &target.url,
                accept: "application/json",
                timeout,
                body_cap: BODY_CAP,
                authorization: authorization.as_ref(),
            },
            Some((
                header::HeaderValue::from_static("application/json"),
                Bytes::from(body.to_string()),
            )),
            cancel,
        )
        .await?;
    Ok(match answer {
        Ok((status, _)) if status.is_success() => Ok(()),
        Ok((status, _)) => Err(format!("ntfy answered HTTP {}", status.as_u16())),
        Err(why) => Err(capped(&forge::guard(
            token.as_ref(),
            format!("ntfy: {why}"),
        ))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_token_that_never_comes_is_given_up_after_five_seconds() {
        let client = HttpClient::new().unwrap();
        let target = Target::new("http://127.0.0.1:1", "t", true).unwrap();
        let cancel = CancellationToken::new();
        let before = tokio::time::Instant::now();
        let send = send(
            &client,
            &target,
            std::future::pending(),
            "t",
            "m",
            TIMEOUT,
            &cancel,
        );
        let out = tokio::time::timeout(Duration::from_secs(60), within(TIMEOUT, send))
            .await
            .expect("bounded");
        assert_eq!(out.unwrap(), Err("ntfy: no answer in time".to_owned()));
        assert!(before.elapsed() < Duration::from_secs(6));
    }

    #[tokio::test]
    async fn a_token_is_not_published_over_plain_http_to_another_machine() {
        let client = HttpClient::new().unwrap();
        let target = Target::new("http://ntfy.invalid", "t", false).unwrap();
        let out = publish(
            &client,
            &target,
            Some(Path::new("/nonexistent")),
            "t",
            "m",
            TIMEOUT,
            &CancellationToken::new(),
        )
        .await;
        let why = out.unwrap().unwrap_err();
        assert!(why.contains("plain http"), "{why}");
    }

    #[test]
    fn an_address_hyper_refuses_is_refused_without_being_quoted() {
        // `url` takes a host of any length; `http::Uri` does not.
        let url = format!("http://{}example", "secret.".repeat(12_000));
        let why = Target::new(&url, "t", false).unwrap_err();
        assert!(why.contains("ntfy.url"), "{why}");
        assert!(!why.contains("secret"), "{why}");
    }
}
