//! Minimal, dependency-free Prometheus text exposition — the same hand-rendered
//! approach as the Go `metrics.go` (no Prometheus SDK). Milestone 1 tracks the
//! headline counters; labelled per-backend families can be layered on later.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;

/// Cumulative-histogram bucket upper bounds for request duration, in millis
/// (rendered as seconds — the same spread as the Go proxy's
/// `model_proxy_request_duration_seconds`).
const DURATION_BUCKETS_MS: [u64; 12] = [
    100, 250, 500, 1_000, 2_500, 5_000, 10_000, 30_000, 60_000, 120_000, 300_000, 600_000,
];

#[derive(Default)]
struct DurationHist {
    /// Count per bucket (same index as [`DURATION_BUCKETS_MS`]); values over
    /// the largest bound only land in `+Inf` (i.e. `count`).
    buckets: [u64; DURATION_BUCKETS_MS.len()],
    sum_ms: u64,
    count: u64,
}

#[derive(Default)]
pub struct Metrics {
    // Keyed by label tuple rendered as a stable string, value = counter.
    requests: Mutex<BTreeMap<String, u64>>,
    backend_attempts: Mutex<BTreeMap<String, u64>>,
    fallthroughs: Mutex<BTreeMap<String, u64>>,
    tokens: Mutex<BTreeMap<String, u64>>,
    cost_micros: Mutex<BTreeMap<String, u64>>, // USD * 1e6 to stay integer
    tokens_saved: Mutex<BTreeMap<String, u64>>,
    durations: Mutex<DurationHist>,
}

fn bump(map: &Mutex<BTreeMap<String, u64>>, label: String, by: u64) {
    let mut map = map.lock().unwrap();
    let counter = map.entry(label).or_insert(0);
    *counter = counter.saturating_add(by);
}

/// Escapes a Prometheus label value (`\\`, `"` and newline). Plain labels borrow
/// the original string so the common case allocates nothing.
pub(crate) fn escape_label(value: &str) -> Cow<'_, str> {
    if !value
        .bytes()
        .any(|b| matches!(b, b'\\' | b'"' | b'\n'))
    {
        return Cow::Borrowed(value);
    }
    let mut escaped = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    Cow::Owned(escaped)
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inc_request(&self, route: &str, backend: &str, outcome: &str) {
        bump(
            &self.requests,
            format!(
                "route=\"{}\",backend=\"{}\",outcome=\"{}\"",
                escape_label(route),
                escape_label(backend),
                escape_label(outcome)
            ),
            1,
        );
    }

    pub fn inc_backend_attempt(&self, backend: &str, outcome: &str) {
        bump(
            &self.backend_attempts,
            format!(
                "backend=\"{}\",outcome=\"{}\"",
                escape_label(backend),
                escape_label(outcome)
            ),
            1,
        );
    }

    pub fn inc_fallthrough(&self, backend: &str, reason: &str) {
        bump(
            &self.fallthroughs,
            format!(
                "backend=\"{}\",reason=\"{}\"",
                escape_label(backend),
                escape_label(reason)
            ),
            1,
        );
    }

    pub fn add_tokens(&self, backend: &str, kind: &str, n: u64) {
        if n > 0 {
            bump(
                &self.tokens,
                format!(
                    "backend=\"{}\",type=\"{}\"",
                    escape_label(backend),
                    escape_label(kind)
                ),
                n,
            );
        }
    }

    pub fn add_cost(&self, backend: &str, source: &str, usd: f64) {
        if usd > 0.0 {
            bump(
                &self.cost_micros,
                format!(
                    "backend=\"{}\",source=\"{}\"",
                    escape_label(backend),
                    escape_label(source)
                ),
                (usd * 1e6) as u64,
            );
        }
    }

    /// Records estimated tokens removed by in-flight compression (group W).
    pub fn add_tokens_saved(&self, backend: &str, n: u64) {
        if n > 0 {
            bump(
                &self.tokens_saved,
                format!("backend=\"{}\"", escape_label(backend)),
                n,
            );
        }
    }

    /// Records one served request's wall-clock duration.
    pub fn observe_duration(&self, ms: i64) {
        let ms = ms.max(0) as u64;
        let mut h = self.durations.lock().unwrap();
        for (i, bound) in DURATION_BUCKETS_MS.iter().enumerate() {
            if ms <= *bound {
                h.buckets[i] += 1;
            }
        }
        h.sum_ms += ms;
        h.count += 1;
    }

    /// Renders all families in Prometheus text exposition format.
    pub fn render(&self) -> String {
        let mut out = String::new();
        render_counter(
            &mut out,
            "model_proxy_requests_total",
            "Completed client requests.",
            &self.requests,
            1.0,
        );
        render_counter(
            &mut out,
            "model_proxy_backend_attempts_total",
            "Backend attempts per outcome.",
            &self.backend_attempts,
            1.0,
        );
        render_counter(
            &mut out,
            "model_proxy_fallthroughs_total",
            "Fall-throughs per reason.",
            &self.fallthroughs,
            1.0,
        );
        render_counter(
            &mut out,
            "model_proxy_tokens_total",
            "Tokens observed.",
            &self.tokens,
            1.0,
        );
        render_counter(
            &mut out,
            "model_proxy_cost_usd_total",
            "Estimated spend in USD.",
            &self.cost_micros,
            1e-6,
        );
        render_counter(
            &mut out,
            "model_proxy_tokens_saved_total",
            "Estimated tokens removed by in-flight compression.",
            &self.tokens_saved,
            1.0,
        );
        self.render_duration_histogram(&mut out);
        out
    }

    fn render_duration_histogram(&self, out: &mut String) {
        let h = self.durations.lock().unwrap();
        let name = "model_proxy_request_duration_seconds";
        writeln!(
            out,
            "# HELP {name} Served request duration.\n# TYPE {name} histogram"
        )
        .expect("writing to String cannot fail");
        for (i, bound) in DURATION_BUCKETS_MS.iter().enumerate() {
            writeln!(
                out,
                "{name}_bucket{{le=\"{}\"}} {}",
                *bound as f64 / 1000.0,
                h.buckets[i]
            )
            .expect("writing to String cannot fail");
        }
        writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {}", h.count)
            .expect("writing to String cannot fail");
        writeln!(out, "{name}_sum {}", h.sum_ms as f64 / 1000.0)
            .expect("writing to String cannot fail");
        writeln!(out, "{name}_count {}", h.count).expect("writing to String cannot fail");
    }
}

fn render_counter(
    out: &mut String,
    name: &str,
    help: &str,
    map: &Mutex<BTreeMap<String, u64>>,
    scale: f64,
) {
    let map = map.lock().unwrap();
    writeln!(out, "# HELP {name} {help}\n# TYPE {name} counter")
        .expect("writing to String cannot fail");
    if map.is_empty() {
        writeln!(out, "{name} 0").expect("writing to String cannot fail");
        return;
    }
    for (labels, v) in map.iter() {
        if scale == 1.0 {
            writeln!(out, "{name}{{{labels}}} {v}").expect("writing to String cannot fail");
        } else {
            writeln!(out, "{name}{{{labels}}} {}", *v as f64 * scale)
                .expect("writing to String cannot fail");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_labels_borrow_and_special_characters_still_escape() {
        let plain = "backend-1:route_a";
        assert!(
            matches!(escape_label(plain), std::borrow::Cow::Borrowed(label) if label == plain)
        );
        assert_eq!(escape_label("a\\b\"c\nd").as_ref(), "a\\\\b\\\"c\\nd");
    }

    #[test]
    fn token_metrics_saturate_instead_of_wrapping() {
        let metrics = Metrics::new();
        metrics.add_tokens("fixture", "prompt", u64::MAX);
        metrics.add_tokens("fixture", "prompt", 1);

        assert_eq!(
            metrics
                .tokens
                .lock()
                .unwrap()
                .get("backend=\"fixture\",type=\"prompt\"")
                .copied(),
            Some(u64::MAX)
        );
    }
}
