//! Types for selecting and searching terminal text.
//!
//! Selection and search anchor in **absolute** coordinates ([`AbsPoint`]):
//! line `0` is the top of the live screen and lines above it, in scrollback,
//! are negative. Absolute points stay on the same text while the view
//! scrolls, which is what a drag that autoscrolls needs. Helpers convert to
//! and from viewport rows for painting.

use std::ops::RangeInclusive;

/// A cell in absolute grid coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AbsPoint {
    /// `0` = top of the live screen, negative = scrollback.
    pub line: i32,
    pub col: u16,
}

impl AbsPoint {
    pub const fn new(line: i32, col: u16) -> Self {
        AbsPoint { line, col }
    }

    /// The point under viewport `(row, col)` when the view is scrolled
    /// `display_offset` rows into history.
    pub const fn from_viewport(row: i32, col: u16, display_offset: usize) -> Self {
        AbsPoint {
            line: row - display_offset as i32,
            col,
        }
    }

    /// The viewport row this point is drawn on, or `None` when it is outside
    /// a `rows`-high view scrolled `display_offset` rows into history.
    pub fn viewport_row(self, display_offset: usize, rows: usize) -> Option<u16> {
        let row = self.line + display_offset as i32;
        (0..rows as i32).contains(&row).then_some(row as u16)
    }
}

/// How a selection grows as it is updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SelectionKind {
    /// Cell to cell, following the text flow.
    Simple,
    /// Expands to word boundaries (the emulator's semantic escape characters).
    Semantic,
    /// Whole logical lines (soft-wrapped rows count as one).
    Lines,
    /// A rectangle.
    Block,
}

/// Which half of a cell a pointer was over. A simple selection includes the
/// cell under its start only when that half is on the selection's inner side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CellSide {
    Left,
    Right,
}

/// The selected region, ordered (`start <= end`), both ends inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionRange {
    pub start: AbsPoint,
    pub end: AbsPoint,
    /// Rectangular: `start.col..=end.col` on every line.
    pub block: bool,
}

impl SelectionRange {
    /// Whether the cell at `p` is selected.
    pub fn contains(&self, p: AbsPoint) -> bool {
        self.cols_on_line(p.line, u16::MAX)
            .is_some_and(|c| c.contains(&p.col))
    }

    /// The selected columns on absolute `line` of a `cols`-wide grid, or
    /// `None` when the line is outside the selection. This is the rectangle a
    /// renderer fills for the row.
    pub fn cols_on_line(&self, line: i32, cols: u16) -> Option<RangeInclusive<u16>> {
        if line < self.start.line || line > self.end.line {
            return None;
        }
        let last = cols.saturating_sub(1);
        let (left, right) = if self.block {
            (self.start.col, self.end.col)
        } else {
            (
                if line == self.start.line {
                    self.start.col
                } else {
                    0
                },
                if line == self.end.line {
                    self.end.col
                } else {
                    last
                },
            )
        };
        (left <= right).then_some(left..=right.min(last))
    }
}

/// Which way to look for the next match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchDirection {
    /// Towards the live tail (down).
    Forward,
    /// Towards the oldest scrollback (up).
    Backward,
}

/// One regex match, both ends inclusive, in absolute coordinates. A match
/// that soft-wraps spans lines: paint it per row with
/// [`SearchMatch::cols_on_line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub start: AbsPoint,
    pub end: AbsPoint,
}

impl SearchMatch {
    /// The matched columns on absolute `line` of a `cols`-wide grid.
    pub fn cols_on_line(&self, line: i32, cols: u16) -> Option<RangeInclusive<u16>> {
        SelectionRange {
            start: self.start,
            end: self.end,
            block: false,
        }
        .cols_on_line(line, cols)
    }
}

/// The search pattern did not compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchError(pub String);

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid search pattern: {}", self.0)
    }
}

impl std::error::Error for SearchError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_conversion_round_trips() {
        let p = AbsPoint::from_viewport(2, 5, 10);
        assert_eq!(p, AbsPoint::new(-8, 5));
        assert_eq!(p.viewport_row(10, 24), Some(2));
        assert_eq!(p.viewport_row(0, 24), None, "scrolled off the live view");
        assert_eq!(AbsPoint::new(23, 0).viewport_row(0, 24), Some(23));
        assert_eq!(AbsPoint::new(24, 0).viewport_row(0, 24), None);
    }

    #[test]
    fn cols_on_line_for_stream_and_block_ranges() {
        let r = SelectionRange {
            start: AbsPoint::new(1, 4),
            end: AbsPoint::new(3, 2),
            block: false,
        };
        assert_eq!(r.cols_on_line(0, 10), None);
        assert_eq!(r.cols_on_line(1, 10), Some(4..=9));
        assert_eq!(r.cols_on_line(2, 10), Some(0..=9));
        assert_eq!(r.cols_on_line(3, 10), Some(0..=2));
        assert!(r.contains(AbsPoint::new(2, 9)) && !r.contains(AbsPoint::new(1, 3)));
        let b = SelectionRange { block: true, ..r };
        // A block whose start column is right of its end column is empty.
        assert_eq!(b.cols_on_line(2, 10), None);
        let b = SelectionRange {
            start: AbsPoint::new(1, 2),
            end: AbsPoint::new(3, 5),
            block: true,
        };
        assert_eq!(b.cols_on_line(2, 10), Some(2..=5));
    }
}
