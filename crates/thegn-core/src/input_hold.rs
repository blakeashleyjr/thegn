//! Hold injected messages while the user is typing a draft in the pane.
//!
//! A pipeline, Lead or queued prompt sent into an agent pane lands in the
//! middle of whatever the user is typing there. [`DraftTracker`] watches the
//! keystrokes the user types (never the injected ones) and answers one
//! question: how much longer must an injected send wait right now? The answer
//! is "until the pane has been quiet for [`HoldConfig::quiet`]", bounded by
//! "[`HoldConfig::cap`] after the send was first held". The cap is what stops a
//! user who types continuously from starving a send forever.
//!
//! An idle pane, or one whose last line was submitted with Enter, answers
//! immediately. The clock is passed in, so the tests drive simulated keystrokes
//! at chosen instants without sleeping.

use std::time::{Duration, Instant};

/// Default quiet period: an unfinished draft with no keys for this long no
/// longer blocks an injected send.
pub const DEFAULT_QUIET: Duration = Duration::from_secs(3);

/// Default cap: an injected send is never held longer than this, however
/// steadily the user types.
pub const DEFAULT_CAP: Duration = Duration::from_secs(60);

/// Largest configurable cap, leaving time for the control request to complete
/// within its five-minute long-request deadline.
pub const MAX_CAP_SECS: u64 = 240;

/// The two delays that bound a held injected send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldConfig {
    /// Pane quiet time after the last keystroke that releases the hold.
    pub quiet: Duration,
    /// Longest a single send may be held, measured from its first hold.
    pub cap: Duration,
}

impl Default for HoldConfig {
    fn default() -> Self {
        Self {
            quiet: DEFAULT_QUIET,
            cap: DEFAULT_CAP,
        }
    }
}

/// Per-session record of the user's unfinished draft.
///
/// Only the user's keystrokes feed it. An Enter (CR or LF) submits the draft;
/// printable bytes after the last Enter in a write open one again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DraftTracker {
    last_key_at: Option<Instant>,
    draft_open: bool,
}

impl DraftTracker {
    /// Record user keystrokes written to the pane at `now`. An empty write is
    /// ignored.
    pub fn note_keys(&mut self, bytes: &[u8], now: Instant) {
        if bytes.is_empty() {
            return;
        }
        self.last_key_at = Some(now);
        self.draft_open = match bytes.iter().rposition(|b| matches!(*b, b'\r' | b'\n')) {
            Some(enter) => enter + 1 < bytes.len(),
            None => true,
        };
    }

    /// Whether the user has typed into the pane since the last submitted line.
    pub fn draft_open(&self) -> bool {
        self.draft_open
    }

    /// How much longer an injected send that was first held at `held_since`
    /// must wait at `now`. `None` means deliver now. A `Some` duration is
    /// always positive, so a caller that sleeps for it and asks again makes
    /// progress.
    pub fn hold_remaining(
        &self,
        held_since: Instant,
        now: Instant,
        cfg: &HoldConfig,
    ) -> Option<Duration> {
        if !self.draft_open {
            return None;
        }
        // Admission bounds user config. Keep this defensive for HoldConfig
        // values supplied directly: clamp the cap and avoid overflowing
        // `Instant` when adding either delay.
        let cap = cfg.cap.min(Duration::from_secs(MAX_CAP_SECS));
        let cap_at = held_since.checked_add(cap)?;
        let quiet_at = self
            .last_key_at?
            .checked_add(cfg.quiet)
            .map_or(cap_at, |quiet_at| quiet_at.min(cap_at));
        if now >= quiet_at {
            return None;
        }
        Some(quiet_at - now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn idle_pane_delivers_immediately() {
        let base = Instant::now();
        let tracker = DraftTracker::default();
        assert!(!tracker.draft_open());
        assert_eq!(
            tracker.hold_remaining(base, base, &HoldConfig::default()),
            None
        );
    }

    #[test]
    fn typed_draft_holds_until_three_seconds_of_quiet() {
        let base = Instant::now();
        let cfg = HoldConfig::default();
        let mut tracker = DraftTracker::default();
        tracker.note_keys(b"fix the", at(base, 0));
        tracker.note_keys(b" bug", at(base, 1_000));
        assert!(tracker.draft_open());

        // Injected at 1.5 s: last key at 1.0 s, so 2.5 s of quiet remain.
        assert_eq!(
            tracker.hold_remaining(at(base, 1_500), at(base, 1_500), &cfg),
            Some(Duration::from_millis(2_500))
        );
        // Quiet reached at 4.0 s: deliver.
        assert_eq!(
            tracker.hold_remaining(at(base, 4_000), at(base, 4_000), &cfg),
            None
        );
    }

    #[test]
    fn continuous_typing_cannot_starve_past_the_cap() {
        let base = Instant::now();
        let cfg = HoldConfig::default();
        let mut tracker = DraftTracker::default();
        let held_since = at(base, 0);
        // A key every second for 90 s: the pane is never quiet for 3 s, so only
        // the 60 s cap can release the send.
        for s in 0..=90u64 {
            tracker.note_keys(b"x", at(base, s * 1_000));
            let now = at(base, s * 1_000 + 500);
            let wait = tracker.hold_remaining(held_since, now, &cfg);
            if s >= 60 {
                assert_eq!(wait, None, "held past the cap at {s}.5 s");
            } else {
                assert!(wait.is_some(), "released before the cap at {s}.5 s");
            }
        }
    }

    #[test]
    fn enter_submits_the_draft_so_the_send_is_immediate() {
        let base = Instant::now();
        let cfg = HoldConfig::default();
        let mut tracker = DraftTracker::default();
        tracker.note_keys(b"draft", at(base, 0));
        assert!(tracker.draft_open());
        tracker.note_keys(b"\r", at(base, 100));
        assert!(!tracker.draft_open());
        assert_eq!(
            tracker.hold_remaining(at(base, 100), at(base, 100), &cfg),
            None
        );
    }

    #[test]
    fn text_after_enter_in_one_write_is_a_new_draft() {
        let base = Instant::now();
        let mut tracker = DraftTracker::default();
        tracker.note_keys(b"ls\rfo", at(base, 0));
        assert!(tracker.draft_open());
        tracker.note_keys(b"o\n", at(base, 10));
        assert!(!tracker.draft_open());
    }

    #[test]
    fn empty_write_changes_nothing() {
        let base = Instant::now();
        let mut tracker = DraftTracker::default();
        tracker.note_keys(b"", at(base, 0));
        assert!(!tracker.draft_open());
    }

    #[test]
    fn oversized_direct_hold_config_delays_do_not_panic_and_cap_is_clamped() {
        let base = Instant::now();
        let cfg = HoldConfig {
            quiet: Duration::from_secs(u64::MAX),
            cap: Duration::from_secs(u64::MAX),
        };
        let mut tracker = DraftTracker::default();
        tracker.note_keys(b"a", base);
        // A directly supplied value is bounded by the cap even though normal
        // daemon config admission rejects values beyond its documented range.
        assert_eq!(
            tracker.hold_remaining(base, base, &cfg),
            Some(Duration::from_secs(MAX_CAP_SECS))
        );
        assert_eq!(
            tracker.hold_remaining(base, at(base, MAX_CAP_SECS * 1_000), &cfg),
            None
        );
    }

    #[test]
    fn custom_quiet_and_cap_are_honoured() {
        let base = Instant::now();
        let cfg = HoldConfig {
            quiet: Duration::from_millis(500),
            cap: Duration::from_secs(2),
        };
        let mut tracker = DraftTracker::default();
        tracker.note_keys(b"a", base);
        assert_eq!(
            tracker.hold_remaining(base, base, &cfg),
            Some(Duration::from_millis(500))
        );
        // Keep typing every 200 ms: the 2 s cap releases the send at 2 s.
        for ms in (200..=2_000u64).step_by(200) {
            tracker.note_keys(b"a", at(base, ms));
        }
        assert_eq!(tracker.hold_remaining(base, at(base, 2_000), &cfg), None);
        assert!(
            tracker
                .hold_remaining(base, at(base, 1_800), &cfg)
                .is_some()
        );
    }
}
