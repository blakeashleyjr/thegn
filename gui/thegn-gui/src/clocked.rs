//! The clock edge of the app: the only place [`App`] meets the wall clock.
//!
//! The state machine ([`crate::app`]) is a pure function of the events it is
//! handed and the moment each happened ([`App::update_at`]); it never reads a
//! clock, which is what the `gui-purity` ratchet keeps true. Callers that have
//! no clock of their own to hand in (a test, a scene, a one-off tool) use
//! these two conveniences, which read it once, here.

use thegn_gfx::pacing::Instant;
use web_time::{SystemTime, UNIX_EPOCH};

use crate::app::{App, Effect, UiEvent};
use crate::theme::Theme;

/// Wall-clock milliseconds since the epoch, read once per event at this edge.
fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl App {
    /// A fresh app, started now.
    pub fn new(theme: Theme, demo: bool) -> Self {
        Self::new_at(theme, demo, Instant::now(), wall_ms())
    }

    /// Apply one event that happened now.
    pub fn update(&mut self, ev: UiEvent) -> Vec<Effect> {
        self.update_at(ev, Instant::now(), wall_ms())
    }
}
