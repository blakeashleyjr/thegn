//! Backend health tracking: an in-memory exhaustion map + per-class backoff
//! (from `thegn_core::backoff`).
//!
//! Health is **in-memory only** — a daemon restart clears cooldowns and lanes
//! are re-probed on the next request. (The resurrection's two DB tables are
//! accounting-only; no `model_proxy_health` table exists, by design.) The
//! Claude-Max credential-file gating from the pre-alpha proxy is not restored.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use thegn_core::backoff::{backoff_config_for, backoff_from_config, classify_exhaustion};

/// An in-memory exhaustion marker.
#[derive(Clone, Debug)]
struct Marker {
    reason: String,
    next_probe_ms: i64,
    consecutive_failures: i64,
}

/// Tracks which backends are cooled down and until when.
#[derive(Default)]
pub struct Health {
    markers: Mutex<HashMap<(String, String), Marker>>,
}

/// Formats a status identity that stays unique when the backend itself contains
/// `:` or `\`: escaping the backend leaves the first unescaped colon as the
/// backend/model boundary while ordinary identities keep the `backend:model`
/// spelling.
pub(crate) fn status_identity(backend: &str, model: &str) -> String {
    let escaped_bytes = backend
        .bytes()
        .filter(|byte| matches!(*byte, b'\\' | b':'))
        .count();
    let mut out = String::with_capacity(backend.len() + escaped_bytes + model.len() + 1);
    for ch in backend.chars() {
        if matches!(ch, '\\' | ':') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push(':');
    out.push_str(model);
    out
}

fn key(backend: &str, model: &str) -> (String, String) {
    (backend.to_string(), model.to_string())
}

impl Health {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `(backend, model)` is currently cooled down at `now_ms`.
    pub fn is_exhausted(&self, backend: &str, model: &str, now_ms: i64) -> bool {
        let markers = self
            .markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        markers
            .get(&key(backend, model))
            .is_some_and(|m| now_ms < m.next_probe_ms)
    }

    /// When `(backend, model)` is next probed, if it carries a cooldown marker.
    pub fn next_probe_ms(&self, backend: &str, model: &str) -> Option<i64> {
        let markers = self
            .markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        markers.get(&key(backend, model)).map(|m| m.next_probe_ms)
    }

    /// Marks a backend exhausted, classifying the reason and applying the
    /// per-class backoff. When `until_ms` is given (a precise upstream reset), it
    /// overrides the computed cooldown.
    pub fn mark_exhausted(
        &self,
        backend: &str,
        model: &str,
        reason: &str,
        until_ms: Option<i64>,
        now_ms: i64,
    ) {
        let kind = classify_exhaustion(reason, 0);
        let mut markers = self
            .markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let k = key(backend, model);
        let consecutive = markers
            .get(&k)
            .map(|m| m.consecutive_failures + 1)
            .unwrap_or(0);
        let next_probe_ms = match until_ms {
            Some(t) => t,
            None => {
                let backoff = backoff_from_config(backoff_config_for(kind), consecutive as u32);
                now_ms.saturating_add(thegn_core::time_policy::saturating_i64(backoff.as_millis()))
            }
        };
        markers.insert(
            k,
            Marker {
                reason: reason.to_string(),
                next_probe_ms,
                consecutive_failures: consecutive,
            },
        );
    }

    /// Briefly parks a backend after a stream-path soft failure (TTFB timeout /
    /// empty completion). Short, escalating, never permanent.
    pub fn mark_soft_cooldown(
        &self,
        backend: &str,
        model: &str,
        reason: &str,
        base: Duration,
        now_ms: i64,
    ) {
        if base.is_zero() {
            return;
        }
        let mut markers = self
            .markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let k = key(backend, model);
        let consecutive = markers
            .get(&k)
            .map(|m| m.consecutive_failures + 1)
            .unwrap_or(0);
        let cfg = thegn_core::backoff::BackoffConfig {
            initial: base,
            multiplier: 2.0,
            ceiling: base * 8,
            jitter: 0.2,
        };
        let backoff = backoff_from_config(cfg, consecutive as u32);
        markers.insert(
            k,
            Marker {
                reason: reason.to_string(),
                next_probe_ms: now_ms
                    .saturating_add(thegn_core::time_policy::saturating_i64(backoff.as_millis())),
                consecutive_failures: consecutive,
            },
        );
    }

    /// Clears the marker and failure counter on a successful request.
    pub fn record_success(&self, backend: &str, model: &str) {
        let mut markers = self
            .markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        markers.remove(&key(backend, model));
    }

    /// A snapshot of exhausted backends for the status endpoints:
    /// `(identity, reason, next_probe_ms, healthy_now)`.
    pub fn status(&self, now_ms: i64) -> Vec<(String, String, i64, bool)> {
        let markers = self
            .markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        markers
            .iter()
            .map(|((backend, model), m)| {
                (
                    status_identity(backend, model),
                    m.reason.clone(),
                    m.next_probe_ms,
                    now_ms >= m.next_probe_ms,
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_and_clear() {
        let h = Health::new();
        assert!(!h.is_exhausted("openrouter", "m", 1000));
        h.mark_exhausted("openrouter", "m", "HTTP 429 (rate limit)", None, 1000);
        assert!(h.is_exhausted("openrouter", "m", 1000));
        h.record_success("openrouter", "m");
        assert!(!h.is_exhausted("openrouter", "m", 1000));
    }

    #[test]
    fn next_probe_ms_reports_marker_and_none_when_healthy() {
        let h = Health::new();
        assert_eq!(h.next_probe_ms("p", "m"), None);
        h.mark_exhausted("p", "m", "HTTP 429 (rate limit)", Some(5_000), 0);
        assert_eq!(h.next_probe_ms("p", "m"), Some(5_000));
        assert_eq!(h.next_probe_ms("p", "other"), None);
        h.record_success("p", "m");
        assert_eq!(h.next_probe_ms("p", "m"), None);
    }

    #[test]
    fn until_overrides_cooldown() {
        let h = Health::new();
        h.mark_exhausted("p", "m", "HTTP 429 (rate limit)", Some(5_000), 0);
        assert!(h.is_exhausted("p", "m", 4_999));
        assert!(!h.is_exhausted("p", "m", 5_000));
    }

    #[test]
    fn soft_cooldown_parks_briefly() {
        let h = Health::new();
        h.mark_soft_cooldown("p", "m", "stream empty", Duration::from_millis(100), 0);
        assert!(h.is_exhausted("p", "m", 0));
        h.record_success("p", "m");
        h.mark_soft_cooldown("p", "m", "x", Duration::ZERO, 0);
        assert!(!h.is_exhausted("p", "m", 0));
    }

    #[test]
    fn markers_are_indexed_by_backend_and_model_without_composite_key_collisions() {
        let h = Health::new();
        h.mark_exhausted("worktree:/a", "m", "HTTP 429 (rate limit)", Some(10), 0);
        let markers = h.markers.lock().unwrap();
        assert!(markers.contains_key(&("worktree:/a".to_string(), "m".to_string())));
    }

    #[test]
    fn record_success_removes_the_backend_model_entry() {
        let h = Health::new();
        h.mark_exhausted("p", "m1", "HTTP 429 (rate limit)", Some(5_000), 0);
        h.mark_exhausted("p", "m2", "HTTP 429 (rate limit)", Some(5_000), 0);
        h.record_success("p", "m1");
        assert!(!h.is_exhausted("p", "m1", 0));
        assert!(h.is_exhausted("p", "m2", 0));
        h.record_success("p", "m2");
        assert!(h.markers.lock().unwrap().is_empty());
    }

    #[test]
    fn status_reports_markers() {
        let h = Health::new();
        h.mark_exhausted("p", "m", "HTTP 402 (payment)", None, 0);
        let snap = h.status(0);
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, "p:m");
        assert!(!snap[0].3); // still cooling
    }

    #[test]
    fn status_identities_stay_unique_for_colon_ambiguous_pairs() {
        let h = Health::new();
        h.mark_exhausted("p:a", "b", "first", Some(10), 0);
        h.mark_exhausted("p", "a:b", "second", Some(20), 0);
        let snap = h.status(0);
        assert_eq!(snap.len(), 2);
        let first = snap.iter().find(|row| row.0 == "p\\:a:b").unwrap();
        assert_eq!(first.1, "first");
        assert_eq!(first.2, 10);
        let second = snap.iter().find(|row| row.0 == "p:a:b").unwrap();
        assert_eq!(second.1, "second");
        assert_eq!(second.2, 20);

        h.record_success("p:a", "b");
        let snap = h.status(0);
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, "p:a:b");
        assert_eq!(snap[0].1, "second");
    }

    #[test]
    fn backend_model_key_does_not_collide_across_colons() {
        let h = Health::new();
        h.mark_exhausted("a", "b:c", "HTTP 429 (rate limit)", Some(5_000), 0);
        assert!(h.is_exhausted("a", "b:c", 0));
        assert!(!h.is_exhausted("a:b", "c", 0));
        h.record_success("a:b", "c");
        assert!(h.is_exhausted("a", "b:c", 0));
    }

    #[test]
    fn poisoned_marker_lock_is_recovered_for_later_requests() {
        let h = Health::new();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _markers = h.markers.lock().unwrap();
                panic!("poison the test mutex");
            }))
            .is_err()
        );

        h.mark_exhausted("p", "m", "HTTP 429 (rate limit)", Some(5_000), 0);
        assert!(h.is_exhausted("p", "m", 4_999));
        assert_eq!(h.status(0).len(), 1);
        h.record_success("p", "m");
        assert!(!h.is_exhausted("p", "m", 0));
    }

    #[test]
    fn outage_request_id_uses_server_error_backoff_in_health() {
        let h = Health::new();
        let (_, reason) =
            thegn_core::proxy::classify::classify_response(503, b"request req_14012 failed");
        h.mark_exhausted("p", "m", &reason, None, 0);
        let snap = h.status(0);
        let cooldown_ms = snap[0].2;
        assert!((7_000..=13_000).contains(&cooldown_ms));
    }
}
