//! Sprite and organization usage for `thegn fleet cost`: CPU seconds and
//! reserved GB-hours from the Sprites usage API. Runs only from the explicit verb.

use anyhow::{Result, anyhow};

use crate::provider::{CONTROL_TIMEOUT, redacted_transport_error, response_json};

/// One sprite's usage since a start time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpriteUsage {
    pub cpu_seconds: f64,
    pub reserved_gb_hours: f64,
    /// The API reported an incomplete window.
    pub partial: bool,
}

/// One usage reply with its observation metadata.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageReading {
    pub usage: SpriteUsage,
    /// The newest non-null `last_recorded_at` among the buckets (sanitized:
    /// [0-9A-Za-z:.+-], at most 40 chars).
    pub last_recorded_at: Option<String>,
    /// True when any bucket has a non-null `last_recorded_at`, or carries
    /// nonzero CPU or memory (legacy shape).
    pub reported: bool,
}

/// Reserved GB-hours from memory byte-seconds (`byte_sec / 2^30 / 3600`).
/// Non-finite or negative input yields 0 so no NaN ever reaches the output.
pub fn gb_hours_from_byte_seconds(byte_sec: f64) -> f64 {
    if !byte_sec.is_finite() || byte_sec < 0.0 {
        return 0.0;
    }
    byte_sec / (1u64 << 30) as f64 / 3600.0
}

fn num(bucket: &serde_json::Value, keys: &[&str]) -> f64 {
    keys.iter()
        .find_map(|k| bucket.get(*k).and_then(serde_json::Value::as_f64))
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0)
}

fn recorded_at(value: &serde_json::Value) -> Option<String> {
    value.as_str().map(|value| {
        value
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '+' | '-'))
            .take(40)
            .collect()
    })
}

fn has_nonzero(bucket: &serde_json::Value, keys: &[&str]) -> bool {
    keys.iter().any(|key| {
        bucket
            .get(*key)
            .and_then(serde_json::Value::as_f64)
            .is_some_and(|value| value.is_finite() && value != 0.0)
    })
}

/// Parse a usage response: `{"usage":[{cpu_time_sec,
/// reserved_memory_byte_sec}…], "partial": bool}`. Buckets are summed.
pub fn parse_usage(v: &serde_json::Value) -> Result<SpriteUsage> {
    parse_usage_reading(v).map(|reading| reading.usage)
}

/// Parse a usage response together with the API's observation metadata.
pub fn parse_usage_reading(v: &serde_json::Value) -> Result<UsageReading> {
    let buckets = v
        .get("usage")
        .or_else(|| v.get("buckets"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow!("sprites usage response has no usage or buckets array"))?;
    let mut cpu = 0.0;
    let mut byte_sec = 0.0;
    let mut last_recorded_at = None;
    let mut reported = false;
    for b in buckets {
        cpu += num(b, &["cpu_time_sec", "cpu_seconds", "cpu_sec"]);
        byte_sec += num(
            b,
            &[
                "reserved_memory_byte_sec",
                "memory_byte_seconds",
                "reserved_byte_seconds",
                "byte_sec",
                "byte_seconds",
            ],
        );
        if let Some(value) = b.get("last_recorded_at").filter(|value| !value.is_null()) {
            reported = true;
            if let Some(value) = recorded_at(value)
                && last_recorded_at
                    .as_ref()
                    .is_none_or(|old: &String| value.as_str() > old.as_str())
            {
                last_recorded_at = Some(value);
            }
        }
        reported |= has_nonzero(b, &["cpu_time_sec", "cpu_seconds", "cpu_sec"])
            || has_nonzero(
                b,
                &[
                    "reserved_memory_byte_sec",
                    "memory_byte_seconds",
                    "reserved_byte_seconds",
                    "byte_sec",
                    "byte_seconds",
                ],
            );
    }
    Ok(UsageReading {
        usage: SpriteUsage {
            cpu_seconds: if cpu.is_finite() { cpu } else { 0.0 },
            reserved_gb_hours: gb_hours_from_byte_seconds(byte_sec),
            partial: v
                .get("partial")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        },
        last_recorded_at,
        reported,
    })
}

/// The usage window start for a sprite created at `created_at_secs`, floored
/// to its UTC hour.
pub fn usage_window_start(created_at_secs: i64) -> i64 {
    // Saturate: a corrupt `created_at` near `i64::MIN` must not overflow.
    created_at_secs.saturating_sub(created_at_secs.rem_euclid(3600))
}

/// The first day of the UTC month containing `now_secs`, at 00:00 UTC.
pub fn month_start_utc(now_secs: i64) -> i64 {
    use chrono::{Datelike, TimeZone};

    let now = chrono::DateTime::<chrono::Utc>::from_timestamp(now_secs, 0).unwrap_or_else(|| {
        chrono::Utc
            .timestamp_opt(0, 0)
            .single()
            .expect("epoch is valid")
    });
    chrono::Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .expect("the first day of a UTC month is valid")
        .timestamp()
}

/// Build the organization usage URL (`GET /v1/usage?start=…`).
pub(crate) fn account_usage_url(base: &str, start_rfc3339: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base)?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("sprites: invalid usage URL"))?
        .pop_if_empty()
        .push("usage");
    url.query_pairs_mut().append_pair("start", start_rfc3339);
    Ok(url)
}

impl crate::provider::SpritesProvider {
    /// Usage and observation metadata for sprite `name` since `start_rfc3339`.
    pub async fn usage_reading_since(
        &self,
        name: &str,
        start_rfc3339: &str,
    ) -> Result<Option<UsageReading>> {
        let http = self.sprites_http()?;
        // `.` and `..` would be dropped as path segments below, turning the
        // per-sprite request into the organization total.
        crate::vps::registry::checked_name(name)
            .map_err(|_| anyhow!("sprites: invalid sprite name"))?;
        let mut url = reqwest::Url::parse(http.base)?;
        url.path_segments_mut()
            .map_err(|_| anyhow!("sprites: invalid usage URL"))?
            .pop_if_empty()
            .push("usage")
            .push(name);
        url.query_pairs_mut().append_pair("start", start_rfc3339);
        let resp = http
            .client
            .get(url)
            .bearer_auth(http.token)
            .headers(sprites_headers(http.api_version))
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await
            .map_err(|error| redacted_transport_error("sprites", "usage request", &error))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        anyhow::ensure!(
            resp.status().is_success(),
            "sprites usage failed ({})",
            resp.status()
        );
        let body = response_json(resp, "sprites", "usage").await?;
        parse_usage_reading(&body).map(Some)
    }

    /// Organization usage totals since `start_rfc3339` (`GET /v1/usage?start=…`, no
    /// interval: one total). Never wakes a sprite. Runs only from `thegn fleet cost`.
    pub async fn account_usage_since(&self, start_rfc3339: &str) -> Result<UsageReading> {
        let http = self.sprites_http()?;
        let url = account_usage_url(http.base, start_rfc3339)?;
        let resp = http
            .client
            .get(url)
            .bearer_auth(http.token)
            .headers(sprites_headers(http.api_version))
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                redacted_transport_error("sprites", "account usage request", &error)
            })?;
        anyhow::ensure!(
            resp.status().is_success(),
            "sprites account usage failed ({})",
            resp.status()
        );
        let body = response_json(resp, "sprites", "account usage").await?;
        parse_usage_reading(&body)
    }

    /// Usage for sprite `name` since `start_rfc3339` (`None` = the sprite is
    /// unknown to the API, a 404).
    pub async fn usage_since(
        &self,
        name: &str,
        start_rfc3339: &str,
    ) -> Result<Option<SpriteUsage>> {
        self.usage_reading_since(name, start_rfc3339)
            .await
            .map(|reading| reading.map(|reading| reading.usage))
    }
}

fn sprites_headers(api_version: u8) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if api_version == 2 {
        headers.insert(
            reqwest::header::HeaderName::from_static("sprites-api-version"),
            reqwest::header::HeaderValue::from_static("2026-12-01"),
        );
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_two_buckets_and_partial() {
        let v = serde_json::json!({
            "start": "2026-01-01T00:00:00Z",
            "end": "2026-01-01T02:00:00Z",
            "interval": "hour",
            "usage": [
                {
                    "start": "2026-01-01T00:00:00Z",
                    "end": "2026-01-01T01:00:00Z",
                    "last_recorded_at": "2026-01-01T01:00:00Z",
                    "cpu_time_sec": 3600.0,
                    "reserved_memory_byte_sec": 1073741824.0 * 3600.0,
                    "sprite_ref": "sprite-a"
                },
                {
                    "start": "2026-01-01T01:00:00Z",
                    "end": "2026-01-01T02:00:00Z",
                    "last_recorded_at": "2026-01-01T02:00:00Z",
                    "cpu_time_sec": 1800.0,
                    "reserved_memory_byte_sec": 1073741824.0 * 7200.0,
                    "sprite_ref": "sprite-a"
                }
            ],
            "partial": true
        });
        let u = parse_usage(&v).unwrap();
        assert_eq!(u.cpu_seconds, 5400.0);
        assert!((u.reserved_gb_hours - 3.0).abs() < 1e-9);
        assert!(u.partial);
    }

    #[test]
    fn empty_usage_parses_as_zero() {
        let u = parse_usage(&serde_json::json!({"usage": []})).unwrap();

        assert_eq!(u.cpu_seconds, 0.0);
        assert_eq!(u.reserved_gb_hours, 0.0);
    }

    #[test]
    fn legacy_buckets_shape_still_parses() {
        let old = serde_json::json!({
            "buckets": [{"cpu_seconds": 10.0, "memory_byte_seconds": 1073741824.0 * 3600.0}]
        });
        let u = parse_usage(&old).unwrap();
        assert_eq!(u.cpu_seconds, 10.0);
        assert!((u.reserved_gb_hours - 1.0).abs() < 1e-9);
    }

    #[test]
    fn byte_seconds_convert_and_never_nan() {
        assert_eq!(
            gb_hours_from_byte_seconds((1u64 << 30) as f64 * 3600.0),
            1.0
        );
        assert_eq!(gb_hours_from_byte_seconds(f64::NAN), 0.0);
        assert_eq!(gb_hours_from_byte_seconds(-5.0), 0.0);
    }

    #[test]
    fn missing_usage_and_buckets_is_an_error() {
        let error = parse_usage(&serde_json::json!({})).unwrap_err().to_string();

        assert!(error.contains("usage"));
        assert!(error.contains("buckets"));
    }

    #[test]
    fn reading_without_observations_is_not_reported() {
        let reading = parse_usage_reading(&serde_json::json!({
            "usage": [
                {"last_recorded_at": null, "cpu_time_sec": 0.0,
                 "reserved_memory_byte_sec": 0.0}
            ]
        }))
        .unwrap();

        assert!(!reading.reported);
        assert_eq!(reading.last_recorded_at, None);
    }

    #[test]
    fn reading_picks_newest_last_recorded_at_and_sanitizes() {
        let reading = parse_usage_reading(&serde_json::json!({
            "usage": [
                {"last_recorded_at": "2026-01-01T01:00:00Z\u{0007}"},
                {"last_recorded_at": "2026-01-01T02:00:00Z"},
                {"last_recorded_at": "2025/12/31"}
            ]
        }))
        .unwrap();

        assert_eq!(
            reading.last_recorded_at.as_deref(),
            Some("2026-01-01T02:00:00Z")
        );
        assert!(reading.reported);
    }

    #[test]
    fn legacy_buckets_count_as_reported_when_nonzero() {
        let reading = parse_usage_reading(&serde_json::json!({
            "buckets": [{"cpu_seconds": 10.0, "memory_byte_seconds": 0.0}]
        }))
        .unwrap();

        assert!(reading.reported);
    }

    #[tokio::test]
    async fn usage_reading_since_refuses_dot_segment_names() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Answers every request with an organization-style usage total.
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                sock.read(&mut buf).await.unwrap_or_default(); // best-effort: drain the request
                let body = r#"{"usage":[{"cpu_time_sec":99.0}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(response.as_bytes())
                    .await
                    .unwrap_or_default(); // best-effort: the client may have gone
            }
        });
        let provider =
            crate::provider::SpritesProvider::new(&format!("http://{addr}"), "tok-secret", "owned");
        for name in [".", "..", "a/b"] {
            let result = provider
                .usage_reading_since(name, "2026-01-01T00:00:00Z")
                .await;
            assert!(
                result
                    .as_ref()
                    .is_err_and(|error| error.to_string().contains("invalid sprite name")),
                "{name:?} must not read another URL's usage: {result:?}"
            );
        }
        assert!(
            provider
                .usage_reading_since("valid-name", "2026-01-01T00:00:00Z")
                .await
                .is_ok(),
            "the mock API should accept a valid name"
        );
        server.abort();
    }

    #[test]
    fn window_start_floors_to_the_hour() {
        assert_eq!(usage_window_start(3599), 0);
        assert_eq!(usage_window_start(3600), 3600);
        assert_eq!(usage_window_start(7322), 7200);
        assert_eq!(usage_window_start(-1), -3600);
        assert_eq!(usage_window_start(i64::MIN), i64::MIN);
        // i64::MIN + 1808 is the lowest hour boundary; anything below saturates.
        assert_eq!(usage_window_start(i64::MIN + 1807), i64::MIN);
        assert_eq!(usage_window_start(i64::MIN + 1808), i64::MIN + 1808);
    }

    #[test]
    fn account_usage_url_has_start_and_no_group_by() {
        let url = account_usage_url("https://api.sprites.dev/v1/", "2026-01-01T00:00:00Z").unwrap();

        assert_eq!(url.path(), "/v1/usage");
        assert_eq!(url.query(), Some("start=2026-01-01T00%3A00%3A00Z"));
        assert!(!url.as_str().contains("group_by"));
    }

    #[test]
    fn month_start_utc_floors_to_the_first() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-02-19T17:42:11Z")
            .unwrap()
            .timestamp();

        assert_eq!(
            month_start_utc(now),
            chrono::DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z")
                .unwrap()
                .timestamp()
        );
    }
}
