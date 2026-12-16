//! Calendar popup geometry — **pure**, and the single source of truth.
//!
//! `render` draws into the rects this produces and `hit` tests against the same
//! rects, so the painted cells and the clickable cells cannot drift apart. That
//! is a stronger guarantee than the masthead's (where a layout function and a
//! span function each compute the same thing separately).

use crate::compositor::Rect;
use chrono::NaiveDate;

/// How tightly the day grid is packed, chosen by available width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GridMetrics {
    /// Cells per day cell, including its marker column.
    pub cell_w: usize,
    /// Cells between day columns.
    pub gap: usize,
    /// Width of the configured-start week-number gutter (0 when hidden).
    pub gutter: usize,
}

impl GridMetrics {
    /// Total width of the grid this describes.
    pub fn width(&self) -> usize {
        self.gutter + 7 * self.cell_w + 6 * self.gap
    }
}

/// The narrowest content width a month view is worth drawing at.
///
/// The tightest grid is only 21 cells, but the header above it —
/// `⟨h⟩ September 2026 ⟨l⟩` — needs more than that, and a popup whose title row
/// is truncated to `h… today ·` is worse than no grid at all. Below this the
/// caller falls back to the plain date/time readout.
pub(crate) const MIN_GRID_COLS: usize = 28;

/// The width at which the right-aligned `today · …` chip stops fitting
/// alongside the month title, and is dropped rather than colliding with it.
///
/// Sized against the widest header the grid produces —
/// `⟨h⟩ September 2026 ⟨l⟩` (23 cells) plus `today · Sat 22 Aug` (19) — and
/// deliberately BELOW the popup's own preferred width, or the chip could never
/// appear at any terminal size.
pub(crate) const TODAY_CHIP_MIN_COLS: usize = 42;

/// The header's right-hand label is painted only when the complete left
/// navigation group and its separator fit beside it. The renderer and hit
/// tester both use this result, so a hidden chip has no clickable rectangle.
pub(crate) fn header_chip_width(
    width: usize,
    title_width: usize,
    chip_width: usize,
    is_status: bool,
) -> usize {
    let left_width = title_width.saturating_add(8);
    let min_width = if is_status {
        left_width.saturating_add(chip_width).saturating_add(1)
    } else {
        left_width
            .saturating_add(chip_width)
            .saturating_add(1)
            .max(TODAY_CHIP_MIN_COLS)
    };
    if chip_width > 0 && width >= min_width {
        chip_width
    } else {
        0
    }
}

/// The widest grid that fits in `w`, in decreasing order of comfort.
///
/// Returns `None` below the tightest option — the caller falls back to a plain
/// date/time key-value popup rather than drawing a broken grid.
pub(crate) fn metrics(w: usize, week_numbers: bool) -> Option<GridMetrics> {
    if w < MIN_GRID_COLS {
        return None;
    }
    let gutter = if week_numbers { 4 } else { 0 };
    let candidates = [
        GridMetrics {
            cell_w: 4,
            gap: 1,
            gutter,
        },
        // Dropping the gutter before tightening the cells keeps two-digit days
        // comfortably spaced; the week numbers are the softer information.
        GridMetrics {
            cell_w: 4,
            gap: 1,
            gutter: 0,
        },
        GridMetrics {
            cell_w: 3,
            gap: 1,
            gutter: 0,
        },
        GridMetrics {
            cell_w: 3,
            gap: 0,
            gutter: 0,
        },
    ];
    candidates.into_iter().find(|m| m.width() <= w)
}

/// What a click inside the popup landed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CalHit {
    PrevMonth,
    NextMonth,
    Today,
    Day(NaiveDate),
    AgendaRow(usize),
}

/// The resolved rects of one month-grid block.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GridLayout {
    pub metrics: GridMetrics,
    /// The `⟨h⟩` keycap.
    pub prev: Rect,
    /// The `⟨l⟩` keycap.
    pub next: Rect,
    /// The right-aligned `today · …` chip.
    pub today: Rect,
    /// Every day cell, row-major, paired with its date.
    pub days: Vec<(NaiveDate, Rect)>,
}

/// Rows the header occupies above the first week row: title, blank, weekday
/// names.
pub(crate) const GRID_HEADER_ROWS: usize = 3;

/// Lay out a month-grid block whose top-left content cell is `(x, y0)`.
///
/// `y0` is signed because a scrolled popup can place a block above the box; the
/// rects come back in absolute screen coordinates and callers clip.
pub(crate) fn grid_layout(
    x: usize,
    y0: i64,
    w: usize,
    weeks: &[[NaiveDate; 7]],
    week_numbers: bool,
    title_w: usize,
    today_w: usize,
) -> Option<GridLayout> {
    let m = metrics(w, week_numbers)?;
    let row = |dy: i64, cx: usize, cw: usize| Rect {
        x: cx,
        // A block scrolled above the viewport has no valid row; the caller
        // clips, so clamp rather than wrapping into an enormous usize.
        y: dy.max(0) as usize,
        cols: cw,
        rows: 1,
    };
    // Header: `⟨h⟩ <Month Year> ⟨l⟩` on the left, `today · …` right-aligned.
    let prev_w = 3;
    let next_w = 3;
    let prev = row(y0, x, prev_w);
    let next = row(y0, x + prev_w + 1 + title_w + 1, next_w);
    let today = row(y0, x + w.saturating_sub(today_w), today_w);

    let mut days = Vec::with_capacity(weeks.len() * 7);
    for (r, week) in weeks.iter().enumerate() {
        let wy = y0 + (GRID_HEADER_ROWS + r) as i64;
        for (c, date) in week.iter().enumerate() {
            let cx = x + m.gutter + c * (m.cell_w + m.gap);
            days.push((*date, row(wy, cx, m.cell_w)));
        }
    }
    Some(GridLayout {
        metrics: m,
        prev,
        next,
        today,
        days,
    })
}

/// Whether `(px, py)` is inside `r`, and `r` is inside the clip.
pub(crate) fn hit_rect(clip: Rect, r: Rect, px: usize, py: usize) -> bool {
    // Reject rows scrolled outside the box first, so a day cell that isn't
    // actually painted is never clickable.
    if py < clip.y || py >= clip.y + clip.rows {
        return false;
    }
    px >= r.x && px < r.x + r.cols && py >= r.y && py < r.y + r.rows
}

/// Resolve a click against a laid-out grid.
pub(crate) fn hit_grid(
    clip: Rect,
    g: &GridLayout,
    px: usize,
    py: usize,
    status_w: usize,
) -> Option<CalHit> {
    // Status text occupies the chip slot visually but is not a control. It can
    // overlap the next-month keycap in a narrow grid, so exclude those painted
    // cells before considering any navigation target.
    if status_w > 0 {
        let status = Rect {
            x: clip.x + clip.cols.saturating_sub(status_w),
            y: g.prev.y,
            cols: status_w,
            rows: 1,
        };
        if hit_rect(clip, status, px, py) {
            return None;
        }
    }
    if hit_rect(clip, g.prev, px, py) {
        return Some(CalHit::PrevMonth);
    }
    if hit_rect(clip, g.next, px, py) {
        return Some(CalHit::NextMonth);
    }
    if hit_rect(clip, g.today, px, py) {
        return Some(CalHit::Today);
    }
    g.days
        .iter()
        .find(|(_, r)| hit_rect(clip, *r, px, py))
        .map(|(d, _)| CalHit::Day(*d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_today_chip_threshold_is_actually_reachable() {
        // The popup asks for a fixed preferred width; a chip threshold above it
        // would silently hide the chip at every terminal size. This pins the
        // relationship rather than the two constants drifting apart.
        let roomy = GridMetrics {
            cell_w: 4,
            gap: 1,
            gutter: 0,
        }
        .width();
        // `preferred_cols` floors at 44; the chip must fit inside that. Both
        // operands are consts, so pin these two in a `const` block — they hold
        // at compile time, and a runtime `assert!` over constants is a lint.
        const {
            assert!(
                TODAY_CHIP_MIN_COLS <= 44,
                "the chip could never appear: its threshold exceeds the 44-col floor"
            )
        };
        assert!(
            TODAY_CHIP_MIN_COLS > roomy.min(MIN_GRID_COLS),
            "the chip should be dropped before the grid is"
        );
        const { assert!(MIN_GRID_COLS < TODAY_CHIP_MIN_COLS) };
    }

    #[test]
    fn header_chip_never_overlaps_the_navigation_target() {
        // The pseudo-localized September title and today chip expand beyond
        // the left/right split available at the historical 42-column cutoff.
        assert_eq!(header_chip_width(42, 25, 20, false), 0);
        assert_eq!(header_chip_width(41, 16, 19, false), 0);
        assert_eq!(header_chip_width(60, 25, 20, false), 20);
        // Status remains visible below the today threshold when it fits.
        assert_eq!(header_chip_width(30, 16, 10, true), 0);
        assert_eq!(header_chip_width(36, 16, 10, true), 10);
    }

    #[test]
    fn header_render_widths_and_hit_rects_share_the_same_geometry() {
        let week = [NaiveDate::from_ymd_opt(2026, 9, 7).unwrap(); 7];
        let title_width = 17;
        let chip_width = 20;
        for (width, expected_chip) in [(36, 0), (42, 0), (60, 20)] {
            let fitted_chip = header_chip_width(width, title_width, chip_width, false);
            assert_eq!(fitted_chip, expected_chip, "width {width}");
            let layout = grid_layout(
                4,
                2,
                width,
                &[week],
                false,
                title_width,
                fitted_chip,
            )
            .unwrap();
            let clip = Rect {
                x: 4,
                y: 2,
                cols: width,
                rows: 10,
            };
            assert_eq!(
                hit_grid(clip, &layout, layout.next.x + 1, 2),
                Some(CalHit::NextMonth),
                "next-month hit at width {width}"
            );
            if expected_chip > 0 {
                assert_eq!(
                    hit_grid(clip, &layout, layout.today.x, 2),
                    Some(CalHit::Today),
                    "today hit at width {width}"
                );
            }
        }
    }

    #[test]
    fn densities_step_down_and_then_give_up() {
        // Below the header-aware minimum there is no grid at all.
        assert!(metrics(MIN_GRID_COLS - 1, false).is_none());
        assert!(metrics(0, false).is_none());
        // Widths step through the four densities, widest first.
        let roomy = metrics(64, true).unwrap();
        assert_eq!((roomy.cell_w, roomy.gap, roomy.gutter), (4, 1, 4));
        // No room for the gutter: it goes before the cells tighten.
        let no_gutter = metrics(36, true).unwrap();
        assert_eq!((no_gutter.cell_w, no_gutter.gutter), (4, 0));
        let tight = metrics(30, false).unwrap();
        assert_eq!((tight.cell_w, tight.gap), (3, 1));
        let cramped = metrics(MIN_GRID_COLS, false).unwrap();
        assert!(cramped.width() <= MIN_GRID_COLS);
        // Every density is seven columns wide and fits what it was given.
        for w in MIN_GRID_COLS..80 {
            let m = metrics(w, false).unwrap();
            assert!(m.width() <= w, "density overflows at {w}");
        }
    }
}
