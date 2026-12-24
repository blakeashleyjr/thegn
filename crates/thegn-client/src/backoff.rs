//! Reconnect pacing: exponential backoff, jitter, and when the attempt count
//! may be forgiven.
//!
//! A reconnect storm is a peer that is greeted and then drops, over and over.
//! If the attempt count reset on every greeting, such a peer would be retried
//! at the base delay forever, and every browser retry also mints a WebSocket
//! ticket. [`AttemptCounter`] therefore forgives failures only for a stream
//! that proved itself healthy, and [`ReconnectPolicy::delay_jittered`] spreads
//! clients that lost the same daemon so they do not return in lock step.

use std::time::Duration;

use thegn_proto::control_wire::EventFrame;

/// How a [`crate::LiveStream`] retries a lost connection: exponential backoff
/// from `base`, doubling per attempt up to `max`, for at most `max_attempts`
/// consecutive failures (`None` retries forever). The count resets only once a
/// stream has been healthy (see [`AttemptCounter`]); a greeting alone does not
/// count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub base: Duration,
    pub max: Duration,
    pub max_attempts: Option<u32>,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_millis(100),
            max: Duration::from_secs(5),
            max_attempts: Some(10),
        }
    }
}

impl ReconnectPolicy {
    /// Never reconnect: a lost transport ends the stream with an error.
    pub fn never() -> Self {
        Self {
            max_attempts: Some(0),
            ..Self::default()
        }
    }

    /// Retry until the daemon answers (a GUI that should ride out restarts).
    pub fn forever() -> Self {
        Self {
            max_attempts: None,
            ..Self::default()
        }
    }

    /// The delay before reconnect attempt `attempt` (1-based), or `None` when
    /// the policy is exhausted.
    pub fn delay(&self, attempt: u32) -> Option<Duration> {
        if attempt == 0 || self.max_attempts.is_some_and(|max| attempt > max) {
            return None;
        }
        let factor = 1u32.checked_shl(attempt - 1).unwrap_or(u32::MAX);
        Some(self.base.saturating_mul(factor).min(self.max))
    }

    /// [`Self::delay`] with "equal jitter": the delay is scaled into
    /// `[50%, 100%]` by `unit`, a uniform sample in `[0, 1]` (out-of-range and
    /// NaN samples are clamped). It never exceeds the un-jittered delay, so
    /// `max` still bounds it, and `unit == 1.0` leaves it exact.
    pub fn delay_jittered(&self, attempt: u32, unit: f64) -> Option<Duration> {
        let unit = if unit.is_nan() {
            1.0
        } else {
            unit.clamp(0.0, 1.0)
        };
        self.delay(attempt)
            .map(|d| d.mul_f64(JITTER_FLOOR + (1.0 - JITTER_FLOOR) * unit))
    }
}

/// The smallest fraction of a delay that jitter leaves.
const JITTER_FLOOR: f64 = 0.5;
/// A connection that stayed up this long after its greeting was healthy.
pub const HEALTHY_AFTER: Duration = Duration::from_secs(10);

/// Counts consecutive failed connections and decides when to forgive them.
///
/// The count resets only when the connection that just ended was healthy:
/// either it stayed up for [`HEALTHY_AFTER`] after its greeting, or it
/// delivered a pane snapshot **and** at least one frame after it. A greeting
/// alone proves nothing: a peer that greets and then closes never earns a
/// reset. Time comes in as milliseconds from a monotonic clock so the logic is
/// pure (`wasm32` has no `std::time::Instant`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttemptCounter {
    attempt: u32,
    greeted_at_ms: Option<u64>,
    snapshot: bool,
    after_snapshot: bool,
}

impl AttemptCounter {
    /// The current consecutive-failure count (0 when healthy).
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// A connection was greeted at `now_ms`. Starts its health window; does
    /// not reset the count.
    pub fn greeted(&mut self, now_ms: u64) {
        self.greeted_at_ms = Some(now_ms);
        self.snapshot = false;
        self.after_snapshot = false;
    }

    /// A frame passed the stream contract on the current connection.
    pub fn frame(&mut self, frame: &EventFrame) {
        // A view stream's baseline is its first topic snapshot.
        if matches!(
            frame,
            EventFrame::PaneSnapshot { .. } | EventFrame::ViewSnapshot { .. }
        ) {
            self.snapshot = true;
        } else if self.snapshot && !matches!(frame, EventFrame::Hello(_)) {
            self.after_snapshot = true;
        }
    }

    /// The connection ended (or never opened) at `now_ms`. Returns the new
    /// consecutive-failure count, which is 1 when the connection that just
    /// ended had been healthy.
    pub fn failed(&mut self, now_ms: u64) -> u32 {
        let up_long_enough = self
            .greeted_at_ms
            .is_some_and(|at| now_ms.saturating_sub(at) >= HEALTHY_AFTER.as_millis() as u64);
        if up_long_enough || self.after_snapshot {
            self.attempt = 0;
        }
        self.greeted_at_ms = None;
        self.snapshot = false;
        self.after_snapshot = false;
        self.attempt = self.attempt.saturating_add(1);
        self.attempt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_up_to_the_cap() {
        let p = ReconnectPolicy::default();
        assert_eq!(p.delay(0), None);
        assert_eq!(p.delay(1), Some(Duration::from_millis(100)));
        assert_eq!(p.delay(2), Some(Duration::from_millis(200)));
        assert_eq!(p.delay(4), Some(Duration::from_millis(800)));
        assert_eq!(p.delay(10), Some(Duration::from_secs(5)));
        assert_eq!(p.delay(11), None);
    }

    #[test]
    fn jitter_stays_within_half_to_full_and_never_exceeds_the_cap() {
        let p = ReconnectPolicy::default();
        for attempt in 1..=10 {
            let full = p.delay(attempt).unwrap();
            assert_eq!(p.delay_jittered(attempt, 1.0), Some(full));
            assert_eq!(p.delay_jittered(attempt, 0.0), Some(full / 2));
            for unit in [0.1, 0.5, 0.9, -3.0, 7.0, f64::NAN, f64::INFINITY] {
                let d = p.delay_jittered(attempt, unit).unwrap();
                assert!(
                    d >= full / 2 && d <= full,
                    "attempt {attempt} unit {unit}: {d:?}"
                );
            }
        }
        assert_eq!(p.delay_jittered(0, 0.5), None);
        assert_eq!(p.delay_jittered(11, 0.5), None);
        assert_eq!(ReconnectPolicy::never().delay_jittered(1, 0.5), None);
    }

    fn hello() -> EventFrame {
        EventFrame::Hello(thegn_proto::control_wire::Hello {
            proto: thegn_proto::control_wire::PROTO_VERSION,
            proto_min: thegn_proto::control_wire::PROTO_VERSION,
            proto_max: thegn_proto::control_wire::PROTO_VERSION,
            server: "t".into(),
            scopes: Vec::new(),
            features: Vec::new(),
            limits: Box::default(),
        })
    }

    fn snapshot() -> EventFrame {
        EventFrame::PaneSnapshot {
            session: "s".into(),
            seq: 1,
            cols: 80,
            rows: 24,
            bytes: Vec::new(),
        }
    }

    fn delta() -> EventFrame {
        EventFrame::PaneDelta {
            session: "s".into(),
            seq: 2,
            bytes: b"x".to_vec(),
        }
    }

    /// The scripted peer that greets and closes immediately: the count must
    /// keep climbing to the policy's cap instead of resetting each time.
    #[test]
    fn a_peer_that_greets_then_closes_never_resets_the_count() {
        let policy = ReconnectPolicy::default();
        let mut c = AttemptCounter::default();
        let mut now = 0u64;
        let mut delays = Vec::new();
        for _ in 0..policy.max_attempts.unwrap() {
            now += 50;
            c.greeted(now);
            c.frame(&hello());
            now += 50; // closes 50 ms after the greeting
            let attempt = c.failed(now);
            delays.push(policy.delay(attempt));
        }
        assert_eq!(c.attempt(), 10);
        assert_eq!(delays.first(), Some(&Some(Duration::from_millis(100))));
        assert_eq!(delays.last(), Some(&Some(Duration::from_secs(5))));
        assert!(delays.windows(2).all(|w| w[0] <= w[1]), "{delays:?}");
        // The next failure exhausts the policy.
        c.greeted(now);
        assert_eq!(policy.delay(c.failed(now + 1)), None);
    }

    #[test]
    fn a_snapshot_alone_does_not_reset_but_a_snapshot_and_a_frame_do() {
        let mut c = AttemptCounter::default();
        assert_eq!(c.failed(0), 1);
        assert_eq!(c.failed(1), 2);
        c.greeted(2);
        c.frame(&hello());
        c.frame(&snapshot());
        assert_eq!(
            c.failed(3),
            3,
            "greeted + snapshot then close is still a storm"
        );
        c.greeted(4);
        c.frame(&hello());
        c.frame(&snapshot());
        c.frame(&delta());
        assert_eq!(
            c.failed(5),
            1,
            "a snapshot and one applied frame earn the reset"
        );
        // A delta with no snapshot before it proves nothing.
        c.greeted(6);
        c.frame(&delta());
        assert_eq!(c.failed(7), 2);
    }

    #[test]
    fn a_view_snapshot_is_the_view_streams_baseline() {
        let view_snapshot = || EventFrame::ViewSnapshot {
            topic: "status".into(),
            epoch: 1,
            incarnation: 1,
            rev: 1,
            schema: 1,
            stale: false,
            stale_since_ms: None,
            body: "{}".into(),
        };
        let view_delta = EventFrame::ViewDelta {
            topic: "status".into(),
            epoch: 1,
            incarnation: 1,
            base_rev: 1,
            rev: 2,
            body: "{}".into(),
        };
        let mut c = AttemptCounter::default();
        c.failed(0);
        c.greeted(1);
        c.frame(&view_snapshot());
        assert_eq!(c.failed(2), 2, "a snapshot alone is still a storm");
        c.greeted(3);
        c.frame(&view_snapshot());
        c.frame(&view_delta);
        assert_eq!(c.failed(4), 1);
    }

    #[test]
    fn staying_up_for_the_healthy_window_resets_the_count() {
        let mut c = AttemptCounter::default();
        for t in 0..3 {
            c.failed(t);
        }
        assert_eq!(c.attempt(), 3);
        let healthy = HEALTHY_AFTER.as_millis() as u64;
        c.greeted(1_000);
        assert_eq!(c.failed(1_000 + healthy - 1), 4, "one ms short");
        c.greeted(2_000);
        assert_eq!(c.failed(2_000 + healthy), 1);
        // A clock that ran backwards cannot manufacture health.
        c.greeted(9_000);
        assert_eq!(c.failed(100), 2);
        // A failure with no greeting (the connect itself failed) just counts.
        assert_eq!(c.failed(200), 3);
    }

    #[test]
    fn never_and_forever() {
        assert_eq!(ReconnectPolicy::never().delay(1), None);
        let f = ReconnectPolicy::forever();
        assert_eq!(f.delay(1_000), Some(Duration::from_secs(5)));
        assert_eq!(f.delay(u32::MAX), Some(Duration::from_secs(5)));
    }
}
