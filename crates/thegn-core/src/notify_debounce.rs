//! Burst suppression for repeat notifications: a flaky remote pane that
//! crash-respawns emits an identical `process_failed` every few seconds — one
//! alert is signal, ten are noise. Pure sliding-window dedup keyed
//! `(worktree, kind)`; the host's notify chokepoint consults it before
//! recording.

use std::collections::HashMap;

/// Map size at which the first opportunistic cleanup runs.
const CLEANUP_FLOOR: usize = 256;
/// Hard bound on tracked keys. Past it the oldest entries are evicted (down to
/// half the cap) even when still young: a forgotten key can at worst let one
/// repeat through early, while an unbounded map grows forever.
const HARD_CAP: usize = 4096;

/// Sliding-window notification dedup. First emission in a window passes;
/// identical `(worktree, kind)` pairs within `window_secs` are suppressed.
#[derive(Debug)]
pub struct NotifyDebounce {
    window_secs: i64,
    last: HashMap<(String, String), i64>,
    /// High-water mark: cleanup runs only once `last` grows past it, and it is
    /// reset to twice the surviving size, so cleanup cost stays amortized O(1)
    /// per emission even when every key is still young.
    cleanup_at: usize,
}

impl Default for NotifyDebounce {
    fn default() -> Self {
        NotifyDebounce::new(60)
    }
}

impl NotifyDebounce {
    pub fn new(window_secs: i64) -> Self {
        NotifyDebounce {
            window_secs,
            last: HashMap::new(),
            cleanup_at: CLEANUP_FLOOR,
        }
    }

    /// Should a `(worktree, kind)` notification at unix time `now` emit?
    /// Advances the window on emission; suppressed repeats do NOT extend it,
    /// so a steady failure re-alerts once per window rather than never.
    /// A wall clock that stepped backwards (NTP correction, VM resume) makes
    /// the elapsed time negative; that re-opens the window instead of muting
    /// the pair until the clock catches up with the old stamp.
    pub fn allow(&mut self, worktree: &str, kind: &str, now: i64) -> bool {
        let key = (worktree.to_string(), kind.to_string());
        match self.last.get(&key) {
            Some(&t) if (0..self.window_secs).contains(&now.saturating_sub(t)) => false,
            _ => {
                self.last.insert(key, now);
                if self.last.len() > self.cleanup_at {
                    self.cleanup(now);
                }
                true
            }
        }
    }

    /// Drop long-expired entries so a session that touches many worktrees
    /// doesn't accrete; evict the oldest past `HARD_CAP`; then move the
    /// high-water mark so the next pass waits for the map to double.
    fn cleanup(&mut self, now: i64) {
        let w = self.window_secs;
        self.last
            .retain(|_, t| now.saturating_sub(*t) < w.saturating_mul(4));
        // If expiry freed just one slot at the cap, keep enough headroom that
        // the next cleanup is separated by roughly half a map of insertions.
        if self.last.len() >= HARD_CAP {
            let mut ages: Vec<i64> = self.last.values().copied().collect();
            let excess = self.last.len() - HARD_CAP / 2;
            let (_, &mut cutoff, _) = ages.select_nth_unstable(excess - 1);
            // Evict everything strictly older than the cutoff, then enough
            // entries at the cutoff time to land exactly on the target size.
            let mut at_cutoff = excess - self.last.values().filter(|&&t| t < cutoff).count();
            self.last.retain(|_, t| {
                if *t < cutoff {
                    false
                } else if *t == cutoff && at_cutoff > 0 {
                    at_cutoff -= 1;
                    false
                } else {
                    true
                }
            });
        }
        self.cleanup_at = (self.last.len() * 2).clamp(CLEANUP_FLOOR, HARD_CAP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_repeats_within_window_then_realerts() {
        let mut d = NotifyDebounce::new(60);
        assert!(d.allow("/wt/a", "process_failed", 1000), "first passes");
        assert!(
            !d.allow("/wt/a", "process_failed", 1005),
            "burst suppressed"
        );
        assert!(!d.allow("/wt/a", "process_failed", 1059), "still inside");
        assert!(d.allow("/wt/a", "process_failed", 1060), "window re-opens");
        // Suppressed repeats did not extend the window (re-alert happened at
        // 1060, not 1059+60).
    }

    #[test]
    fn distinct_keys_do_not_interfere() {
        let mut d = NotifyDebounce::new(60);
        assert!(d.allow("/wt/a", "process_failed", 1000));
        assert!(d.allow("/wt/b", "process_failed", 1001), "other worktree");
        assert!(d.allow("/wt/a", "agent_failed", 1002), "other kind");
    }

    #[test]
    fn backward_clock_step_does_not_mute_the_pair() {
        let mut d = NotifyDebounce::new(60);
        assert!(d.allow("/wt/a", "process_failed", 10_000));
        // The wall clock steps back an hour: the elapsed time is negative,
        // which must not read as "still inside the window" for the next hour.
        assert!(
            d.allow("/wt/a", "process_failed", 10_000 - 3_600),
            "a backwards clock step re-opens the window"
        );
        // The window is re-anchored at the new clock reading.
        assert!(!d.allow("/wt/a", "process_failed", 10_000 - 3_590));
    }

    #[test]
    fn cleanup_keeps_the_map_bounded() {
        let mut d = NotifyDebounce::new(60);
        for i in 0..400 {
            // Spread far apart in time so old entries age out at cleanup.
            assert!(d.allow(&format!("/wt/{i}"), "process_failed", i * 1000));
        }
        assert!(
            d.last.len() <= 257,
            "opportunistic cleanup ran: {}",
            d.last.len()
        );
    }

    #[test]
    fn young_keys_do_not_trigger_cleanup_on_every_emission() {
        // Regression: with more than 256 young keys every allowed emission ran
        // a full `retain` that removed nothing. The high-water mark now waits
        // for the map to double before the next pass.
        let mut d = NotifyDebounce::new(60);
        for i in 0..=CLEANUP_FLOOR {
            assert!(d.allow(&format!("/wt/{i}"), "process_failed", 1000));
        }
        assert_eq!(d.last.len(), CLEANUP_FLOOR + 1, "all keys are young");
        assert_eq!(d.cleanup_at, (CLEANUP_FLOOR + 1) * 2);
    }

    #[test]
    fn hard_cap_bounds_the_map_even_when_every_key_is_young() {
        // Regression: young keys were never evicted, so the map was unbounded.
        // A long window keeps every key young for the whole test.
        let mut d = NotifyDebounce::new(1000);
        for i in 0..(HARD_CAP * 3) {
            let now = 1000 + i64::try_from(i / 100).unwrap();
            assert!(d.allow(&format!("/wt/{i}"), "process_failed", now));
            assert!(d.last.len() <= HARD_CAP, "{}", d.last.len());
        }
        // The newest key survived (still suppressed); the oldest was evicted,
        // so it may alert again even though its window has not elapsed.
        let newest = format!("/wt/{}", HARD_CAP * 3 - 1);
        assert!(!d.allow(&newest, "process_failed", 1000 + 122));
        assert!(d.allow("/wt/0", "process_failed", 1000 + 122));
    }

    #[test]
    fn near_cap_cleanup_leaves_headroom_for_steady_turnover() {
        // Before the fix, one expired slot at the cap left len == cleanup_at,
        // so the next insertion scanned all entries again.
        let mut d = NotifyDebounce::new(3_600);
        for i in 0..(HARD_CAP - 1) {
            d.last.insert((format!("/wt/{i}"), "kind".into()), 1000);
        }
        d.last.insert(("/wt/expired".into(), "kind".into()), -20_000);
        d.cleanup_at = HARD_CAP;

        assert!(d.allow("/wt/first", "kind", 1000));
        assert_eq!(d.last.len(), HARD_CAP / 2, "cleanup should leave headroom");
        for i in 0..(HARD_CAP / 2) {
            assert!(d.allow(&format!("/wt/turnover/{i}"), "kind", 1001 + i as i64));
        }
        assert_eq!(d.last.len(), HARD_CAP, "no repeated scan during turnover");
        assert!(d.allow(
            "/wt/next-cleanup",
            "kind",
            1001 + (HARD_CAP / 2) as i64
        ));
        assert_eq!(d.last.len(), HARD_CAP / 2);
    }
}
