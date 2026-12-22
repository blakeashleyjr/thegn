//! Pure tweens.
//!
//! A [`Tween`] is a value moving from one number to another over a
//! [`Motion`]'s duration. It owns no clock: callers pass a monotonic
//! millisecond timestamp, so it is deterministic in tests and portable to the
//! browser. The idle contract is encoded in [`Tween::deadline`]: a finished
//! tween has **no** next frame, so an animation can never keep the loop
//! awake. Under reduced motion the duration is zero and the tween is born
//! finished.

use super::tokens::Motion;

/// A value in motion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween {
    from: f32,
    to: f32,
    start_ms: u64,
    motion: Motion,
    reduced: bool,
}

impl Tween {
    /// Start moving `from` → `to` at `now_ms`.
    pub fn new(from: f32, to: f32, now_ms: u64, motion: Motion, reduced_motion: bool) -> Self {
        Self {
            from,
            to,
            start_ms: now_ms,
            motion,
            reduced: reduced_motion,
        }
    }

    /// A tween already at rest on `value`.
    pub fn at_rest(value: f32) -> Self {
        Self {
            from: value,
            to: value,
            start_ms: 0,
            motion: Motion {
                ms: 0,
                easing: super::tokens::Easing::Linear,
            },
            reduced: true,
        }
    }

    fn total_ms(&self) -> u64 {
        if self.reduced {
            0
        } else {
            u64::from(self.motion.ms)
        }
    }

    /// The value at `now_ms`.
    pub fn sample(&self, now_ms: u64) -> f32 {
        let total = self.total_ms();
        if total == 0 || now_ms >= self.start_ms + total {
            return self.to;
        }
        let t = now_ms.saturating_sub(self.start_ms) as f32 / total as f32;
        self.from + (self.to - self.from) * self.motion.easing.apply(t)
    }

    /// Whether the tween has reached its target.
    pub fn is_done(&self, now_ms: u64) -> bool {
        now_ms >= self.start_ms + self.total_ms()
    }

    /// When the next frame is needed: `None` once finished.
    pub fn deadline(&self, now_ms: u64) -> Option<u64> {
        (!self.is_done(now_ms)).then_some(now_ms)
    }

    /// Retarget from the current value (a hover that reverses mid-fade
    /// continues from where it is, so it never jumps).
    pub fn retarget(&self, to: f32, now_ms: u64, motion: Motion) -> Self {
        Self::new(self.sample(now_ms), to, now_ms, motion, self.reduced)
    }

    /// The target.
    pub fn target(&self) -> f32 {
        self.to
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tokens::{Easing, motion};

    #[test]
    fn a_tween_runs_its_duration_then_has_no_deadline() {
        let t = Tween::new(0.0, 1.0, 1_000, motion::HOVER_IN, false);
        assert_eq!(t.sample(1_000), 0.0);
        assert!(t.sample(1_040) > 0.0 && t.sample(1_040) < 1.0);
        assert_eq!(t.sample(1_080), 1.0);
        assert_eq!(t.sample(9_999), 1.0);
        assert_eq!(t.deadline(1_040), Some(1_040), "mid-flight needs a frame");
        assert_eq!(t.deadline(1_080), None, "finished: the loop may sleep");
        assert!(t.is_done(1_080));
    }

    #[test]
    fn reduced_motion_is_born_finished() {
        let t = Tween::new(0.0, 1.0, 5, motion::PALETTE_OPEN, true);
        assert!(t.is_done(5));
        assert_eq!(t.sample(5), 1.0);
        assert_eq!(t.deadline(5), None);
    }

    #[test]
    fn retargeting_continues_from_the_current_value() {
        let t = Tween::new(
            0.0,
            1.0,
            0,
            Motion {
                ms: 100,
                easing: Easing::Linear,
            },
            false,
        );
        let mid = t.sample(50);
        let back = t.retarget(
            0.0,
            50,
            Motion {
                ms: 100,
                easing: Easing::Linear,
            },
        );
        assert_eq!(back.sample(50), mid, "no jump");
        assert_eq!(back.sample(150), 0.0);
        assert_eq!(back.target(), 0.0);
        assert_eq!(Tween::at_rest(0.5).sample(0), 0.5);
        assert_eq!(Tween::at_rest(0.5).deadline(0), None);
    }

    #[test]
    fn every_table_entry_terminates() {
        for m in [
            motion::HOVER_IN,
            motion::HOVER_OUT,
            motion::PRESS,
            motion::PANEL_SNAP,
            motion::PALETTE_OPEN,
            motion::TOAST_IN,
            motion::TOAST_OUT,
        ] {
            let t = Tween::new(0.0, 1.0, 0, m, false);
            assert_eq!(t.deadline(u64::from(m.ms)), None, "{m:?}");
        }
    }
}
