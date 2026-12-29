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
        if with_token && url.scheme() != "https" && !forge::is_loopback(&url) {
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

/// Publishes `message` under `title`. `token_file` is read now, and refused if others can reach
/// it; its token is sent as `Authorization: Bearer`.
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
    let token = match token_file {
        None => None,
        Some(path) => {
            let path = path.to_path_buf();
            let read = tokio::task::spawn_blocking(move || {
                forge::read_secret_file("ntfy token file", &path)
            });
            match read.await {
                Ok(Ok(token)) => Some(token),
                Ok(Err(why)) => return Ok(Err(why)),
                Err(e) => return Ok(Err(format!("ntfy token file: cannot read it: {e}"))),
            }
        }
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
