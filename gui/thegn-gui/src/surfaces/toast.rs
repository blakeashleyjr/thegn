//! Toasts: short messages that stack in a corner, time out by themselves and
//! can be dismissed.
//!
//! The model is a pure state machine over the loop's clock. **Nothing here
//! runs a timer**: the app asks [`Toasts::deadline`] for the one instant it
//! needs to wake at (the next expiry, or the next frame of an entrance fade)
//! and the loop sleeps until then; with no toast on screen there is no
//! deadline and no cost. Under reduced motion a toast appears at full
//! opacity and arms no animation frame.
//!
//! Every toast is also an inbox entry (see [`super::inbox`]); a toast that
//! times out has not been lost.

use std::time::Duration;

use thegn_gfx::anim::{Easing, Tween};
use thegn_gfx::pacing::Instant;

/// How serious a message is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Level {
    /// Something happened.
    Info,
    /// Something worked.
    Success,
    /// Something was refused or is degraded.
    Warn,
    /// Something failed.
    Error,
}

impl Level {
    /// How long a toast of this level stays.
    pub fn lifetime(self) -> Duration {
        match self {
            Self::Info => Duration::from_secs(4),
            Self::Success => Duration::from_secs(3),
            Self::Warn => Duration::from_secs(7),
            Self::Error => Duration::from_secs(10),
        }
    }

    /// A word for the level (the inbox's and accessibility labels).
    pub fn word(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Success => "Done",
            Self::Warn => "Warning",
            Self::Error => "Error",
        }
    }
}

/// The level a free-text notice reads as. The app's older one-line notices
/// carry no level; their wording does (`kill refused: …`, `copy: failed`).
pub fn classify(text: &str) -> Level {
    let t = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&[
        "failed",
        "error",
        "rejected",
        "unauthorized",
        "offline",
        "unreachable",
        "denied",
    ]) {
        Level::Error
    } else if has(&[
        "refused",
        "cannot",
        "can't",
        "could not",
        "not allowed",
        "unavailable",
        "observer",
        "no theme",
        "not on this daemon",
        "still waiting",
        "waiting for",
    ]) {
        Level::Warn
    } else if has(&["copied", "connected", "saved", "applied", "pasted"]) {
        Level::Success
    } else {
        Level::Info
    }
}

/// One toast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    /// Identity (stable while it is on screen).
    pub id: u64,
    /// Severity.
    pub level: Level,
    /// The message.
    pub text: String,
    /// How many times it arrived while on screen (`2` reads "×2").
    pub count: u32,
    /// When it goes away.
    pub expires: Instant,
}

/// The most toasts shown at once; older ones leave the screen (not the inbox).
pub const MAX_VISIBLE: usize = 4;

/// How much longer a toast under the pointer is kept after each deadline.
const HOVER_GRACE: Duration = Duration::from_secs(2);

/// Gap between frames of the entrance fade (about 120 Hz; the pacer
/// coalesces to the display).
const FRAME: Duration = Duration::from_millis(8);

/// The visible stack.
#[derive(Clone, Debug)]
pub struct Toasts {
    items: Vec<Toast>,
    next_id: u64,
    /// The toast the pointer is over (it is not timed out while held).
    hover: Option<u64>,
    /// Opacity of the stack: fades in when the first toast appears.
    enter: Tween,
    /// The loop's last clock reading; `None` before the first toast or tick,
    /// when nothing has moved and the stack is at rest.
    now: Option<Instant>,
    reduced: bool,
}

impl Default for Toasts {
    fn default() -> Self {
        Self::new()
    }
}

impl Toasts {
    /// An empty stack.
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            next_id: 1,
            hover: None,
            enter: Tween::new(1.0),
            now: None,
            reduced: false,
        }
    }

    /// Honour the reduced-motion preference.
    pub fn set_reduced(&mut self, reduced: bool) {
        self.reduced = reduced;
        if reduced {
            self.enter.set(1.0);
        }
    }

    /// Land the entrance fade now, without changing the reduced-motion
    /// preference (a harness stepping no clock; see `App::land_motion`).
    pub fn land(&mut self) {
        self.enter.set(1.0);
    }

    /// Show `text`. A message identical to one on screen refreshes it (and
    /// counts) instead of stacking another. Returns the toast's id.
    pub fn push(&mut self, now: Instant, level: Level, text: &str) -> u64 {
        self.now = Some(now);
        let expires = now + level.lifetime();
        if let Some(t) = self
            .items
            .iter_mut()
            .find(|t| t.level == level && t.text == text)
        {
            t.count += 1;
            t.expires = expires;
            return t.id;
        }
        if self.items.is_empty() {
            self.enter.set(0.0);
            if !self.reduced {
                self.enter.retarget(
                    now,
                    1.0,
                    crate::ui::tokens::motion::TOAST_IN.duration(false),
                    Easing::EaseOutCubic,
                );
            } else {
                self.enter.set(1.0);
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Toast {
            id,
            level,
            text: text.to_string(),
            count: 1,
            expires,
        });
        let over = self.items.len().saturating_sub(MAX_VISIBLE);
        self.items.drain(..over);
        id
    }

    /// The toasts, oldest first.
    pub fn items(&self) -> &[Toast] {
        &self.items
    }

    /// Whether nothing is showing.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Remove toast `id`. Returns whether it was there.
    pub fn dismiss(&mut self, id: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|t| t.id != id);
        if self.hover == Some(id) {
            self.hover = None;
        }
        self.items.len() != before
    }

    /// Remove every toast. Returns whether any was showing.
    pub fn dismiss_all(&mut self) -> bool {
        self.hover = None;
        !std::mem::take(&mut self.items).is_empty()
    }

    /// The pointer is over toast `id` (or none) at `now`. A toast being read is
    /// kept, and **arms no timer** while it is held; when the pointer leaves it
    /// gets a short grace period from that moment.
    pub fn set_hover(&mut self, now: Instant, id: Option<u64>) -> bool {
        let changed = self.hover != id;
        if changed && let Some(prev) = self.hover {
            let until = now + HOVER_GRACE;
            if let Some(t) = self.items.iter_mut().find(|t| t.id == prev) {
                t.expires = t.expires.max(until);
            }
        }
        self.hover = id;
        changed
    }

    /// Advance to `now`: drop what has expired (a held toast stays). Returns
    /// whether the stack changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.now = Some(now);
        let hover = self.hover;
        let before = self.items.len();
        self.items
            .retain(|t| Some(t.id) == hover || t.expires > now);
        self.items.len() != before
    }

    /// The stack's opacity now (an entrance fade; `1.0` at rest).
    pub fn opacity(&self) -> f32 {
        self.now.map_or(1.0, |now| self.enter.value(now))
    }

    /// Whether the entrance fade needs frames at `now`.
    pub fn animating(&self) -> bool {
        self.now.is_some_and(|now| self.enter.is_active(now))
    }

    /// Move the sampling clock without expiring anything (the loop's frame
    /// clock); returns whether the fade needs a frame, including the one that
    /// lands it.
    pub fn advance(&mut self, now: Instant) -> bool {
        let was = self.animating();
        self.now = Some(now);
        was || self.enter.is_active(now)
    }

    /// When the app must next wake for the toasts; `None` while there is
    /// nothing to expire and nothing fading.
    pub fn deadline(&self) -> Option<Instant> {
        if self.items.is_empty() {
            return None;
        }
        let hover = self.hover;
        let expiry = self
            .items
            .iter()
            .filter(|t| Some(t.id) != hover)
            .map(|t| t.expires)
            .min();
        let frame = self.now.and_then(|now| {
            self.enter
                .end(now)
                .map(|end| (now + FRAME).min(end))
        });
        match (expiry, frame) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

#[cfg(test)]
mod tests;
