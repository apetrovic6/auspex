//! The fleet-wide Prometheus query: uptime, root disk, load and memory for every instance
//! in one round trip.
//!
//! The query, [`QUERY`], is a constant. It asks for the `node_exporter` metrics of **all**
//! instances and tags each series with an `auspex_metric` label; the instances the caller
//! asked for are selected in Rust. So no instance label from the config is ever spliced
//! into `PromQL`.
//!
//! A sample's age comes from `timestamp(node_boot_time_seconds)` (the time it was scraped:
//! an instant query stamps every *value* with the evaluation time, so the plain value's
//! timestamp would always look fresh) and a clock the caller passes in. An instance without
//! that series is left out, as if Prometheus had nothing for it, so the core falls back to
//! ssh rather than trusting values of unknown age.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use auspex_domain::observe::{DiskUsage, Load, Memory, PromSample};
use http::{Method, StatusCode};
use serde::Deserialize;
use serde::de::IgnoredAny;
use tokio_util::sync::CancellationToken;

use crate::Cancelled;
use crate::http::{HttpClient, base_url, join};
use crate::text::capped;

/// The largest answer read: 2 MiB.
///
/// A real one is eleven series of about 250 bytes per instance, so 100 instances are under
/// 300 KiB. What an answer costs on top of its body is the parsed series: about 70 bytes
/// each plus the label and value strings kept, so [`MAX_SERIES`] bounds it. Measured as the
/// growth of peak RSS in a fresh process for each worst shape just under the cap, body
/// included (`tests/http.rs::the_worst_answer_is_bounded`, which also counts the test
/// server's own 2 MiB copy): 5.6 MB for empty series (refused at [`MAX_SERIES`]), 4.4 MB for
/// the most realistic series that fit, 4.2 MB for one 2 MiB label. So an answer costs at
/// most about 6 MB.
pub const BODY_CAP: usize = 2 * 1024 * 1024;

/// The most series an answer may hold: 20,000.
///
/// That is eleven per instance for over 1,800 instances. Past it the answer is an error. Without it, 2 MiB of `{},` is 700,000 empty
/// series and cost 24 times the body (review finding N5).
pub const MAX_SERIES: usize = 20_000;

/// The query.
///
/// Each part is labelled with `auspex_metric` so the parts stay apart under
/// `or` (which keeps a right-hand series only when its label set is new). The root
/// filesystem excludes `rootfs`, the initramfs's placeholder that some kernels still list.
pub const QUERY: &str = concat!(
    r#"label_replace(timestamp(node_boot_time_seconds), "auspex_metric", "scraped", "", "")"#,
    r#" or label_replace(node_time_seconds - node_boot_time_seconds, "auspex_metric", "uptime", "", "")"#,
    r#" or label_replace(node_filesystem_size_bytes{mountpoint="/",fstype!="rootfs"}, "auspex_metric", "fs_size", "", "")"#,
    r#" or label_replace(node_filesystem_free_bytes{mountpoint="/",fstype!="rootfs"}, "auspex_metric", "fs_free", "", "")"#,
    r#" or label_replace(node_filesystem_avail_bytes{mountpoint="/",fstype!="rootfs"}, "auspex_metric", "fs_avail", "", "")"#,
    r#" or label_replace(node_load1, "auspex_metric", "load1", "", "")"#,
    r#" or label_replace(node_load5, "auspex_metric", "load5", "", "")"#,
    r#" or label_replace(node_load15, "auspex_metric", "load15", "", "")"#,
    r#" or label_replace(node_memory_MemTotal_bytes, "auspex_metric", "mem_total", "", "")"#,
    r#" or label_replace(node_memory_MemAvailable_bytes, "auspex_metric", "mem_avail", "", "")"#,
);

/// Asks Prometheus for every instance's health and returns the requested ones. Serves the
/// core's `Effect::Prometheus`.
///
/// `url` is the server's base URL (`http` or `https`; a path prefix is kept). `clock` is
/// called once, when the answer has arrived, to compute each sample's age. An instance
/// Prometheus has no series for is absent from the map. Any failure (a bad URL, no
/// connection, a non-200 answer, Prometheus's own error, malformed JSON, the timeout) is an
/// `Err` with a reason to show.
///
/// # Errors
///
/// [`Cancelled`] when `cancel` fired.
pub async fn query(
    client: &HttpClient,
    url: &str,
    instances: &BTreeSet<String>,
    clock: &(dyn Fn() -> SystemTime + Sync),
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Result<BTreeMap<String, PromSample>, String>, Cancelled> {
    let base = match base_url(url) {
        Ok(u) => u,
        Err(e) => return Ok(Err(format!("prometheus: {e}"))),
    };
    let mut url = join(&base, &["api", "v1", "query"]);
    url.query_pairs_mut().append_pair("query", QUERY);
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
        Err(e) => return Ok(Err(format!("prometheus: {e}"))),
    };
    let now = clock();
    // Prometheus answers its own errors with 400/422/503 and a JSON body that says why;
    // read that when there is one.
    let parsed = parse(&body, instances, now);
    Ok(match (status, parsed) {
        (StatusCode::OK, r) => r,
        (s, Err(e)) if e.starts_with("prometheus error") => Err(format!("{e} (HTTP {s})")),
        (s, _) => Err(format!("prometheus answered HTTP {s}")),
    })
}

/// An instant-query answer, typed: only the fields used are kept, and unknown fields are
/// skipped without being built. Deserialising into these instead of a `serde_json::Value`
/// tree is what bounds the memory an answer costs (review finding F7): a tree of tiny
/// values costs about 18 times the body; this costs the label and value strings kept.
#[derive(Deserialize)]
struct Answer {
    status: Option<String>,
    error: Option<String>,
    #[serde(rename = "errorType")]
    error_type: Option<String>,
    data: Option<Data>,
}

#[derive(Deserialize)]
struct Data {
    #[serde(rename = "resultType")]
    result_type: Option<String>,
    #[serde(default, deserialize_with = "capped_series")]
    result: Option<Vec<Series>>,
}

/// The series list, refused (as malformed) past [`MAX_SERIES`] while it is read, so an
/// answer of many tiny series cannot be built first and counted later.
fn capped_series<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<Series>>, D::Error> {
    struct Capped;
    impl<'de> serde::de::Visitor<'de> for Capped {
        type Value = Option<Vec<Series>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "a list of at most {MAX_SERIES} series")
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut v = Vec::new();
            while let Some(s) = seq.next_element::<Series>()? {
                if v.len() == MAX_SERIES {
                    return Err(serde::de::Error::custom(format!(
                        "more than {MAX_SERIES} series"
                    )));
                }
                v.push(s);
            }
            Ok(Some(v))
        }
    }
    d.deserialize_any(Capped)
}

#[derive(Deserialize)]
struct Series {
    #[serde(default)]
    metric: Labels,
    /// `[timestamp, "value"]`; the timestamp is the evaluation time and is not used.
    value: Option<(IgnoredAny, String)>,
}

#[derive(Deserialize, Default)]
struct Labels {
    instance: Option<String>,
    auspex_metric: Option<String>,
}

/// One series' instance, metric and value, or `None` for anything unusable.
fn series(item: &Series) -> Option<(&str, &str, f64)> {
    let instance = item.metric.instance.as_deref()?;
    let which = item.metric.auspex_metric.as_deref()?;
    let v: f64 = item.value.as_ref()?.1.parse().ok()?;
    v.is_finite().then_some((instance, which, v))
}

/// A non-negative finite value as whole units, rounding down; anything else is `None`.
fn whole(v: f64) -> Option<u64> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked non-negative and finite; `as` saturates at u64::MAX"
    )]
    (v.is_finite() && v >= 0.0).then_some(v as u64)
}

/// Parses an instant-query answer into samples for the requested instances.
pub(crate) fn parse(
    body: &[u8],
    instances: &BTreeSet<String>,
    now: SystemTime,
) -> Result<BTreeMap<String, PromSample>, String> {
    // serde quotes the offending value, which is the server's text: hence the cap.
    let doc: Answer = serde_json::from_slice(body)
        .map_err(|e| capped(&format!("prometheus: malformed JSON: {e}")))?;
    match doc.status.as_deref() {
        Some("success") => {}
        Some("error") => {
            let what = doc.error.as_deref().unwrap_or("");
            let kind = doc.error_type.as_deref().unwrap_or("");
            // The prefix goes on after the last line is taken: `query` looks for it.
            return Err(format!(
                "prometheus error: {}",
                capped(&format!("{kind}: {what}"))
            ));
        }
        _ => return Err("prometheus: answer has no status".to_owned()),
    }
    let data = doc.data.ok_or("prometheus: answer has no data")?;
    if data.result_type.as_deref() != Some("vector") {
        return Err("prometheus: answer is not an instant vector".to_owned());
    }
    let result = data.result.ok_or("prometheus: answer has no result list")?;

    // instance -> metric -> value. The first series for a pair wins (two exporters
    // scraping one instance would otherwise be averaged into nonsense).
    let mut by_instance: BTreeMap<&str, BTreeMap<&str, f64>> = BTreeMap::new();
    for item in &result {
        let Some((instance, which, v)) = series(item) else {
            continue;
        };
        if !instances.contains(instance) {
            continue;
        }
        by_instance
            .entry(instance)
            .or_default()
            .entry(which)
            .or_insert(v);
    }

    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let mut out = BTreeMap::new();
    for (instance, m) in by_instance {
        let Some(scraped) = m.get("scraped") else {
            continue;
        };
        // A sample from the future (clock skew) is as fresh as can be.
        let age_seconds = whole((now_secs - scraped).max(0.0)).unwrap_or(0);
        let get = |k: &str| m.get(k).copied().and_then(whole);
        let root_disk = match (get("fs_size"), get("fs_free"), get("fs_avail")) {
            (Some(total), Some(free), Some(avail)) => Some(DiskUsage {
                total_bytes: total,
                used_bytes: total.saturating_sub(free),
                available_bytes: avail,
            }),
            _ => None,
        };
        let load = match (m.get("load1"), m.get("load5"), m.get("load15")) {
            (Some(&one), Some(&five), Some(&fifteen))
                if one >= 0.0 && five >= 0.0 && fifteen >= 0.0 =>
            {
                Some(Load { one, five, fifteen })
            }
            _ => None,
        };
        let memory = match (get("mem_total"), get("mem_avail")) {
            (Some(total_bytes), Some(available_bytes)) => Some(Memory {
                total_bytes,
                available_bytes,
            }),
            _ => None,
        };
        out.insert(
            instance.to_owned(),
            PromSample {
                uptime_seconds: get("uptime"),
                root_disk,
                load,
                memory,
                age_seconds,
            },
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::MAX_REASON;

    #[test]
    fn a_bad_answer_does_not_put_its_body_in_the_reason() {
        let long = "A".repeat(1_000_000);
        for (body, start) in [
            (format!("\"{long}\""), "prometheus: malformed JSON"),
            (
                format!(r#"{{"status":"success","data":"{long}"}}"#),
                "prometheus: malformed JSON",
            ),
            (
                format!(r#"{{"status":"error","errorType":"{long}","error":"{long}"}}"#),
                "prometheus error",
            ),
        ] {
            let e = parse(body.as_bytes(), &BTreeSet::new(), UNIX_EPOCH).unwrap_err();
            assert!(e.starts_with(start), "{e:.80}");
            assert!(
                e.chars().count() <= MAX_REASON + "prometheus error: ".len() && e.ends_with('…'),
                "{e:.300}"
            );
        }
    }

    #[test]
    fn an_error_of_several_lines_keeps_its_prefix_and_last_line() {
        let body =
            br#"{"status":"error","errorType":"x","error":"several errors:\nquery timed out"}"#;
        assert_eq!(
            parse(body, &BTreeSet::new(), UNIX_EPOCH).unwrap_err(),
            "prometheus error: query timed out"
        );
    }
}
