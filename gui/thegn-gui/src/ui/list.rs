//! A virtual list: only the rows near the viewport are built.
//!
//! Row heights are known up front (they come from the row kind, not from
//! shaping), so the list keeps prefix offsets and answers "which rows are
//! visible at this scroll" with a binary search. Scrolling moves the list's
//! **transform**, not its instances: the built [`window`](VirtualList::window)
//! is *sticky* — it only moves when the visible rows leave it — so a smooth
//! pixel scroll within the overscan rebuilds nothing and uploads nothing.

use std::ops::Range;

/// Prefix-sum row geometry plus the sticky built window.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VirtualList {
    /// `offsets[i]` is the top of row `i`; the last entry is the content height.
    offsets: Vec<f32>,
    built: Option<Range<usize>>,
}

impl VirtualList {
    /// An empty list.
    pub fn new() -> Self {
        Self {
            offsets: vec![0.0],
            built: None,
        }
    }

    /// Replace the rows (their heights, top to bottom). Resets the window.
    pub fn set_heights(&mut self, heights: impl IntoIterator<Item = f32>) {
        self.offsets.clear();
        self.offsets.push(0.0);
        let mut y = 0.0;
        for h in heights {
            y += h.max(0.0);
            self.offsets.push(y);
        }
        self.built = None;
    }

    /// Rows.
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// No rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total content height.
    pub fn content_height(&self) -> f32 {
        self.offsets.last().copied().unwrap_or(0.0)
    }

    /// Top of row `i` (content space).
    pub fn top(&self, i: usize) -> f32 {
        self.offsets
            .get(i)
            .copied()
            .unwrap_or_else(|| self.content_height())
    }

    /// Height of row `i`.
    pub fn height(&self, i: usize) -> f32 {
        self.top(i + 1) - self.top(i)
    }

    /// Cached row heights, in model order.
    pub fn heights(&self) -> impl Iterator<Item = f32> + '_ {
        self.offsets.windows(2).map(|pair| pair[1] - pair[0])
    }

    /// The largest scroll offset for a viewport of `viewport_h`.
    pub fn max_scroll(&self, viewport_h: f32) -> f32 {
        (self.content_height() - viewport_h).max(0.0)
    }

    /// `scroll` clamped into range.
    pub fn clamp_scroll(&self, scroll: f32, viewport_h: f32) -> f32 {
        scroll.clamp(0.0, self.max_scroll(viewport_h))
    }

    /// The row containing content-space `y`, if any.
    pub fn row_at(&self, y: f32) -> Option<usize> {
        if y < 0.0 || y >= self.content_height() {
            return None;
        }
        Some(self.offsets.partition_point(|o| *o <= y).saturating_sub(1))
    }

    /// The rows intersecting `[scroll, scroll + viewport_h)`.
    pub fn visible(&self, scroll: f32, viewport_h: f32) -> Range<usize> {
        if self.is_empty() || viewport_h <= 0.0 {
            return 0..0;
        }
        let first = self
            .offsets
            .partition_point(|o| *o <= scroll)
            .saturating_sub(1)
            .min(self.len());
        let end = self
            .offsets
            .partition_point(|o| *o < scroll + viewport_h)
            .min(self.len());
        first..end.max(first)
    }

    /// The rows to have built for this scroll. Sticky: while the visible rows
    /// stay inside the previously built window it is returned unchanged
    /// (nothing to rebuild); otherwise a new window of the visible rows plus
    /// `overscan_px` either side is chosen.
    pub fn window(&mut self, scroll: f32, viewport_h: f32, overscan_px: f32) -> Range<usize> {
        let vis = self.visible(scroll, viewport_h);
        if let Some(b) = &self.built
            && b.end <= self.len()
            && vis.start >= b.start
            && vis.end <= b.end
        {
            return b.clone();
        }
        let lo = self
            .visible(
                (scroll - overscan_px).max(0.0),
                viewport_h + 2.0 * overscan_px,
            )
            .start
            .min(vis.start);
        let hi = self
            .visible(
                (scroll - overscan_px).max(0.0),
                viewport_h + 2.0 * overscan_px,
            )
            .end
            .max(vis.end);
        let w = lo..hi;
        self.built = Some(w.clone());
        w
    }

    /// The currently built window.
    pub fn built(&self) -> Option<Range<usize>> {
        self.built.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(n: usize, h: f32) -> VirtualList {
        let mut l = VirtualList::new();
        l.set_heights(std::iter::repeat_n(h, n));
        l
    }

    #[test]
    fn offsets_heights_and_row_lookup() {
        let mut l = VirtualList::new();
        l.set_heights([30.0, 28.0, 26.0]);
        assert_eq!((l.len(), l.content_height()), (3, 84.0));
        assert_eq!(
            (l.top(0), l.top(1), l.top(2), l.top(3)),
            (0.0, 30.0, 58.0, 84.0)
        );
        assert_eq!((l.height(1), l.height(9)), (28.0, 0.0));
        assert_eq!(l.row_at(0.0), Some(0));
        assert_eq!(l.row_at(29.9), Some(0));
        assert_eq!(l.row_at(30.0), Some(1));
        assert_eq!(l.row_at(83.9), Some(2));
        assert_eq!(l.row_at(84.0), None);
        assert_eq!(l.row_at(-1.0), None);
    }

    #[test]
    fn the_visible_range_is_exactly_the_rows_that_intersect() {
        let l = list(100, 10.0);
        assert_eq!(l.visible(0.0, 35.0), 0..4, "rows 0..=3 touch [0,35)");
        assert_eq!(l.visible(5.0, 10.0), 0..2, "a half-scrolled row counts");
        assert_eq!(l.visible(10.0, 10.0), 1..2, "exactly one row");
        assert_eq!(l.visible(995.0, 100.0), 99..100);
        assert_eq!(l.visible(0.0, 0.0), 0..0);
        assert_eq!(VirtualList::new().visible(0.0, 100.0), 0..0);
    }

    #[test]
    fn scroll_is_clamped_to_the_content() {
        let l = list(10, 10.0);
        assert_eq!(l.max_scroll(30.0), 70.0);
        assert_eq!(l.clamp_scroll(-5.0, 30.0), 0.0);
        assert_eq!(l.clamp_scroll(500.0, 30.0), 70.0);
        assert_eq!(l.clamp_scroll(12.0, 30.0), 12.0);
        assert_eq!(
            l.max_scroll(500.0),
            0.0,
            "content shorter than the viewport does not scroll"
        );
    }

    #[test]
    fn a_scroll_inside_the_overscan_builds_nothing_new() {
        let mut l = list(1000, 10.0);
        let w0 = l.window(0.0, 100.0, 200.0);
        assert!(w0.end >= 30 && w0.start == 0, "{w0:?}");
        // Every pixel scroll within the overscan returns the same window:
        // zero rebuilds, the list just translates.
        for scroll in 0..=200 {
            assert_eq!(l.window(scroll as f32, 100.0, 200.0), w0, "scroll {scroll}");
        }
        // Past it, a new window is built around the new position.
        let w1 = l.window(600.0, 100.0, 200.0);
        assert_ne!(w1, w0);
        assert!(w1.start <= 60 && w1.end >= 70, "{w1:?}");
        assert!(
            w1.len() < 100,
            "bounded by the viewport plus overscan, not the content: {}",
            w1.len()
        );
    }

    #[test]
    fn only_visible_rows_are_built_for_a_huge_list() {
        let mut l = list(100_000, 28.0);
        let w = l.window(1_000_000.0, 900.0, 300.0);
        assert!(w.len() < 80, "{}", w.len());
        assert!(w.contains(&l.row_at(1_000_100.0).unwrap()));
    }

    #[test]
    fn a_long_mixed_height_window_keeps_cached_row_geometry() {
        let heights: Vec<_> = (0..100_000)
            .map(|i| match i % 3 {
                0 => 24.0,
                1 => 31.0,
                _ => 37.0,
            })
            .collect();
        let mut l = VirtualList::new();
        l.set_heights(heights.iter().copied());

        let target = 65_432;
        let target_top: f32 = heights[..target].iter().sum();
        let w = l.window(target_top + 15.0, 180.0, 60.0);
        let cached_geometry = l.offsets.as_ptr();

        assert!(w.len() < 20, "window should stay bounded: {w:?}");
        assert!(w.contains(&target));
        for step in 0..100 {
            l.window(target_top + step as f32, 180.0, 60.0);
            assert_eq!(
                l.offsets.as_ptr(),
                cached_geometry,
                "scroll {step} rebuilt geometry"
            );
        }
        for i in w.clone() {
            let expected_top: f32 = heights[..i].iter().sum();
            assert_eq!(l.top(i), expected_top, "row {i}");
            assert_eq!(l.height(i), heights[i], "row {i}");
        }
        assert_eq!(l.content_height(), heights.iter().sum::<f32>());
    }

    #[test]
    fn changing_the_rows_resets_the_window() {
        let mut l = list(50, 10.0);
        let w = l.window(0.0, 100.0, 0.0);
        assert_eq!(w, 0..10);
        l.set_heights([10.0, 10.0]);
        assert_eq!(l.built(), None);
        assert_eq!(l.window(0.0, 100.0, 0.0), 0..2);
    }
}
