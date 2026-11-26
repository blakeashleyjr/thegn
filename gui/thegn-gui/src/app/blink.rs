//! The cursor's blink phase.
//!
//! A program asks for a blinking cursor with DECSCUSR; the phase flips every
//! [`BLINK_HALF`] while the focused pane shows a blinking cursor in a focused
//! window. The flip is the app's only timer for it, and it exists **only
//! then**: an unfocused window or pane, a steady cursor, a hidden cursor, an
//! overlay that owns the keyboard, or `App::cursor_blink == false` leaves no
//! deadline and a solid cursor (so an idle terminal wakes nothing).
//!
//! A keystroke or new output restarts the phase solid: a cursor that is
//! mid-blink while you type is hard to find.

use std::time::Duration;

use thegn_gfx::pacing::Instant;

use super::{App, Focus};

/// Half a blink period (xterm's default is 600 ms; terminals use 500-600).
pub const BLINK_HALF: Duration = Duration::from_millis(530);

impl App {
    fn blink_wanted(&self) -> bool {
        self.cursor_blink
            && self.window_focused
            && self.focus == Focus::Center
            && self.palette.is_none()
            && self.pair.is_none()
            && self.search.is_none()
            && self
                .focused()
                .is_some_and(|p| p.cursor_blinks && p.scrolled == 0)
    }

    fn damage_focused_pane(&mut self) {
        if let Some(id) = self.tab().map(|t| t.focus) {
            self.damage.panes.insert(id);
        }
    }

    fn show_cursor(&mut self) {
        if !self.blink_on {
            self.blink_on = true;
            self.damage_focused_pane();
        }
    }

    /// Start or stop the timer to match what is on screen (called after
    /// every event).
    pub(super) fn sync_blink(&mut self) {
        match (self.blink_wanted(), self.blink_due) {
            (true, None) => {
                self.blink_on = true;
                self.blink_due = Some(self.now + BLINK_HALF);
            }
            (false, Some(_)) => {
                self.blink_due = None;
                self.show_cursor();
            }
            (false, None) => self.show_cursor(),
            (true, Some(_)) => {}
        }
    }

    /// When the phase flips next; `None` while nothing blinks.
    pub(super) fn blink_deadline(&self) -> Option<Instant> {
        self.blink_due
    }

    /// Flip the phase.
    pub(super) fn fire_blink(&mut self, now: Instant) {
        if self.blink_due.is_some_and(|d| d <= now) {
            self.blink_on = !self.blink_on;
            self.blink_due = Some(now + BLINK_HALF);
            self.damage_focused_pane();
        }
    }

    /// Input or output: solid again, and a full half period before the next flip.
    pub(super) fn blink_restart(&mut self) {
        if self.blink_due.is_some() {
            self.blink_due = Some(self.now + BLINK_HALF);
            self.show_cursor();
        }
    }
}

#[cfg(test)]
mod tests;
