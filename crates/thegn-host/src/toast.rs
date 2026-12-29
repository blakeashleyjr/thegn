//! Transient popup messages — "toasts". A small, time-bounded stack of
//! notifications rendered as a bottom-anchored overlay (zellij-style): an
//! action announces itself ("Text copied to clipboard") and the message fades
//! after a TTL without stealing focus or dimming the screen.
//!
//! The stack model (push/cap, expiry pruning, next-expiry) and the styled
//! line builder are pure and unit-tested; the host owns one [`Toasts`] and
//! schedules a one-shot wake at `Toasts::next_expiry` so an expired toast
//! clears even with no further input (the event loop never polls on a timer).

use std::time::{Duration, Instant};

use termwiz::surface::Surface;

use crate::chrome::S;
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::seg::{Line, Tok, seg};
use thegn_core::notification::Priority;
use thegn_core::pipeline_report::display_cell;
use thegn_core::theme::Hue;

/// The neutral (default text) toast color — a plain acknowledgement that must
/// not pull a hue ("Text copied", "Recording saved").
pub const INFO: Tok = Tok::Slot(S::Text);
/// A positive-outcome toast color.
pub const SUCCESS: Tok = Tok::Hue(Hue::Green);

/// The toast color for a routed notification of the given effective priority —
/// the single source shared with the flag/count badges (via [`Priority::hue`]):
/// `Info` stays neutral, `Notice`/`Alert` pick up their accent hue.
pub fn priority_color(p: Priority) -> Tok {
    p.hue().map_or(INFO, Tok::Hue)
}

/// One transient message and the instant it should disappear.
#[derive(Debug, Clone)]
pub struct Toast {
    pub message: String,
    /// Message + border color (see [`INFO`] / [`SUCCESS`] / [`priority_color`]).
    pub color: Tok,
    pub expires: Instant,
}

/// How long a toast stays up by default.
pub const DEFAULT_TTL: Duration = Duration::from_millis(2500);

/// At most this many toasts are kept; older ones drop off the bottom.
const MAX_TOASTS: usize = 3;

/// How many distinct once-per-config notices are remembered.
// mechanism: memory bound of the dedup set
const MAX_NOTICES: usize = 64;

/// A bounded, self-expiring stack of toasts.
#[derive(Debug, Default)]
pub struct Toasts {
    stack: Vec<Toast>,
    /// Fingerprints of the configuration notices already shown under the
    /// current configuration (THE-4024). Fixed-size hashes, oldest first.
    notices: std::collections::VecDeque<u64>,
}

impl Toasts {
    /// Push a `color`-styled toast that expires `ttl` after `now`, capping the
    /// stack to the most recent [`MAX_TOASTS`].
    pub fn push(&mut self, color: Tok, message: impl Into<String>, now: Instant, ttl: Duration) {
        self.stack.push(Toast {
            message: display_cell(&message.into()),
            color,
            expires: now + ttl,
        });
        if self.stack.len() > MAX_TOASTS {
            let overflow = self.stack.len() - MAX_TOASTS;
            self.stack.drain(0..overflow);
        }
    }

    /// Convenience: a success toast with the default TTL.
    pub fn success(&mut self, message: impl Into<String>, now: Instant) {
        self.push(SUCCESS, message, now, DEFAULT_TTL);
    }

    /// Convenience: a neutral info toast with the default TTL.
    pub fn info(&mut self, message: impl Into<String>, now: Instant) {
        self.push(INFO, message, now, DEFAULT_TTL);
    }

    /// A neutral info toast with a caller-chosen TTL (longer-lived notices).
    pub fn info_ttl(&mut self, message: impl Into<String>, now: Instant, ttl: Duration) {
        self.push(INFO, message, now, ttl);
    }

    /// Toast a configuration diagnostic (a refused trusted overlay, an
    /// invalid block) at most once per configuration (THE-4024). The same
    /// refusal is recomputed on every queue pass and worktree switch; only
    /// the first sighting toasts. Returns `true` when this call showed it, so
    /// the caller can still put the full text in the status line either way.
    /// The notice is remembered for the session, so an unchanged reload never
    /// re-arms it; the persistent inbox row (not the toast) is the durable
    /// record and is re-filed if a fixed diagnostic comes back.
    pub fn notice_once(&mut self, message: impl Into<String>, now: Instant, ttl: Duration) -> bool {
        use std::hash::{Hash, Hasher};
        let message = message.into();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        message.hash(&mut hasher);
        let key = hasher.finish();
        if self.notices.contains(&key) {
            return false;
        }
        if self.notices.len() == MAX_NOTICES {
            self.notices.pop_front();
        }
        self.notices.push_back(key);
        self.push(INFO, message, now, ttl);
        true
    }

    /// Drop every toast whose deadline has passed. Returns `true` when the
    /// stack changed (so the caller knows to re-render).
    pub fn prune(&mut self, now: Instant) -> bool {
        let before = self.stack.len();
        self.stack.retain(|t| t.expires > now);
        self.stack.len() != before
    }

    /// The earliest deadline in the stack — the instant the host must wake to
    /// prune, so an idle loop clears a toast on time without polling.
    pub fn next_expiry(&self) -> Option<Instant> {
        self.stack.iter().map(|t| t.expires).min()
    }

    /// True when no toasts are live.
    pub fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    /// The styled content lines for the live toasts (oldest first). Pure.
    pub fn lines(&self) -> Vec<Line> {
        self.stack
            .iter()
            .map(|t| Line::segs(vec![seg(t.color, t.message.clone())]))
            .collect()
    }

    /// Draw the toast stack as a bottom-anchored overlay over `screen`.
    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        if self.stack.is_empty() {
            return;
        }
        let lines = self.lines();
        let cols = self
            .stack
            .iter()
            .map(|t| crate::seg::cells(&t.message))
            .max()
            .unwrap_or(0)
            .clamp(12, 60);
        // Border picks up the newest toast's color so the kind reads at a glance.
        let border = self
            .stack
            .last()
            .map(|t| t.color)
            .unwrap_or(Tok::Slot(S::Accent));
        let spec = LayerSpec {
            cols,
            rows: lines.len(),
            anchor: Anchor::Bottom,
            // A toast must not steal the eye or dim the work behind it — and
            // no drop-shadow, which reads as rendering cruft on a transient box.
            dim: false,
            shadow: false,
            border,
            ..LayerSpec::default()
        };
        if let Some(inner) = open_layer(surface, screen, &spec) {
            crate::seg::draw_lines(surface, inner, &lines, Tok::Slot(S::Panel));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Instant {
        Instant::now()
    }

    #[test]
    fn next_expiry_is_the_earliest_deadline() {
        let mut t = Toasts::default();
        let now = Instant::now();
        assert!(t.next_expiry().is_none());
        t.info_ttl("slow", now, Duration::from_secs(8));
        t.info("fast", now);
        assert_eq!(t.next_expiry(), Some(now + DEFAULT_TTL));
        t.prune(now + DEFAULT_TTL + Duration::from_millis(1));
        assert_eq!(t.next_expiry(), Some(now + Duration::from_secs(8)));
    }

    #[test]
    fn evicting_earliest_toast_removes_its_expiry_deadline() {
        let mut toasts = Toasts::default();
        let now = Instant::now();
        toasts.info_ttl("earliest", now, Duration::from_secs(1));
        toasts.info_ttl("later one", now, Duration::from_secs(5));
        toasts.info_ttl("later two", now, Duration::from_secs(6));
        toasts.info_ttl("newest", now, Duration::from_secs(7));

        assert_eq!(toasts.next_expiry(), Some(now + Duration::from_secs(5)));
    }

    #[test]
    fn push_then_prune_after_ttl_empties_the_stack() {
        let t0 = base();
        let mut toasts = Toasts::default();
        toasts.success("Text copied to clipboard", t0);
        assert_eq!(toasts.lines().len(), 1);

        // Before the deadline: still live.
        assert!(!toasts.prune(t0 + Duration::from_millis(100)));
        assert_eq!(toasts.lines().len(), 1);

        // Past the deadline: pruned, and prune reports the change once.
        assert!(toasts.prune(t0 + DEFAULT_TTL + Duration::from_millis(1)));
        assert!(toasts.lines().is_empty());
        assert!(!toasts.prune(t0 + DEFAULT_TTL + Duration::from_secs(10)));
    }

    #[test]
    fn stack_is_capped_to_the_most_recent() {
        let t0 = base();
        let mut toasts = Toasts::default();
        for i in 0..6 {
            toasts.info(format!("msg {i}"), t0);
        }
        let lines = toasts.lines();
        assert_eq!(lines.len(), MAX_TOASTS);
    }

    #[test]
    fn distinct_ttls_expire_independently() {
        let t0 = base();
        let mut toasts = Toasts::default();
        toasts.push(INFO, "a", t0, Duration::from_secs(5));
        toasts.push(INFO, "b", t0, Duration::from_secs(2));
        // At t0+3s the 2s toast is gone but the 5s one survives.
        assert!(toasts.prune(t0 + Duration::from_secs(3)));
        assert_eq!(toasts.lines().len(), 1);
    }

    #[test]
    fn config_notice_toasts_once_even_after_the_toast_expires() {
        let mut t = Toasts::default();
        let now = base();
        let ttl = Duration::from_secs(8);
        let refusal = "/repo: trusted [project.thegn] overlay refused: add `repo_path`";
        // Ten worktree switches / queue passes recompute the same refusal.
        let shown = (0..10)
            .filter(|i| t.notice_once(refusal, now + Duration::from_secs(*i), ttl))
            .count();
        assert_eq!(shown, 1);
        assert_eq!(t.lines().len(), 1, "one toast, not a stack of repeats");
        // A different diagnostic is its own notice.
        assert!(t.notice_once("pipeline stage \"b\" is not the first stage", now, ttl));
        // The toast expires, the diagnostic persists: still no second toast.
        assert!(t.prune(now + Duration::from_secs(60)));
        assert!(t.lines().is_empty());
        assert!(!t.notice_once(refusal, now + Duration::from_secs(61), ttl));
    }

    #[test]
    fn config_notice_ledger_is_bounded() {
        let mut t = Toasts::default();
        let now = base();
        for i in 0..MAX_NOTICES + 5 {
            t.notice_once(format!("notice {i}"), now, DEFAULT_TTL);
        }
        assert_eq!(t.notices.len(), MAX_NOTICES);
        // The oldest notice fell out of the window and may show again.
        assert!(t.notice_once("notice 0", now, DEFAULT_TTL));
    }

    #[test]
    fn empty_stack_has_no_lines() {
        let toasts = Toasts::default();
        assert!(toasts.lines().is_empty());
    }

    #[test]
    fn info_toast_replaces_terminal_and_format_controls() {
        let mut toasts = Toasts::default();
        toasts.info("ok\r\nforged\u{202e}".to_string(), Instant::now());
        let lines = toasts.lines();
        let Line::Segs(segs) = &lines[0] else {
            panic!("toast line should contain segments");
        };
        let text = segs
            .iter()
            .map(|part| part.text.as_str())
            .collect::<String>();

        for ch in ['\r', '\n', '\u{202e}'] {
            assert!(!text.contains(ch), "rendered toast contains {ch:?}");
        }
        assert!(text.contains("ok��forged�"));
    }

    /// All on-screen text, row by row, for substring assertions.
    fn surface_text(s: &mut Surface) -> String {
        s.screen_cells()
            .iter()
            .map(|row| row.iter().map(|c| c.str().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn render_draws_the_message_text_into_the_surface() {
        let t0 = base();
        let mut toasts = Toasts::default();
        toasts.success("Text copied to clipboard", t0);
        let mut surface = Surface::new(80, 24);
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        };
        toasts.render(&mut surface, screen);
        assert!(
            surface_text(&mut surface).contains("Text copied to clipboard"),
            "the toast message must be painted onto the surface"
        );
    }

    #[test]
    fn render_sizes_the_box_by_terminal_cells_not_chars() {
        // Seven double-width glyphs need fourteen cells; sizing by chars gave
        // a twelve-column box that clipped the last glyph.
        let mut toasts = Toasts::default();
        toasts.info("コピーしました", base());
        let mut surface = Surface::new(80, 24);
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        };
        toasts.render(&mut surface, screen);
        assert!(
            surface_text(&mut surface).contains('た'),
            "the final wide glyph must be painted"
        );
    }

    #[test]
    fn render_on_empty_stack_is_a_noop() {
        let toasts = Toasts::default();
        let mut surface = Surface::new(40, 12);
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 12,
        };
        toasts.render(&mut surface, screen);
        assert!(surface_text(&mut surface).trim().is_empty());
    }
}
