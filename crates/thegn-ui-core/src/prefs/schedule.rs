//! Debounced-write policy for a [`PrefsStore`](super::PrefsStore), as pure state.
//!
//! A preference changes on a keystroke or a mouse drag; writing the document on
//! every change would turn a drag into dozens of writes. The policy here is a
//! fixed coalescing window: the first change after a clean state starts a
//! window of `delay_ms`, further changes inside it are absorbed, and the flush
//! is due when the window ends. The window is **not** extended by later changes,
//! so a continuous drag cannot postpone the write forever.
//!
//! Time is a caller-supplied `u64` millisecond counter (any monotonic origin),
//! so the policy needs no clock, compiles for `wasm32`, and tests deterministically.
//! When the state is clean there is no deadline: [`WriteSchedule::wait_ms`]
//! returns `None` and the owner blocks indefinitely instead of arming a timer,
//! which is what keeps an idle client at zero wakes.

/// The default coalescing window.
pub const DEFAULT_DEBOUNCE_MS: u64 = 400;

/// When the next flush of a dirty document is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteSchedule {
    delay_ms: u64,
    dirty_since: Option<u64>,
}

impl Default for WriteSchedule {
    fn default() -> Self {
        Self::new(DEFAULT_DEBOUNCE_MS)
    }
}

impl WriteSchedule {
    /// A clean schedule with a coalescing window of `delay_ms`.
    pub const fn new(delay_ms: u64) -> Self {
        Self {
            delay_ms,
            dirty_since: None,
        }
    }

    /// Record a change at `now_ms`. Only the first change after a clean state
    /// starts the window; later ones leave the deadline where it was.
    pub fn mark_dirty(&mut self, now_ms: u64) {
        self.dirty_since.get_or_insert(now_ms);
    }

    /// Whether anything is waiting to be written.
    pub fn is_dirty(&self) -> bool {
        self.dirty_since.is_some()
    }

    /// When the flush is due, or `None` when clean (no timer should exist).
    pub fn deadline_ms(&self) -> Option<u64> {
        self.dirty_since.map(|t| t.saturating_add(self.delay_ms))
    }

    /// Milliseconds until the flush is due (`0` when overdue), or `None` when
    /// clean.
    pub fn wait_ms(&self, now_ms: u64) -> Option<u64> {
        self.deadline_ms().map(|d| d.saturating_sub(now_ms))
    }

    /// Whether a flush is due at `now_ms`.
    pub fn is_due(&self, now_ms: u64) -> bool {
        self.wait_ms(now_ms) == Some(0)
    }

    /// Claim the flush if it is due: returns `true` and goes clean. A change
    /// that lands while the write runs calls [`Self::mark_dirty`] again and
    /// starts a fresh window.
    pub fn take_if_due(&mut self, now_ms: u64) -> bool {
        if self.is_due(now_ms) {
            self.dirty_since = None;
            true
        } else {
            false
        }
    }

    /// Claim the flush regardless of the window (shutdown, explicit save):
    /// returns whether there was anything to write, and goes clean.
    pub fn take_now(&mut self) -> bool {
        self.dirty_since.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_has_no_deadline_and_never_flushes() {
        let mut s = WriteSchedule::new(100);
        assert!(!s.is_dirty());
        assert_eq!(s.deadline_ms(), None);
        assert_eq!(s.wait_ms(10_000), None);
        assert!(!s.is_due(10_000));
        assert!(!s.take_if_due(10_000));
        assert!(!s.take_now());
    }

    #[test]
    fn first_change_starts_the_window_and_later_ones_do_not_extend_it() {
        let mut s = WriteSchedule::new(100);
        s.mark_dirty(1_000);
        s.mark_dirty(1_050);
        s.mark_dirty(1_099);
        assert_eq!(s.deadline_ms(), Some(1_100));
        assert_eq!(s.wait_ms(1_060), Some(40));
        assert!(!s.is_due(1_099));
        assert!(s.is_due(1_100));
    }

    #[test]
    fn taking_a_due_flush_goes_clean_and_a_new_change_opens_a_new_window() {
        let mut s = WriteSchedule::new(100);
        s.mark_dirty(0);
        assert!(!s.take_if_due(99));
        assert!(s.is_dirty());
        assert!(s.take_if_due(100));
        assert!(!s.is_dirty());
        s.mark_dirty(500);
        assert_eq!(s.deadline_ms(), Some(600));
    }

    #[test]
    fn overdue_waits_zero_and_take_now_ignores_the_window() {
        let mut s = WriteSchedule::new(100);
        s.mark_dirty(0);
        assert_eq!(s.wait_ms(9_999), Some(0));
        let mut early = WriteSchedule::new(100);
        early.mark_dirty(0);
        assert!(early.take_now());
        assert!(!early.is_dirty());
        assert!(!early.take_now());
    }

    #[test]
    fn deadline_saturates_instead_of_overflowing() {
        let mut s = WriteSchedule::new(u64::MAX);
        s.mark_dirty(u64::MAX - 1);
        assert_eq!(s.deadline_ms(), Some(u64::MAX));
    }

    #[test]
    fn default_uses_the_documented_window() {
        let mut s = WriteSchedule::default();
        s.mark_dirty(0);
        assert_eq!(s.deadline_ms(), Some(DEFAULT_DEBOUNCE_MS));
    }
}
