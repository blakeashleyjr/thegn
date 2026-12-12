//! In-memory idempotency cache for HTTP session input requests.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

/// How long a completed input key remains available for replay.
pub const INPUT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(600);
/// Maximum number of input keys retained by one daemon.
pub const INPUT_IDEMPOTENCY_CAP: usize = 1_000;

type Key = (String, String, String);

/// Shared, bounded replay cache for HTTP session input requests.
#[derive(Clone, Default)]
pub struct InputIdempotency(Arc<Mutex<Cache>>);

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Entry>,
    order: VecDeque<(Key, Instant)>,
}

struct Entry {
    body: [u8; 32],
    at: Instant,
    done: bool,
}

/// Result of starting an idempotent input request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Begin {
    Fresh,
    Replay,
    Mismatch,
    InFlight,
}

/// Check that a key has the accepted length and URL-safe character set.
pub fn valid_key(key: &str) -> bool {
    (16..=64).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

impl InputIdempotency {
    /// Start or inspect a request, hashing the decoded input bytes separately.
    pub fn begin(&self, pairing: &str, session: &str, key: &str, body: [u8; 32]) -> Begin {
        self.begin_at(pairing, session, key, body, Instant::now())
    }

    fn begin_at(
        &self,
        pairing: &str,
        session: &str,
        key: &str,
        body: [u8; 32],
        now: Instant,
    ) -> Begin {
        let mut cache = lock(&self.0);
        while let Some((_, at)) = cache.order.front()
            && now.saturating_duration_since(*at) >= INPUT_IDEMPOTENCY_TTL
        {
            let (old_key, at) = cache.order.pop_front().expect("front was present");
            remove_if_current(&mut cache, &old_key, at);
        }

        let cache_key = (pairing.to_owned(), session.to_owned(), key.to_owned());
        if let Some(entry) = cache.entries.get(&cache_key) {
            return if entry.body != body {
                Begin::Mismatch
            } else if entry.done {
                Begin::Replay
            } else {
                Begin::InFlight
            };
        }

        while cache.entries.len() >= INPUT_IDEMPOTENCY_CAP {
            let Some((old_key, at)) = cache.order.pop_front() else {
                break;
            };
            remove_if_current(&mut cache, &old_key, at);
        }
        cache.entries.insert(
            cache_key.clone(),
            Entry {
                body,
                at: now,
                done: false,
            },
        );
        cache.order.push_back((cache_key, now));
        Begin::Fresh
    }

    /// Mark a successful send eligible for replay.
    pub fn complete(&self, pairing: &str, session: &str, key: &str) {
        if let Some(entry) =
            lock(&self.0)
                .entries
                .get_mut(&(pairing.to_owned(), session.to_owned(), key.to_owned()))
        {
            entry.done = true;
        }
    }

    /// Forget a failed send so a retry can attempt it again.
    pub fn abandon(&self, pairing: &str, session: &str, key: &str) {
        lock(&self.0)
            .entries
            .remove(&(pairing.to_owned(), session.to_owned(), key.to_owned()));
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

/// Hash decoded bytes so raw input is never retained in the cache.
pub fn body_hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn remove_if_current(cache: &mut Cache, key: &Key, at: Instant) {
    if cache.entries.get(key).is_some_and(|entry| entry.at == at) {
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
    fn expired_key_is_forgotten() {
        let cache = InputIdempotency::default();
        let t0 = Instant::now();
        let hash = body_hash(b"input");
        assert_eq!(
            cache.begin_at("p", "s", "key-123456789012", hash, t0),
            Begin::Fresh
        );
        cache.complete("p", "s", "key-123456789012");
        assert_eq!(
            cache.begin_at(
                "p",
                "s",
                "key-123456789012",
                hash,
                t0 + INPUT_IDEMPOTENCY_TTL
            ),
            Begin::Fresh
        );
    }

    #[test]
    fn abandoned_key_is_retryable() {
        let cache = InputIdempotency::default();
        let hash = body_hash(b"input");
        assert_eq!(
            cache.begin("p", "s", "key-123456789012", hash),
            Begin::Fresh
        );
        cache.abandon("p", "s", "key-123456789012");
        assert_eq!(
            cache.begin("p", "s", "key-123456789012", hash),
            Begin::Fresh
        );
    }

    #[test]
    fn in_flight_duplicate_is_reported() {
        let cache = InputIdempotency::default();
        let hash = body_hash(b"input");
        assert_eq!(
            cache.begin("p", "s", "key-123456789012", hash),
            Begin::Fresh
        );
        assert_eq!(
            cache.begin("p", "s", "key-123456789012", hash),
            Begin::InFlight
        );
    }

    #[test]
    fn stale_order_slot_does_not_evict_newer_entry() {
        let cache = InputIdempotency::default();
        let hash = body_hash(b"input");
        let t0 = Instant::now();
        assert_eq!(
            cache.begin_at("p", "s", "key-123456789012", hash, t0),
            Begin::Fresh
        );
        cache.abandon("p", "s", "key-123456789012");
        let t1 = t0 + Duration::from_nanos(1);
        assert_eq!(
            cache.begin_at("p", "s", "key-123456789012", hash, t1),
            Begin::Fresh
        );
        for index in 0..INPUT_IDEMPOTENCY_CAP - 1 {
            let key = format!("other-{index:012}");
            assert_eq!(cache.begin_at("p", "s", &key, hash, t1), Begin::Fresh);
        }
        assert_eq!(
            cache.begin_at("p", "s", "key-123456789012", hash, t1),
            Begin::Replay
        );
        let last = format!("other-{:012}", INPUT_IDEMPOTENCY_CAP - 1);
        assert_eq!(cache.begin_at("p", "s", &last, hash, t1), Begin::Fresh);
        assert_eq!(
            cache.begin_at("p", "s", "key-123456789012", hash, t1),
            Begin::Fresh
        );
    }
}
