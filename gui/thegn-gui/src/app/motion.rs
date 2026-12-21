//! Chrome motion: the palette (and pairing prompt) fading in and the sidebar
//! and right panel sliding in.
//!
//! Built on `thegn_gfx::anim::Tween`, which only has a value while it moves.
//! The idle contract is the point: [`Motion::deadline`] is `Some` only while
//! a tween is in flight, and **the frame that lands each one is requested**
//! (so the UI never freezes at 97%); the moment all have landed it is `None`
//! and the loop sleeps. Under reduced motion every tween is born finished: no
//! deadline, the end state at once.
//!
//! What moves is per-list uniform state (`DisplayList::opacity`,
//! `translate`), applied by the view as a zone's placement, so a frame of
//! animation uploads no instances and rebuilds no zone (the memo key does not
//! include the animated values).

use std::time::Duration;

use thegn_gfx::anim::{Easing, Tween};
use thegn_gfx::pacing::Instant;

use crate::ui::tokens::motion::{PALETTE_OPEN, PANEL_SNAP};
use crate::ui::tokens::{Easing as TokenEasing, Motion as MotionSpec};

/// Gap between animation frames (about 120 Hz; the pacer coalesces to the
/// display).
const FRAME: Duration = Duration::from_millis(8);

/// How far the palette rises while it fades in (logical px), from tokens.
pub const PALETTE_RISE: f32 = crate::ui::tokens::motion::PALETTE_RISE;

fn easing(e: TokenEasing) -> Easing {
    match e {
        TokenEasing::Linear => Easing::Linear,
        TokenEasing::EaseInOut => Easing::EaseInOutCubic,
        // Entrances decelerate; the spring settles without overshoot, which an
        // ease-out approximates for a one-way slide.
        _ => Easing::EaseOutCubic,
    }
}

/// The animated chrome values.
#[derive(Clone, Debug)]
pub struct Motion {
    reduced: bool,
    /// The last time seen (the loop's clock): values are sampled here.
    now: Instant,
    /// Palette / pairing prompt: 0 = just opened, 1 = settled.
    palette: Tween,
    /// Sidebar slide-in: 0 = off the left edge, 1 = in place.
    sidebar: Tween,
    /// Right panel slide-in: 0 = off the right edge, 1 = in place.
    panel: Tween,
}

impl Motion {
    /// Everything at rest (settled), as of `now`.
    pub fn new(reduced: bool, now: Instant) -> Self {
        Self {
            reduced,
            now,
            palette: Tween::new(1.0),
            sidebar: Tween::new(1.0),
            panel: Tween::new(1.0),
        }
    }

    /// Whether reduced motion is on.
    pub fn reduced(&self) -> bool {
        self.reduced
    }

    /// Honour (or stop honouring) the user's reduced-motion preference. A
    /// switch to reduced snaps whatever is moving to its end.
    pub fn set_reduced(&mut self, reduced: bool) {
        self.reduced = reduced;
        if reduced {
            for t in [&mut self.palette, &mut self.sidebar, &mut self.panel] {
                let end = t.target();
                t.set(end);
            }
        }
    }

    /// Land every tween at its end value now, leaving the reduced-motion
    /// preference alone: what the screen shows once the animations finish.
    pub fn land(&mut self) {
        for t in [&mut self.palette, &mut self.sidebar, &mut self.panel] {
            let end = t.target();
            t.set(end);
        }
    }

    fn run(reduced: bool, t: &mut Tween, now: Instant, spec: MotionSpec) {
        t.set(0.0);
        if reduced {
            t.set(1.0);
        } else {
            t.retarget(
                now,
                1.0,
                Duration::from_millis(u64::from(spec.ms)),
                easing(spec.easing),
            );
        }
    }

    /// The palette (or the pairing prompt) just opened.
    pub fn palette_opened(&mut self, now: Instant) {
        self.now = now;
        Self::run(self.reduced, &mut self.palette, now, PALETTE_OPEN);
    }

    /// The sidebar was just shown.
    pub fn sidebar_shown(&mut self, now: Instant) {
        self.now = now;
        Self::run(self.reduced, &mut self.sidebar, now, PANEL_SNAP);
    }

    /// The right panel was just shown.
    pub fn panel_shown(&mut self, now: Instant) {
        self.now = now;
        Self::run(self.reduced, &mut self.panel, now, PANEL_SNAP);
    }

    /// The palette's opacity, `0..=1`.
    pub fn palette_opacity(&self) -> f32 {
        self.palette.value(self.now)
    }

    /// How far below its resting place the palette still sits (physical px at
    /// `scale`): it rises into place as it fades in.
    pub fn palette_offset(&self, scale: f32) -> f32 {
        (1.0 - self.palette.value(self.now)) * PALETTE_RISE * scale
    }

    /// The sidebar's horizontal offset: negative (left of its place) while it
    /// slides in, `0` once settled. `width` is its physical width.
    pub fn sidebar_offset(&self, width: f32) -> f32 {
        -(1.0 - self.sidebar.value(self.now)) * width
    }

    /// The right panel's horizontal offset: positive (right of its place) while
    /// it slides in, `0` once settled.
    pub fn panel_offset(&self, width: f32) -> f32 {
        (1.0 - self.panel.value(self.now)) * width
    }

    fn any_active(&self, now: Instant) -> bool {
        [&self.palette, &self.sidebar, &self.panel]
            .iter()
            .any(|t| t.is_active(now))
    }

    /// Move the sampling clock to `now`. Returns whether a frame is needed:
    /// something was moving up to `now`, **including the frame on which it
    /// lands** (the last sample is the exact target, and must be drawn).
    pub fn advance(&mut self, now: Instant) -> bool {
        let was = self.any_active(self.now);
        self.now = now;
        was || self.any_active(now)
    }

    /// When the next animation frame is due; `None` when everything is at
    /// rest (the loop may sleep).
    pub fn deadline(&self) -> Option<Instant> {
        let landing = [&self.palette, &self.sidebar, &self.panel]
            .iter()
            .filter_map(|t| t.end(self.now))
            .min()?;
        Some((self.now + FRAME).min(landing))
    }
}

impl super::App {
    /// Whether the user asked for less motion.
    pub fn reduced_motion(&self) -> bool {
        self.motion.reduced()
    }

    /// Land every chrome animation (overlay fades, side-zone slides, the toast
    /// entrance) at its end state now, whatever the clock says.
    ///
    /// For harnesses and screenshot tooling that step no clock: an overlay
    /// opened an instant ago is otherwise at opacity 0 and draws nothing. It
    /// does not touch the reduced-motion preference, so the scene is the one a
    /// user sees after the animation, not the calmed one.
    pub fn land_motion(&mut self) {
        self.motion.land();
        self.surfaces.toasts.land();
        self.damage.chrome = true;
    }

    /// Honour the user's reduced-motion preference (the OS setting, or the
    /// client config): animations land at once and arm no deadline.
    pub fn set_reduced_motion(&mut self, reduced: bool) {
        self.motion.set_reduced(reduced);
        self.damage.chrome = true;
    }
}

#[cfg(test)]
mod tests;
