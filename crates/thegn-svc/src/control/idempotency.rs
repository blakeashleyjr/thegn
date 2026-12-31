//! In-memory idempotency cache for HTTP session input requests.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use tokio::sync::watch;

/// How long a completed input key remains available for replay.
pub const INPUT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(600);
/// Shortest accepted input key.
// mechanism: part of the published `sessions.input` key format
pub const INPUT_KEY_MIN_LEN: usize = 16;
/// Longest accepted input key.
// mechanism: part of the published `sessions.input` key format
pub const INPUT_KEY_MAX_LEN: usize = 64;
/// Maximum number of input keys retained by one daemon.
pub const INPUT_IDEMPOTENCY_CAP: usize = 1_000;

type Key = (String, String, String);

/// Response retained for a completed request and shared with concurrent retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayResponse {
    pub status: u16,
    pub body: serde_json::Value,
}

/// Shared, bounded replay cache for HTTP session input requests.
#[derive(Clone, Default)]
pub struct InputIdempotency(Arc<Mutex<Cache>>);

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Entry>,
    order: VecDeque<(Key, u64, Instant)>,
    next_id: u64,
}

struct Entry {
    body: [u8; 32],
    id: u64,
    result: Option<ReplayResponse>,
    notify: watch::Sender<Option<ReplayResponse>>,
}

/// Result of starting or joining an idempotent input request.
pub enum Begin {
    Fresh(Reservation),
    Replay(ReplayResponse),
    Wait(watch::Receiver<Option<ReplayResponse>>),
    Mismatch,
    Full,
}

/// Owns one pending cache reservation. Dropping it releases only that reservation.
pub struct Reservation {
    cache: InputIdempotency,
    key: Key,
    id: u64,
    settled: bool,
}

impl Reservation {
    /// Retain the first response and wake retries waiting on this reservation.
    pub fn finish(mut self, response: ReplayResponse) {
        let mut cache = lock(&self.cache.0);
        if let Some(entry) = cache.entries.get_mut(&self.key)
            && entry.id == self.id
        {
            entry.result = Some(response.clone());
            let at = Instant::now();
            drop(entry.notify.send_replace(Some(response)));
            cache.order.push_back((self.key.clone(), self.id, at));
            evict_expired(&mut cache, at);
        }
        self.settled = true;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.settled {
            let mut cache = lock(&self.cache.0);
            if cache
                .entries
                .get(&self.key)
                .is_some_and(|entry| entry.id == self.id)
                && let Some(entry) = cache.entries.remove(&self.key)
            {
                drop(entry.notify.send_replace(Some(ReplayResponse {
                    status: 503,
                    body: serde_json::json!({"error":"request was cancelled","code":"unavailable"}),
                })));
            }
            cache
                .order
                .retain(|(key, id, _)| key != &self.key || *id != self.id);
        }
    }
}

/// Check that a key has the accepted length and URL-safe character set.
pub fn valid_key(key: &str) -> bool {
    (INPUT_KEY_MIN_LEN..=INPUT_KEY_MAX_LEN).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

impl InputIdempotency {
    /// Start or inspect a request, hashing the request body without retaining it.
    pub fn begin(&self, pairing: &str, session: &str, key: &str, body: [u8; 32]) -> Begin {
        let now = Instant::now();
        let mut cache = lock(&self.0);
        evict_expired(&mut cache, now);
        let cache_key = (pairing.to_owned(), session.to_owned(), key.to_owned());
        if let Some(entry) = cache.entries.get(&cache_key) {
            return if entry.body != body {
                Begin::Mismatch
            } else if let Some(response) = &entry.result {
                Begin::Replay(response.clone())
            } else {
                Begin::Wait(entry.notify.subscribe())
            };
        }

        while cache.entries.len() >= INPUT_IDEMPOTENCY_CAP {
            let Some((old_key, id, _)) = cache.order.pop_front() else {
                return Begin::Full;
            };
            remove_if_current(&mut cache, &old_key, id);
        }

        cache.next_id = cache.next_id.wrapping_add(1);
        let id = cache.next_id;
        let (notify, _) = watch::channel(None);
        cache.entries.insert(
            cache_key.clone(),
            Entry {
                body,
                id,
                result: None,
                notify,
            },
        );
        Begin::Fresh(Reservation {
            cache: self.clone(),
            key: cache_key,
            id,
            settled: false,
        })
    }

    /// Number of keys currently retained.
    pub fn len(&self) -> usize {
        lock(&self.0).entries.len()
    }

    /// Whether the cache currently has no keys.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Hash request bytes so the HTTP body is never retained in the cache.
pub fn body_hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn evict_expired(cache: &mut Cache, now: Instant) {
    while let Some((_, _, at)) = cache.order.front()
        && now.saturating_duration_since(*at) >= INPUT_IDEMPOTENCY_TTL
    {
        let (old_key, id, _) = cache.order.pop_front().expect("front was present");
        remove_if_current(cache, &old_key, id);
    }
}

fn remove_if_current(cache: &mut Cache, key: &Key, id: u64) {
    if cache
        .entries
        .get(key)
        .is_some_and(|entry| entry.id == id && entry.result.is_some())
    {
        cache.entries.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_key_bounds() {
        assert!(valid_key(&"k".repeat(16)));
        assert!(valid_key(&"k".repeat(64)));
        assert!(!valid_key(&"k".repeat(15)));
        assert!(!valid_key(&"k".repeat(65)));
        for invalid in ["+", "/", "=", "é"] {
            assert!(!valid_key(&format!("{}{}", "k".repeat(15), invalid)));
        }
    }

    #[test]
    fn pending_entry_survives_eviction_pressure_and_replays_to_waiter() {
        let cache = InputIdempotency::default();
        let hash = body_hash(b"input");
        let reservation = match cache.begin("p", "s", "key-123456789012", hash) {
            Begin::Fresh(reservation) => reservation,
            _ => panic!("expected reservation"),
        };
        for index in 0..INPUT_IDEMPOTENCY_CAP {
            let key = format!("other-{index:012}");
            let Begin::Fresh(reservation) = cache.begin("p", "s", &key, hash) else {
                panic!("expected reservation")
            };
            reservation.finish(ReplayResponse {
                status: 200,
                body: serde_json::json!({"sent":true}),
            });
        }
        let Begin::Wait(waiter) = cache.begin("p", "s", "key-123456789012", hash) else {
            panic!("pending reservation was evicted under pressure")
        };
        let response = ReplayResponse {
            status: 200,
            body: serde_json::json!({"sent":true}),
        };
        reservation.finish(response.clone());
        assert!(waiter.has_changed().unwrap());
        assert_eq!(waiter.borrow().as_ref(), Some(&response));
        assert!(matches!(
            cache.begin("p", "s", "key-123456789012", hash),
            Begin::Replay(_)
        ));
    }

    #[test]
    fn stale_reservation_cannot_complete_or_remove_replacement() {
        let cache = InputIdempotency::default();
        let hash = body_hash(b"input");
        let key = "key-123456789012";
        let Begin::Fresh(stale) = cache.begin("p", "s", key, hash) else {
            panic!("fresh")
        };
        let old_id = stale.id;
        lock(&cache.0).entries.remove(&stale.key);
        let Begin::Fresh(replacement) = cache.begin("p", "s", key, hash) else {
            panic!("replacement")
        };
        assert_ne!(old_id, replacement.id);
        stale.finish(ReplayResponse {
            status: 200,
            body: serde_json::json!({"sent":true}),
        });
        assert!(matches!(cache.begin("p", "s", key, hash), Begin::Wait(_)));
        drop(replacement);
        assert!(matches!(cache.begin("p", "s", key, hash), Begin::Fresh(_)));
    }

    #[test]
    fn abandoned_failures_do_not_grow_eviction_queue() {
        let cache = InputIdempotency::default();
        let hash = body_hash(b"input");
        for _ in 0..1_100 {
            let Begin::Fresh(reservation) = cache.begin("p", "s", "key-123456789012", hash) else {
                panic!("expected fresh reservation")
            };
            drop(reservation);
        }
        assert!(cache.is_empty());
        assert!(lock(&cache.0).order.is_empty());
    }

    #[test]
    fn completed_api_failures_keep_map_and_order_bounded() {
        let cache = InputIdempotency::default();
        let hash = body_hash(b"missing-session");
        for index in 0..INPUT_IDEMPOTENCY_CAP + 100 {
            let key = format!("missing-{index:012}");
            let Begin::Fresh(reservation) = cache.begin("p", "missing", &key, hash) else {
                panic!("expected fresh reservation")
            };
            reservation.finish(ReplayResponse {
                status: 404,
                body: serde_json::json!({"error":"not found","code":"not_found"}),
            });
            let state = lock(&cache.0);
            assert!(state.entries.len() <= INPUT_IDEMPOTENCY_CAP);
            assert!(state.order.len() <= INPUT_IDEMPOTENCY_CAP);
        }
        assert_eq!(cache.len(), INPUT_IDEMPOTENCY_CAP);
    }

    #[test]
    fn oldest_completed_entry_is_evicted_and_replacement_survives() {
        let cache = InputIdempotency::default();
        let hash = body_hash(b"input");
        let key = "key-123456789012";
        let Begin::Fresh(old) = cache.begin("p", "s", key, hash) else {
            panic!("fresh")
        };
        drop(old);
        let Begin::Fresh(older_live) = cache.begin("p", "s", "middle-12345678", hash) else {
            panic!("fresh")
        };
        older_live.finish(ReplayResponse {
            status: 200,
            body: serde_json::json!({"sent":true}),
        });
        let Begin::Fresh(replacement) = cache.begin("p", "s", key, hash) else {
            panic!("fresh")
        };
        replacement.finish(ReplayResponse {
            status: 200,
            body: serde_json::json!({"sent":true}),
        });
        for index in 0..INPUT_IDEMPOTENCY_CAP - 2 {
            let next = format!("next-{index:012}");
            let Begin::Fresh(reservation) = cache.begin("p", "s", &next, hash) else {
                panic!("fresh")
            };
            reservation.finish(ReplayResponse {
                status: 200,
                body: serde_json::json!({"sent":true}),
            });
        }
        let Begin::Fresh(last) = cache.begin("p", "s", "overflow-1234567", hash) else {
            panic!("fresh")
        };
        last.finish(ReplayResponse {
            status: 200,
            body: serde_json::json!({"sent":true}),
        });
        assert!(matches!(cache.begin("p", "s", key, hash), Begin::Replay(_)));
        assert!(matches!(
            cache.begin("p", "s", "middle-12345678", hash),
            Begin::Fresh(_)
        ));
    }
}
