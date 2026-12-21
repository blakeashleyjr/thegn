//! Per-identity token-bucket rate limiting.
//!
//! Port of `ratelimit.go`. Backends that share an upstream OAuth identity also
//! share that provider's rate limit, so the limiter paces requests per identity
//! with a refilling token bucket — smoothing bursts to a sustainable rate rather
//! than stampeding the upstream and tripping a per-minute limit that cools the
//! whole chain at once.
//!
//! Unlike the Go original, the bucket never blocks (core has no async runtime):
//! [`TokenBucket::try_take`] is the non-blocking load-shedding probe, and
//! [`TokenBucket::reserve`] returns how long the async layer must sleep before a
//! token is available. All time is passed in as an explicit [`Instant`] so the
//! logic is deterministic under test.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A classic refilling token bucket. `rps` tokens are added per second up to
/// `burst` capacity.
#[derive(Debug)]
pub struct TokenBucket {
    rps: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    /// Creates a bucket starting full (`burst` tokens), anchored at `now`.
    pub fn new(rps: f64, burst: f64, now: Instant) -> Option<Self> {
        if !(MIN_RPM / 60.0..=MAX_RATE).contains(&rps)
            || !burst.is_finite()
            || !(1.0..=MAX_RATE).contains(&burst)
        {
            return None;
        }
        Some(Self {
            rps,
            burst,
            tokens: burst,
            last: now,
        })
    }

    /// Advances the bucket to `now`, accumulating tokens up to `burst`.
    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.rps).min(self.burst);
            self.last = now;
        }
    }

    /// Applies a new `(rps, burst)` policy in place. Tokens accrued so far are
    /// settled at the old rate, then capped at the new burst, so a tightened
    /// policy takes effect immediately and a loosened one refills at the new
    /// rate from `now`.
    fn retune(&mut self, rps: f64, burst: f64, now: Instant) {
        self.refill(now);
        self.rps = rps;
        self.burst = burst;
        self.tokens = self.tokens.min(burst);
    }

    /// Consumes one token if one is available at `now`, returning `true`. Never
    /// blocks — an empty bucket returns `false` immediately. This is the
    /// load-shedding probe used by the cascade router.
    pub fn try_take(&mut self, now: Instant) -> bool {
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Returns one token for an attempt that failed before reaching upstream.
    pub fn refund(&mut self, now: Instant) {
        self.refill(now);
        self.tokens = (self.tokens + 1.0).min(self.burst);
    }

    /// How long until at least one whole token is available, measured from
    /// `now`. Returns [`Duration::ZERO`] when a token is already available. The
    /// async layer sleeps for this long, then calls [`try_take`](Self::try_take).
    pub fn reserve(&mut self, now: Instant) -> Duration {
        self.refill(now);
        if self.tokens >= 1.0 {
            return Duration::ZERO;
        }
        let deficit = 1.0 - self.tokens;
        let secs = deficit / self.rps;
        let wait = Duration::try_from_secs_f64(secs.max(0.0)).unwrap_or(Duration::MAX);
        // Mirror Go's floor of 1ms so a busy-wait can't spin.
        wait.max(Duration::from_millis(1))
    }
}

/// A `(requests-per-minute, burst)` policy for an identity.
#[derive(Debug, Clone, Copy)]
pub struct RatePolicy {
    pub rpm: f64,
    pub burst: f64,
}

impl RatePolicy {
    /// True only when both the source values and derived refill rate are usable.
    pub fn is_valid(&self) -> bool {
        self.rpm.is_finite()
            && (MIN_RPM..=MAX_RATE).contains(&self.rpm)
            && self.burst.is_finite()
            && (1.0..=MAX_RATE).contains(&self.burst)
            && (self.rpm / 60.0).is_finite()
            && self.rpm / 60.0 > 0.0
    }

    /// Tokens-per-second the bucket refills at.
    pub fn rps(&self) -> f64 {
        self.rpm / 60.0
    }
}

/// Upper bound for configured rates and burst sizes; larger values are almost
/// always unit mistakes and can make reserve durations unrepresentable.
pub const MAX_RATE: f64 = 1_000_000_000.0;
/// Lower bound keeps refill reservations representable as finite durations.
pub const MIN_RPM: f64 = 0.000001;

/// Parses `"<rpm>"` or `"<rpm>:<burst>"`. A zero/negative rpm is rejected so a
/// bad override can't wedge the limiter. Port of `parseRatePolicy` — note the Go
/// quirk that a bare `<rpm>` (no `:`) defaults burst to 5.
pub fn parse_rate_policy(s: &str) -> Option<RatePolicy> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (rpm_str, burst_str) = match s.split_once(':') {
        Some((r, b)) => (r, Some(b)),
        None => (s, None),
    };
    let rpm: f64 = rpm_str.trim().parse().ok()?;
    if !rpm.is_finite() || !(MIN_RPM..=MAX_RATE).contains(&rpm) {
        return None;
    }
    let burst = match burst_str {
        Some(b) => {
            let burst = b.trim().parse::<f64>().ok()?;
            if !burst.is_finite() || !(1.0..=MAX_RATE).contains(&burst) {
                return None;
            }
            burst
        }
        None => 5.0,
    };
    Some(RatePolicy { rpm, burst })
}

/// Holds one token bucket per identity, created lazily from a policy lookup.
pub struct RateLimiter {
    buckets: Mutex<HashMap<String, TokenBucket>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Non-blocking admission gate: consumes a token for `identity` if one is
    /// available right now. A `false` result means the identity is at its
    /// sustainable rate, so the caller should cascade to the next backend. The
    /// bucket is created from `policy` on first use and retuned whenever a
    /// later call passes a different policy for the same identity.
    pub fn try_acquire(&self, identity: &str, policy: RatePolicy, now: Instant) -> bool {
        if !policy.is_valid() {
            return false;
        }
        let mut buckets = self.buckets.lock().unwrap();
        Self::bucket_for(&mut buckets, identity, policy, now).try_take(now)
    }

    /// How long the caller must wait before a token is available for `identity`.
    /// [`Duration::ZERO`] means a token can be taken now. Does not consume a
    /// token (the caller calls [`try_acquire`](Self::try_acquire) after waking).
    pub fn reserve(&self, identity: &str, policy: RatePolicy, now: Instant) -> Duration {
        if !policy.is_valid() {
            return Duration::ZERO;
        }
        let mut buckets = self.buckets.lock().unwrap();
        Self::bucket_for(&mut buckets, identity, policy, now).reserve(now)
    }

    /// The bucket for `identity`, created from `policy` on first use and
    /// retuned in place when `policy` differs from the one it was built with.
    /// `policy` must already be valid.
    fn bucket_for<'a>(
        buckets: &'a mut HashMap<String, TokenBucket>,
        identity: &str,
        policy: RatePolicy,
        now: Instant,
    ) -> &'a mut TokenBucket {
        let (rps, burst) = (policy.rps(), policy.burst);
        let bucket = buckets
            .entry(identity.to_string())
            .or_insert_with(|| TokenBucket::new(rps, burst, now).expect("validated policy"));
        if bucket.rps != rps || bucket.burst != burst {
            bucket.retune(rps, burst, now);
        }
        bucket
    }

    /// Returns one token after a pre-connect failure. Unknown identities are unchanged.
    pub fn refund(&self, identity: &str, now: Instant) {
        if let Some(bucket) = self.buckets.lock().unwrap().get_mut(identity) {
            bucket.refund(now);
        }
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

/// Counts in-flight requests per shared-quota identity. The token bucket sees
/// request *rate*; this catches N agents each holding a slow streaming turn open
/// at a low per-second rate. Port of `inflightTracker`.
#[derive(Default)]
pub struct InflightTracker {
    count: Mutex<HashMap<String, u32>>,
}

impl InflightTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically admits one backend attempt. A zero cap is unlimited. The
    /// returned permit decrements the identity count on every exit path.
    pub fn try_acquire(self: &Arc<Self>, identity: &str, cap: u32) -> Option<InflightPermit> {
        let mut counts = self.count.lock().unwrap();
        let count = counts.entry(identity.to_string()).or_insert(0);
        if (cap > 0 && *count >= cap) || count.checked_add(1).is_none() {
            return None;
        }
        *count += 1;
        Some(InflightPermit {
            tracker: self.clone(),
            identity: identity.to_string(),
        })
    }

    /// Current in-flight count for an identity (for the metrics gauge).
    pub fn get(&self, identity: &str) -> u32 {
        *self.count.lock().unwrap().get(identity).unwrap_or(&0)
    }
}

/// RAII ownership of one admitted backend attempt.
pub struct InflightPermit {
    tracker: Arc<InflightTracker>,
    identity: String,
}

impl Drop for InflightPermit {
    fn drop(&mut self) {
        let mut counts = self.tracker.count.lock().unwrap();
        if let Some(count) = counts.get_mut(&self.identity) {
            *count = count.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_starts_full_then_drains() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(60.0 / 60.0, 3.0, t0).unwrap(); // 1 rps, burst 3
        assert!(b.try_take(t0));
        assert!(b.try_take(t0));
        assert!(b.try_take(t0));
        assert!(!b.try_take(t0)); // empty
    }

    #[test]
    fn bucket_refills_over_time() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(2.0, 2.0, t0).unwrap(); // 2 rps
        assert!(b.try_take(t0));
        assert!(b.try_take(t0));
        assert!(!b.try_take(t0));
        // After 1s at 2 rps, ~2 tokens are back.
        let t1 = t0 + Duration::from_secs(1);
        assert!(b.try_take(t1));
        assert!(b.try_take(t1));
    }

    #[test]
    fn refill_caps_at_burst() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(10.0, 2.0, t0).unwrap();
        b.try_take(t0);
        b.try_take(t0);
        // A long idle should not over-fill beyond burst (2).
        let t1 = t0 + Duration::from_secs(100);
        assert!(b.try_take(t1));
        assert!(b.try_take(t1));
        assert!(!b.try_take(t1));
    }

    #[test]
    fn reserve_returns_zero_when_token_available() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(1.0, 1.0, t0).unwrap();
        assert_eq!(b.reserve(t0), Duration::ZERO);
    }

    #[test]
    fn reserve_estimates_wait_when_empty() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(1.0, 1.0, t0).unwrap(); // 1 rps
        assert!(b.try_take(t0));
        let wait = b.reserve(t0);
        // Need ~1 full token at 1 rps => ~1s.
        assert!(wait >= Duration::from_millis(900) && wait <= Duration::from_millis(1100));
    }

    #[test]
    fn parse_rate_policy_forms() {
        let p = parse_rate_policy("30:3").unwrap();
        assert_eq!(p.rpm, 30.0);
        assert_eq!(p.burst, 3.0);
        // Bare rpm defaults burst to 5 (Go quirk).
        let p = parse_rate_policy("60").unwrap();
        assert_eq!(p.burst, 5.0);
        assert!(parse_rate_policy("").is_none());
        assert!(parse_rate_policy("0").is_none());
        assert!(parse_rate_policy("-5").is_none());
        assert!(parse_rate_policy("60:abc").is_none());
        assert!(parse_rate_policy("NaN").is_none());
        assert!(parse_rate_policy("inf").is_none());
        assert!(parse_rate_policy("60:NaN").is_none());
        assert!(parse_rate_policy("60:inf").is_none());
        assert!(parse_rate_policy("1000000001").is_none());
        assert!(parse_rate_policy("60:0").is_none());
    }

    #[test]
    fn bucket_constructor_rejects_invalid_numeric_values() {
        let now = Instant::now();
        for rps in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN_POSITIVE,
        ] {
            assert!(TokenBucket::new(rps, 1.0, now).is_none());
        }
        for burst in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
        ] {
            assert!(TokenBucket::new(1.0, burst, now).is_none());
        }
    }

    #[test]
    fn invalid_policies_never_create_limiter_state() {
        let now = Instant::now();
        let limiter = RateLimiter::new();
        for rpm in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::MAX,
            f64::MIN_POSITIVE,
        ] {
            let policy = RatePolicy { rpm, burst: 1.0 };
            assert!(!limiter.try_acquire("invalid", policy, now));
            assert_eq!(limiter.reserve("invalid", policy, now), Duration::ZERO);
        }
        for burst in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::MAX] {
            let policy = RatePolicy { rpm: 60.0, burst };
            assert!(!limiter.try_acquire("invalid", policy, now));
        }
        assert!(limiter.buckets.lock().unwrap().is_empty());
    }

    #[test]
    fn limiter_retunes_bucket_when_policy_changes() {
        let t0 = Instant::now();
        let rl = RateLimiter::new();
        let loose = RatePolicy {
            rpm: 600.0,
            burst: 5.0,
        };
        let tight = RatePolicy {
            rpm: 6.0,
            burst: 1.0,
        };
        assert!(rl.try_acquire("id", loose, t0));
        // Tightened policy for the same identity: burst caps at 1, so only one
        // more token is available now (the old bucket would still hold 4).
        assert!(rl.try_acquire("id", tight, t0));
        assert!(!rl.try_acquire("id", tight, t0));
        // Refill follows the new 0.1 rps: ~10s for one token, not ~0.1s.
        let wait = rl.reserve("id", tight, t0);
        assert!(wait >= Duration::from_secs(9), "wait {wait:?}");
        assert!(!rl.try_acquire("id", tight, t0 + Duration::from_secs(1)));
        // Loosening again refills at the new 10 rps from here on: ~0.2 tokens
        // accrued at the old rate, so the rest takes ~80ms, not ~8s.
        let t1 = t0 + Duration::from_secs(2);
        let wait = rl.reserve("id", loose, t1);
        assert!(wait <= Duration::from_millis(100), "wait {wait:?}");
        assert!(rl.try_acquire("id", loose, t1 + Duration::from_millis(100)));
    }

    #[test]
    fn limiter_buckets_are_per_identity() {
        let t0 = Instant::now();
        let rl = RateLimiter::new();
        let policy = RatePolicy {
            rpm: 60.0,
            burst: 1.0,
        };
        assert!(rl.try_acquire("a", policy, t0));
        assert!(!rl.try_acquire("a", policy, t0)); // a drained
        assert!(rl.try_acquire("b", policy, t0)); // b independent
    }

    #[test]
    fn limiter_reserve_and_policy_rps() {
        let policy = RatePolicy {
            rpm: 120.0,
            burst: 1.0,
        };
        assert_eq!(policy.rps(), 2.0);
        let rl = RateLimiter::default();
        let t0 = Instant::now();
        // First reserve: token available → zero wait.
        assert_eq!(rl.reserve("id", policy, t0), Duration::ZERO);
        assert!(rl.try_acquire("id", policy, t0));
        // Now empty: reserve returns a positive wait.
        assert!(rl.reserve("id", policy, t0) > Duration::ZERO);
    }

    #[test]
    fn refunds_cap_at_burst_and_unknown_identity_is_unchanged() {
        let now = Instant::now();
        let mut bucket = TokenBucket::new(1.0, 1.0, now).unwrap();
        bucket.refund(now);
        assert!(bucket.try_take(now));
        assert!(!bucket.try_take(now));

        let limiter = RateLimiter::new();
        limiter.refund("missing", now);
        assert!(limiter.buckets.lock().unwrap().is_empty());
    }

    #[test]
    fn inflight_permits_release_on_drop_and_zero_is_unlimited() {
        let t = Arc::new(InflightTracker::new());
        let first = t.try_acquire("x", 2).unwrap();
        let second = t.try_acquire("x", 2).unwrap();
        assert_eq!(t.get("x"), 2);
        assert!(t.try_acquire("x", 2).is_none());
        drop(first);
        assert_eq!(t.get("x"), 1);
        drop(second);
        assert_eq!(t.get("x"), 0);
        let unlimited = t.try_acquire("x", 0).unwrap();
        assert_eq!(t.get("x"), 1);
        drop(unlimited);
        assert_eq!(t.get("x"), 0);
    }

    #[test]
    fn concurrent_inflight_admission_never_exceeds_cap() {
        use std::sync::Barrier;
        use std::thread;

        const THREADS: usize = 32;
        const CAP: u32 = 3;
        let tracker = Arc::new(InflightTracker::new());
        let start = Arc::new(Barrier::new(THREADS));
        let acquired = Arc::new(Barrier::new(THREADS));
        let mut workers = Vec::new();
        for _ in 0..THREADS {
            let tracker = tracker.clone();
            let start = start.clone();
            let acquired = acquired.clone();
            workers.push(thread::spawn(move || {
                start.wait();
                let permit = tracker.try_acquire("shared", CAP);
                let observed = tracker.get("shared");
                let accepted = permit.is_some();
                acquired.wait();
                drop(permit);
                (accepted, observed)
            }));
        }
        let observed: Vec<(bool, u32)> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(
            observed.iter().filter(|(accepted, _)| *accepted).count(),
            CAP as usize
        );
        assert!(observed.iter().all(|(_, count)| *count <= CAP));
        assert_eq!(tracker.get("shared"), 0);
    }
}
