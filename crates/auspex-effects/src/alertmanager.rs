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
use crate::text::capped;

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
    /// Required, as in the v2 API: an item without it is not an alert, and reading the list
    /// as "none firing" would be a lie.
    status: Status,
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
    state: String,
}

fn fired(item: Item) -> Option<FiredAlert> {
    if item.status.state != "active" {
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
    // serde quotes the offending value, which is the server's text: hence the cap.
    let answer: Answer = serde_json::from_slice(body)
        .map_err(|e| capped(&format!("alertmanager: malformed answer: {e}")))?;
    Ok(answer.0.into_iter().filter_map(fired).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::MAX_REASON;

    #[test]
    fn a_malformed_answer_does_not_put_its_body_in_the_reason() {
        let long = "A".repeat(1_000_000);
        for body in [format!("\"{long}\""), format!(r#"[{{"labels":"{long}"}}]"#)] {
            let e = parse(body.as_bytes()).unwrap_err();
            assert!(e.starts_with("alertmanager: malformed answer"), "{e:.80}");
            assert!(
                e.chars().count() <= MAX_REASON && e.ends_with('…'),
                "{e:.300}"
            );
        }
    }

    #[test]
    fn an_item_without_a_state_makes_the_answer_malformed() {
        for status in [
            "",
            r#","status":null"#,
            r#","status":{}"#,
            r#","status":{"state":null}"#,
        ] {
            let body = format!(r#"[{{"labels":{{"alertname":"A","instance":"a"}}{status}}}]"#);
            let e = parse(body.as_bytes()).unwrap_err();
            assert!(
                e.starts_with("alertmanager: malformed answer"),
                "{status}: {e}"
            );
        }
        // A state this build does not know is only not active.
        let body = r#"[{"labels":{"alertname":"A","instance":"a"},"status":{"state":"new"}}]"#;
        assert_eq!(parse(body.as_bytes()), Ok(Vec::new()));
    }
}
