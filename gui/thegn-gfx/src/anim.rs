//! Animation primitives that keep "idle = zero frames".
//!
//! A [`Tween`] is a value moving to a target over a duration with an
//! [`Easing`]. An [`AnimationClock`] owns a set of them and answers the one
//! question the loop needs: **when is the next frame needed?** — a deadline
//! only while some tween is still moving, `None` the moment the last one
//! lands. The shell turns that into `ControlFlow::WaitUntil` (or a
//! [`crate::Pace::At`]); with nothing animating there is no timer and no
//! redraw, exactly as before.
//!
//! Animating is cheap on the GPU side too: a fade is
//! [`crate::DisplayList::opacity`], a slide is [`crate::DisplayList::translate`],
//! a rounded-clip grow is [`crate::DisplayList::clip_radius`] — per-list
//! uniforms, so one frame of animation is one small uniform write per list
//! and **zero instance uploads**.
//!
//! ```
//! use std::time::Duration;
//! use thegn_gfx::anim::{AnimationClock, Easing};
//! use thegn_gfx::pacing::Instant;
//!
//! let mut clock = AnimationClock::new();
//! let fade = clock.add(0.0);
//! let now = Instant::now();
//! assert_eq!(clock.next_frame(now, Duration::from_millis(8)), None); // idle
//! clock.animate(fade, now, 1.0, Duration::from_millis(120), Easing::EaseOutCubic);
//! assert!(clock.next_frame(now, Duration::from_millis(8)).is_some()); // moving
//! let later = now + Duration::from_millis(200);
//! assert_eq!(clock.value(fade, later), 1.0);
//! assert_eq!(clock.next_frame(later, Duration::from_millis(8)), None); // landed
//! ```

use std::time::Duration;

use crate::pacing::Instant;

/// How progress `0..=1` maps to the fraction of the distance covered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Easing {
    /// Constant speed.
    Linear,
    /// Fast start, gentle stop (the default for things appearing).
    #[default]
    EaseOutCubic,
    /// Gentle start and stop.
    EaseInOutCubic,
    /// Slow start (things leaving).
    EaseInCubic,
}

impl Easing {
    /// The eased fraction for progress `t` (clamped to `0..=1`).
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::EaseInCubic => t * t * t,
            Self::EaseOutCubic => 1.0 - (1.0 - t).powi(3),
            Self::EaseInOutCubic => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
                }
            }
        }
    }
}

/// One animated value: where it started, where it is going, and when.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween {
    from: f32,
    target: f32,
    start: Instant,
    duration: Duration,
    easing: Easing,
}

impl Tween {
    /// A tween at rest at `value`.
    pub fn new(value: f32) -> Self {
        // `start` is irrelevant at rest: the duration is zero.
        Self {
            from: value,
            target: value,
            start: Instant::now(),
            duration: Duration::ZERO,
            easing: Easing::Linear,
        }
    }

    /// Head for `target`, starting from wherever the value is at `now` (so
    /// retargeting mid-flight never jumps).
    pub fn retarget(&mut self, now: Instant, target: f32, duration: Duration, easing: Easing) {
        *self = Self {
            from: self.value(now),
            target,
            start: now,
            duration,
            easing,
        };
    }

    /// Jump to `value` with no animation.
    pub fn set(&mut self, value: f32) {
        *self = Self::new(value);
    }

    /// The value at `now`.
    pub fn value(&self, now: Instant) -> f32 {
        if self.duration.is_zero() || now >= self.start + self.duration {
            return self.target;
        }
        let t =
            (now.saturating_duration_since(self.start)).as_secs_f32() / self.duration.as_secs_f32();
        self.from + (self.target - self.from) * self.easing.apply(t)
    }

    /// Where it is heading.
    pub fn target(&self) -> f32 {
        self.target
    }

    /// True while the value is still moving at `now`.
    pub fn is_active(&self, now: Instant) -> bool {
        self.from != self.target && !self.duration.is_zero() && now < self.start + self.duration
    }

    /// When it lands, if it is moving at `now`.
    pub fn end(&self, now: Instant) -> Option<Instant> {
        self.is_active(now).then(|| self.start + self.duration)
    }
}

/// Handle to a tween in an [`AnimationClock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TweenId(u32);

/// A set of tweens and the single "next frame" deadline they imply.
#[derive(Clone, Debug, Default)]
pub struct AnimationClock {
    tweens: Vec<Option<Tween>>,
}

impl AnimationClock {
    /// An empty clock (nothing animating, no deadline).
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a tween at rest at `initial`.
    pub fn add(&mut self, initial: f32) -> TweenId {
        let t = Some(Tween::new(initial));
        match self.tweens.iter().position(Option::is_none) {
            Some(i) => {
                self.tweens[i] = t;
                TweenId(i as u32)
            }
            None => {
                self.tweens.push(t);
                TweenId(self.tweens.len() as u32 - 1)
            }
        }
    }

    /// Drop a tween (its value is no longer tracked).
    pub fn remove(&mut self, id: TweenId) {
        if let Some(slot) = self.tweens.get_mut(id.0 as usize) {
            *slot = None;
        }
    }

    fn get(&self, id: TweenId) -> Option<&Tween> {
        self.tweens.get(id.0 as usize).and_then(Option::as_ref)
    }

    fn get_mut(&mut self, id: TweenId) -> Option<&mut Tween> {
        self.tweens.get_mut(id.0 as usize).and_then(Option::as_mut)
    }

    /// Animate `id` to `target`. A zero duration (or an unchanged target)
    /// is a jump and schedules nothing.
    pub fn animate(
        &mut self,
        id: TweenId,
        now: Instant,
        target: f32,
        duration: Duration,
        easing: Easing,
    ) {
        if let Some(t) = self.get_mut(id) {
            t.retarget(now, target, duration, easing);
        }
    }

    /// Jump `id` to `value`.
    pub fn set(&mut self, id: TweenId, value: f32) {
        if let Some(t) = self.get_mut(id) {
            t.set(value);
        }
    }

    /// The value of `id` at `now` (`0.0` for a removed tween).
    pub fn value(&self, id: TweenId, now: Instant) -> f32 {
        self.get(id).map_or(0.0, |t| t.value(now))
    }

    /// True when any tween is moving at `now`.
    pub fn is_animating(&self, now: Instant) -> bool {
        self.tweens.iter().flatten().any(|t| t.is_active(now))
    }

    /// Settle every tween whose time has come: it snaps to its target and
    /// stops reporting. Call once per frame after reading values.
    pub fn tick(&mut self, now: Instant) {
        for t in self.tweens.iter_mut().flatten() {
            if !t.is_active(now) {
                let v = t.target;
                t.set(v);
            }
        }
    }

    /// When the next frame is needed: `now + frame_interval` while any
    /// tween is moving (capped at the moment it lands, so the last frame
    /// shows the exact target), and `None` when nothing is — no timer, no
    /// frame. This is the *only* thing an animation adds to the loop's
    /// wake-ups.
    pub fn next_frame(&self, now: Instant, frame_interval: Duration) -> Option<Instant> {
        let landing = self
            .tweens
            .iter()
            .flatten()
            .filter_map(|t| t.end(now))
            .max()?;
        Some((now + frame_interval).min(landing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS8: Duration = Duration::from_millis(8);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn no_active_tween_means_no_deadline() {
        let t0 = Instant::now();
        let mut c = AnimationClock::new();
        assert_eq!(
            c.next_frame(t0, MS8),
            None,
            "an empty clock never asks for a frame"
        );
        let a = c.add(0.5);
        assert_eq!(
            c.next_frame(t0, MS8),
            None,
            "a tween at rest does not either"
        );
        assert!(!c.is_animating(t0));
        // Animating to where it already is, or with zero duration, schedules nothing.
        c.animate(a, t0, 0.5, ms(100), Easing::Linear);
        assert_eq!(c.next_frame(t0, MS8), None);
        c.animate(a, t0, 1.0, Duration::ZERO, Easing::Linear);
        assert_eq!(c.next_frame(t0, MS8), None);
        assert_eq!(c.value(a, t0), 1.0, "a zero duration is a jump");
    }

    #[test]
    fn a_moving_tween_asks_for_the_next_frame_and_a_finished_one_stops() {
        let t0 = Instant::now();
        let mut c = AnimationClock::new();
        let a = c.add(0.0);
        c.animate(a, t0, 1.0, ms(100), Easing::Linear);
        assert!(c.is_animating(t0));
        assert_eq!(c.next_frame(t0, MS8), Some(t0 + MS8));
        let mid = t0 + ms(50);
        assert!((c.value(a, mid) - 0.5).abs() < 1e-4);
        assert_eq!(c.next_frame(mid, MS8), Some(mid + MS8));
        // The last frame is aimed at the landing instant, not past it.
        let near_end = t0 + ms(96);
        assert_eq!(c.next_frame(near_end, MS8), Some(t0 + ms(100)));
        // Landed: value is exact and the deadline is gone — even before tick().
        let done = t0 + ms(100);
        assert_eq!(c.value(a, done), 1.0);
        assert_eq!(c.next_frame(done, MS8), None);
        assert!(!c.is_animating(done));
        c.tick(done);
        assert_eq!(c.value(a, t0), 1.0, "tick settles it for good");
        assert_eq!(c.next_frame(t0, MS8), None);
    }

    #[test]
    fn the_deadline_follows_the_longest_running_of_several_tweens() {
        let t0 = Instant::now();
        let mut c = AnimationClock::new();
        let (a, b) = (c.add(0.0), c.add(0.0));
        c.animate(a, t0, 1.0, ms(20), Easing::Linear);
        c.animate(b, t0, 1.0, ms(200), Easing::Linear);
        let t1 = t0 + ms(30);
        assert!(c.is_animating(t1), "b is still moving after a has landed");
        assert_eq!(c.next_frame(t1, MS8), Some(t1 + MS8));
        assert_eq!(c.next_frame(t0 + ms(200), MS8), None);
    }

    #[test]
    fn retargeting_mid_flight_continues_from_the_current_value() {
        let t0 = Instant::now();
        let mut c = AnimationClock::new();
        let a = c.add(0.0);
        c.animate(a, t0, 1.0, ms(100), Easing::Linear);
        let mid = t0 + ms(40);
        let here = c.value(a, mid);
        c.animate(a, mid, 0.0, ms(100), Easing::Linear);
        assert!(
            (c.value(a, mid) - here).abs() < 1e-5,
            "no jump when the target changes"
        );
        assert!(c.value(a, mid + ms(50)) < here);
        assert_eq!(c.value(a, mid + ms(100)), 0.0);
    }

    #[test]
    fn removed_tweens_neither_animate_nor_hold_a_slot_forever() {
        let t0 = Instant::now();
        let mut c = AnimationClock::new();
        let a = c.add(0.0);
        c.animate(a, t0, 1.0, ms(100), Easing::Linear);
        c.remove(a);
        assert_eq!(c.next_frame(t0, MS8), None);
        assert_eq!(c.value(a, t0), 0.0);
        let b = c.add(2.0);
        assert_eq!(b, a, "the slot is reused");
        assert_eq!(c.value(b, t0), 2.0);
        c.set(b, 7.0);
        assert_eq!(c.value(b, t0), 7.0);
    }

    #[test]
    fn easings_hit_their_endpoints_and_are_monotonic() {
        for e in [
            Easing::Linear,
            Easing::EaseOutCubic,
            Easing::EaseInOutCubic,
            Easing::EaseInCubic,
        ] {
            assert_eq!(e.apply(0.0), 0.0, "{e:?}");
            assert!((e.apply(1.0) - 1.0).abs() < 1e-6, "{e:?}");
            assert_eq!(e.apply(-3.0), 0.0);
            assert_eq!(e.apply(9.0), 1.0);
            let mut prev = 0.0;
            for i in 1..=100 {
                let v = e.apply(i as f32 / 100.0);
                assert!(v >= prev, "{e:?} not monotonic at {i}");
                prev = v;
            }
        }
        assert!(
            Easing::EaseOutCubic.apply(0.3) > 0.3,
            "ease-out is ahead of linear early"
        );
        assert!(Easing::EaseInCubic.apply(0.3) < 0.3);
        assert!((Easing::EaseInOutCubic.apply(0.5) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn a_fade_is_a_uniform_not_an_upload() {
        // The point of per-list opacity: driving it every frame never touches the instances.
        use crate::scene::{DisplayList, QuadInstance, Rect, Rgba};
        let t0 = Instant::now();
        let mut clock = AnimationClock::new();
        let fade = clock.add(0.0);
        clock.animate(fade, t0, 1.0, ms(120), Easing::EaseOutCubic);
        let mut list = DisplayList::default();
        list.push_quad(QuadInstance::solid(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            Rgba::rgb8(9, 9, 9),
        ));
        let generation = list.generation();
        for k in 0..16 {
            list.opacity = clock.value(fade, t0 + ms(k * 8));
        }
        assert_eq!(list.generation(), generation);
        assert!(list.opacity > 0.9);
    }
}
