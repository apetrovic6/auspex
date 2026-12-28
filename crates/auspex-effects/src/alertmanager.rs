//! The alerts Alertmanager says are firing, in one request: `GET /api/v2/alerts`.
//!
//! Silenced, inhibited and unprocessed alerts are left out by the query, and `status.state` is
//! checked again here. Which machine an alert is about is `auspex_domain::alerts`'s to decide,
//! so no instance label from the config is ever sent anywhere.

use std::time::Duration;

use auspex_domain::alerts::{Alert, FiredAlert};
use http::{Method, StatusCode};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::http::{HttpClient, base_url, join};
use crate::text::last_line;

/// The largest answer read: 2 MiB, about 2,000 alerts of the usual size.
pub const BODY_CAP: usize = 2 * 1024 * 1024;

/// The most alerts an answer may hold. Past it the answer is an error, not a cut list: a list
/// cut short would show machines as quieter than they are.
pub const MAX_ALERTS: usize = 5_000;

/// Asks Alertmanager which alerts are firing. Serves the core's `Effect::Alerts`.
///
/// `url` is the server's base URL (`http` or `https`; a path prefix is kept). An alert without
/// an `instance` label or an `alertname` has no machine or nothing to say, and is left out. Any
/// failure (a bad URL, no connection, a non-200 answer, malformed JSON, too much of it, the
/// timeout) is an `Err` with a one-line reason.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired.
pub async fn query(
    client: &HttpClient,
    url: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Result<Vec<FiredAlert>, String>, Cancelled> {
    let base = match base_url(url) {
        Ok(u) => u,
        Err(e) => return Ok(Err(format!("alertmanager: {e}"))),
    };
    let mut url = join(&base, &["api", "v2", "alerts"]);
    url.query_pairs_mut()
        .append_pair("active", "true")
        .append_pair("silenced", "false")
        .append_pair("inhibited", "false")
        .append_pair("unprocessed", "false");
    let (status, body) = match client
        .send(
            Method::GET,
            &url,
            "application/json",
            timeout,
            BODY_CAP,
            cancel,
        )
        .await?
    {
        Ok(r) => r,
        Err(e) => return Ok(Err(format!("alertmanager: {e}"))),
    };
    if status != StatusCode::OK {
        return Ok(Err(format!("alertmanager answered HTTP {status}")));
    }
    Ok(parse(&body))
}

/// The answer, typed: only the fields used are kept (never a `serde_json::Value` tree), and the
/// list is refused past [`MAX_ALERTS`] while it is read.
struct Answer(Vec<Item>);

impl<'de> Deserialize<'de> for Answer {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Capped;
        impl<'de> serde::de::Visitor<'de> for Capped {
            type Value = Answer;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "a list of at most {MAX_ALERTS} alerts")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Answer, A::Error> {
                let mut v = Vec::new();
                while let Some(item) = seq.next_element::<Item>()? {
                    if v.len() == MAX_ALERTS {
                        return Err(serde::de::Error::custom(format!(
                            "more than {MAX_ALERTS} alerts"
                        )));
                    }
                    v.push(item);
                }
                Ok(Answer(v))
            }
        }
        d.deserialize_seq(Capped)
    }
}

#[derive(Deserialize)]
struct Item {
    #[serde(default)]
    labels: Labels,
    #[serde(default)]
    annotations: Annotations,
    status: Option<Status>,
}

#[derive(Deserialize, Default)]
struct Labels {
    alertname: Option<String>,
    instance: Option<String>,
    severity: Option<String>,
}

#[derive(Deserialize, Default)]
struct Annotations {
    summary: Option<String>,
}

#[derive(Deserialize)]
struct Status {
    state: Option<String>,
}

fn fired(item: Item) -> Option<FiredAlert> {
    if item.status?.state.as_deref() != Some("active") {
        return None;
    }
    let instance = item.labels.instance.filter(|i| !i.is_empty())?;
    let alert = Alert::new(
        item.labels.alertname.as_deref()?,
        item.labels.severity.as_deref(),
        item.annotations.summary.as_deref(),
    )?;
    Some(FiredAlert { instance, alert })
}

fn parse(body: &[u8]) -> Result<Vec<FiredAlert>, String> {
    let answer: Answer = serde_json::from_slice(body).map_err(|e| {
        // serde quotes the offending value, which is the server's text.
        format!(
            "alertmanager: malformed answer: {}",
            last_line(&e.to_string()).unwrap_or_default()
        )
    })?;
    Ok(answer.0.into_iter().filter_map(fired).collect())
}
