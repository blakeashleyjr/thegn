//! Scrollback: the draggable scrollbar, pixel-smooth wheel and trackpad
//! scrolling, and the jump-to-top/bottom actions.
//!
//! - **Whole rows** go to the emulator (`PaneTerm::scroll_by`); the **sub-row
//!   remainder** of a smooth delta stays in `Pane::scroll_frac` (in rows,
//!   positive = content shifted down, i.e. further back) and the view moves
//!   the pane's list by that many pixels. The remainder settles to the nearest
//!   row [`SETTLE`] after the last delta, from a timer that exists only while a
//!   remainder does, so a resting view is always row-aligned and crisp.
//! - **The bar** is drawn when the view is scrolled back (or being dragged)
//!   and spans the history: its thumb is the screen's share of
//!   `history + rows`, at the bottom for the live tail.

use std::time::Duration;

use thegn_gfx::Rect;
use thegn_gfx::pacing::Instant;
use thegn_ui_core::PaneId;

use super::App;
use crate::ui::tokens::size;

/// How long after the last smooth delta the sub-row remainder settles.
pub const SETTLE: Duration = Duration::from_millis(120);

/// A scrollbar: its track (the pane's right edge) and thumb.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bar {
    /// The full-height strip.
    pub track: Rect,
    /// The thumb.
    pub thumb: Rect,
}

/// The bar for a view of `rows` rows scrolled `offset` lines back into
/// `history` lines of scrollback, in the pane's `content` rect. `width` is the
/// strip's width, `min_thumb` the smallest thumb height. `None` without history.
pub fn bar_geometry(
    content: Rect,
    rows: usize,
    history: usize,
    offset: usize,
    width: f32,
    min_thumb: f32,
) -> Option<Bar> {
    if history == 0 || rows == 0 || content.h <= 0.0 || content.w <= width {
        return None;
    }
    let track = Rect::new(content.x + content.w - width, content.y, width, content.h);
    let total = (history + rows) as f32;
    let thumb_h = (track.h * rows as f32 / total)
        .max(min_thumb)
        .min(track.h)
        .round();
    // 1.0 at the live tail (bottom), 0.0 at the oldest line (top).
    let t = 1.0 - offset.min(history) as f32 / history as f32;
    let y = (track.y + t * (track.h - thumb_h)).round();
    Some(Bar {
        track,
        thumb: Rect::new(track.x, y, width, thumb_h),
    })
}

/// The scroll offset for a thumb whose top edge is at `y_top`.
pub fn offset_for(bar: &Bar, history: usize, y_top: f32) -> usize {
    let span = bar.track.h - bar.thumb.h;
    if span <= 0.0 {
        return 0;
    }
    let t = ((y_top - bar.track.y) / span).clamp(0.0, 1.0);
    ((1.0 - t) * history as f32).round() as usize
}

/// The rect the grid actually covers inside its pane's `content`: an observer
/// scaled to fit, or a grid smaller than its pane, leaves room around it.
pub fn grid_rect(content: Rect, cell: (f32, f32), rows: u16, cols: u16) -> Rect {
    Rect::new(
        content.x,
        content.y,
        (f32::from(cols) * cell.0).min(content.w),
        (f32::from(rows) * cell.1).min(content.h),
    )
}

pub(super) fn within(r: Rect, x: f32, y: f32) -> bool {
    x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h
}

impl App {
    /// The bar of pane `id` as the pointer sees it (a wider strip than the
    /// painted thumb), when it is showing.
    pub(super) fn bar_of(&self, id: PaneId, dragging: bool) -> Option<Bar> {
        let (content, cell, rows, cols) = self.grid_geometry(id)?;
        let p = self.panes.get(&id)?;
        if p.scrolled == 0 && !dragging {
            return None;
        }
        let meta = p.term.meta();
        let width = size::SCROLLBAR * self.scale * 2.0;
        let grid = grid_rect(content, cell, rows, cols);
        bar_geometry(
            grid,
            usize::from(rows),
            meta.history_len,
            meta.display_offset,
            width,
            size::MIN_HIT * self.scale,
        )
    }

    /// A press at `(x, y)` in pane `id`. `Some(grab)` when it landed on the
    /// bar (the thumb moves to the pointer, `grab` px below the thumb's top).
    pub(super) fn scrollbar_press(&mut self, id: PaneId, x: f32, y: f32) -> Option<f32> {
        let bar = self.bar_of(id, false)?;
        if !within(bar.track, x, y) {
            return None;
        }
        let grab = if within(bar.thumb, x, y) {
            y - bar.thumb.y
        } else {
            bar.thumb.h / 2.0
        };
        self.scrollbar_drag(id, y, grab);
        Some(grab)
    }

    /// Move the thumb so its grabbed point is at `y`.
    pub(super) fn scrollbar_drag(&mut self, id: PaneId, y: f32, grab: f32) {
        let Some(bar) = self.bar_of(id, true) else {
            return;
        };
        let Some(p) = self.panes.get(&id) else { return };
        let history = p.term.meta().history_len;
        let want = offset_for(&bar, history, y - grab);
        let have = p.term.display_offset();
        self.scroll_pane(id, want as i32 - have as i32);
    }

    /// Whether the scrollbar of pane `id` is being dragged (it then shows
    /// even at the live tail).
    pub fn scrollbar_dragging(&self, id: PaneId) -> bool {
        matches!(self.drag, Some(super::Drag::Scrollbar { pane, .. }) if pane == id)
    }

    /// Jump to the oldest line of the focused pane.
    pub(super) fn scroll_to_top(&mut self) {
        if let Some(id) = self.input_target_id() {
            self.scroll_pane(id, i32::MAX);
        }
    }

    /// Jump to the live tail of the focused pane.
    pub(super) fn scroll_to_bottom(&mut self) {
        let Some(id) = self.input_target_id() else {
            return;
        };
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.scroll_frac = 0.0;
        p.wheel_accum = 0.0;
        if p.scrolled == 0 {
            return;
        }
        p.term.scroll_reset();
        p.scrolled = 0;
        self.damage.panes.insert(id);
        self.damage.chrome = true;
        self.urgent = true;
    }

    /// A smooth wheel/trackpad delta that scrolls the local history: whole
    /// rows scroll now, the remainder shows as a sub-row offset until it
    /// settles.
    pub(super) fn scroll_smooth(&mut self, id: PaneId, whole_rows: i32) {
        if whole_rows != 0 {
            self.scroll_pane(id, whole_rows);
        }
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let history = p.term.meta().history_len;
        let frac = p.wheel_accum;
        // At either end there is nowhere for a remainder to go.
        let room = (frac > 0.0 && p.scrolled < history) || (frac < 0.0 && p.scrolled > 0);
        if !room {
            p.wheel_accum = 0.0;
        }
        let new = p.wheel_accum;
        if new != p.scroll_frac {
            p.scroll_frac = new;
            self.damage.panes.insert(id);
            self.urgent = true;
        }
        if new != 0.0 {
            self.settle_due = Some(self.now + SETTLE);
        }
    }

    /// When the sub-row remainder settles, while one exists.
    pub(super) fn settle_deadline(&self) -> Option<Instant> {
        self.settle_due
    }

    /// Settle every pane's remainder to the nearest row.
    pub(super) fn settle_scroll(&mut self, now: Instant) {
        if self.settle_due.is_none_or(|d| d > now) {
            return;
        }
        self.settle_due = None;
        let ids: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| p.scroll_frac != 0.0)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let Some(p) = self.panes.get_mut(&id) else {
                continue;
            };
            let step = if p.scroll_frac.abs() >= 0.5 {
                p.scroll_frac.signum() as i32
            } else {
                0
            };
            p.scroll_frac = 0.0;
            p.wheel_accum = 0.0;
            self.damage.panes.insert(id);
            self.urgent = true;
            if step != 0 {
                self.scroll_pane(id, step);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTENT: Rect = Rect::new(100.0, 50.0, 800.0, 400.0);

    #[test]
    fn the_thumb_is_the_screens_share_and_rides_the_history() {
        // 20 rows in view, 180 lines of history: a tenth of the track.
        let live = bar_geometry(CONTENT, 20, 180, 0, 8.0, 10.0).unwrap();
        assert_eq!(live.track, Rect::new(892.0, 50.0, 8.0, 400.0));
        assert_eq!(live.thumb.h, 40.0);
        assert_eq!(live.thumb.y, 410.0, "the live tail is the bottom");
        let top = bar_geometry(CONTENT, 20, 180, 180, 8.0, 10.0).unwrap();
        assert_eq!(top.thumb.y, 50.0, "the oldest line is the top");
        let mid = bar_geometry(CONTENT, 20, 180, 90, 8.0, 10.0).unwrap();
        assert_eq!(mid.thumb.y, 230.0);
        // Never smaller than the minimum, never without history or room.
        assert_eq!(
            bar_geometry(CONTENT, 20, 100_000, 0, 8.0, 24.0)
                .unwrap()
                .thumb
                .h,
            24.0
        );
        assert!(bar_geometry(CONTENT, 20, 0, 0, 8.0, 10.0).is_none());
        assert!(bar_geometry(Rect::new(0.0, 0.0, 6.0, 100.0), 20, 5, 0, 8.0, 10.0).is_none());
        // An offset past the history is clamped, not off the track.
        assert_eq!(
            bar_geometry(CONTENT, 20, 180, 999, 8.0, 10.0)
                .unwrap()
                .thumb
                .y,
            50.0
        );
    }

    #[test]
    fn the_grid_rect_hugs_a_grid_smaller_than_its_pane() {
        let r = grid_rect(CONTENT, (10.0, 20.0), 10, 40);
        assert_eq!(r, Rect::new(100.0, 50.0, 400.0, 200.0));
        let full = grid_rect(CONTENT, (10.0, 20.0), 100, 200);
        assert_eq!(full, CONTENT, "never larger than the pane");
    }

    #[test]
    fn dragging_the_thumb_maps_back_to_an_offset_and_round_trips() {
        let bar = bar_geometry(CONTENT, 20, 180, 0, 8.0, 10.0).unwrap();
        assert_eq!(offset_for(&bar, 180, 410.0), 0);
        assert_eq!(offset_for(&bar, 180, 50.0), 180);
        assert_eq!(offset_for(&bar, 180, -999.0), 180, "past the top");
        assert_eq!(offset_for(&bar, 180, 9999.0), 0, "past the bottom");
        for offset in [0, 1, 37, 90, 179, 180] {
            let b = bar_geometry(CONTENT, 20, 180, offset, 8.0, 10.0).unwrap();
            let back = offset_for(&b, 180, b.thumb.y) as i64;
            assert!((back - offset as i64).abs() <= 1, "{offset} -> {back}");
        }
    }
}
