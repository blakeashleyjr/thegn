//! The full-fidelity snapshot a GPU renderer paints from.
//!
//! [`SnapCell`](crate::emulator::SnapCell) is the TUI's lossy view (four
//! booleans and a glyph). [`RichCell`] keeps everything the grid stores that a
//! renderer can draw: all SGR attributes, the underline kind and colour, wide
//! and spacer cells, hyperlinks and combining marks. It stays `Copy` and small
//! (24 bytes); the two rarely-present things that do not fit — combining marks
//! and link targets — live in side tables on the [`RichSnapshot`], indexed by
//! the cell, so a plain-text cell costs nothing extra.

use crate::emulator::CellColor;
use crate::modes::CursorStyle;
use alacritty_terminal::term::cell::Hyperlink;

/// Underline styles SGR 4 and its `4:n` sub-parameters select (`4:2` double;
/// note that plain SGR 21 is cancel-bold in this parser, not a double underline).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum UnderlineKind {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Per-cell attributes: a bitset plus the underline kind packed beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct CellFlags(u16);

impl CellFlags {
    pub const BOLD: CellFlags = CellFlags(1 << 0);
    pub const DIM: CellFlags = CellFlags(1 << 1);
    pub const ITALIC: CellFlags = CellFlags(1 << 2);
    pub const INVERSE: CellFlags = CellFlags(1 << 3);
    /// SGR 8: draw the cell blank (the glyph is still in the grid).
    pub const HIDDEN: CellFlags = CellFlags(1 << 4);
    pub const STRIKEOUT: CellFlags = CellFlags(1 << 5);
    /// The glyph is double width; the next cell is its [`Self::WIDE_SPACER`].
    pub const WIDE: CellFlags = CellFlags(1 << 6);
    /// Right half of a wide glyph: draw nothing, the wide cell covers it.
    pub const WIDE_SPACER: CellFlags = CellFlags(1 << 7);
    /// Blank cell at the end of a row where a wide glyph did not fit and
    /// wrapped to the next row.
    pub const LEADING_WIDE_SPACER: CellFlags = CellFlags(1 << 8);
    /// The row soft-wraps into the next one (set on its last cell).
    pub const WRAPLINE: CellFlags = CellFlags(1 << 9);
    /// The cell has combining marks: see [`RichSnapshot::marks`].
    pub const HAS_MARKS: CellFlags = CellFlags(1 << 10);

    /// Underline kind lives in bits 12..15, as `UnderlineKind as u16`.
    const UNDERLINE_SHIFT: u16 = 12;
    const UNDERLINE_MASK: u16 = 0b111 << Self::UNDERLINE_SHIFT;

    pub const fn empty() -> CellFlags {
        CellFlags(0)
    }

    /// Every flag of `other` is set. (Compare [`Self::underline`] for the kind.)
    pub const fn contains(self, other: CellFlags) -> bool {
        self.0 & other.0 == other.0
    }

    /// This set with `other` added.
    #[must_use]
    pub const fn with(self, other: CellFlags) -> CellFlags {
        CellFlags(self.0 | other.0)
    }

    /// This set with its underline kind replaced.
    #[must_use]
    pub const fn with_underline(self, kind: UnderlineKind) -> CellFlags {
        CellFlags((self.0 & !Self::UNDERLINE_MASK) | ((kind as u16) << Self::UNDERLINE_SHIFT))
    }

    /// The underline style, `UnderlineKind::None` when there is none.
    pub const fn underline(self) -> UnderlineKind {
        match (self.0 & Self::UNDERLINE_MASK) >> Self::UNDERLINE_SHIFT {
            1 => UnderlineKind::Single,
            2 => UnderlineKind::Double,
            3 => UnderlineKind::Curly,
            4 => UnderlineKind::Dotted,
            5 => UnderlineKind::Dashed,
            _ => UnderlineKind::None,
        }
    }

    /// Raw bits, for hashing or GPU upload.
    pub const fn bits(self) -> u16 {
        self.0
    }
}

/// A hyperlink handle valid for the [`RichSnapshot`] it came from. `0` is "no
/// link"; cells sharing a link (same OSC 8 id and URI) share a handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct LinkId(u32);

impl LinkId {
    pub const NONE: LinkId = LinkId(0);

    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

/// One cell, full fidelity. Colours are as the program set them: resolving
/// `Indexed` against a palette, applying `INVERSE` and `DIM`, and defaulting
/// `underline_color` to the foreground are the renderer's job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RichCell {
    pub ch: char,
    pub fg: CellColor,
    pub bg: CellColor,
    /// SGR 58 colour; `Default` means "use the foreground".
    pub underline_color: CellColor,
    pub flags: CellFlags,
    pub link: LinkId,
}

impl Default for RichCell {
    fn default() -> Self {
        RichCell {
            ch: ' ',
            fg: CellColor::Default,
            bg: CellColor::Default,
            underline_color: CellColor::Default,
            flags: CellFlags::empty(),
            link: LinkId::NONE,
        }
    }
}

/// Where a cell's combining marks sit in [`RichSnapshot::mark_chars`].
#[derive(Debug, Clone, Copy)]
struct MarkSpan {
    /// Flat cell index (`row * cols + col`); spans are pushed in this order.
    cell: u32,
    start: u32,
    len: u32,
}

/// A reusable full-fidelity snapshot of the displayed grid, filled by
/// [`PaneEmulator::rich_snapshot_into`](crate::emulator::PaneEmulator::rich_snapshot_into).
///
/// Refilling reuses every buffer, so steady-state use allocates nothing (a
/// grid that grew, or a cell carrying marks or a link for the first time, may
/// grow a buffer once).
#[derive(Debug, Default)]
pub struct RichSnapshot {
    pub rows: usize,
    pub cols: usize,
    /// Row-major, `rows * cols`.
    pub cells: Vec<RichCell>,
    /// How many rows the view is scrolled into history (`0` = live tail).
    pub display_offset: usize,
    /// Lines of scrollback above the screen at snapshot time.
    pub history_len: usize,
    /// Cursor viewport position `(row, col)`. Meaningful only when
    /// `display_offset == 0`; a scrolled view shows no cursor.
    pub cursor: (u16, u16),
    pub cursor_style: CursorStyle,
    /// DECTCEM.
    pub cursor_visible: bool,
    marks: Vec<MarkSpan>,
    mark_chars: Vec<char>,
    links: Vec<Hyperlink>,
}

impl RichSnapshot {
    /// The cell at `(row, col)`, or `None` outside the snapshot.
    #[inline]
    pub fn get(&self, row: usize, col: usize) -> Option<RichCell> {
        (row < self.rows && col < self.cols).then(|| self.cells[row * self.cols + col])
    }

    /// One row of cells, or an empty slice outside the snapshot.
    pub fn row(&self, row: usize) -> &[RichCell] {
        if row < self.rows {
            &self.cells[row * self.cols..(row + 1) * self.cols]
        } else {
            &[]
        }
    }

    /// The combining marks (zero-width characters) that follow the cell's
    /// base glyph, in order; empty unless the cell has `HAS_MARKS`.
    pub fn marks(&self, row: usize, col: usize) -> &[char] {
        if row >= self.rows || col >= self.cols {
            return &[];
        }
        let idx = (row * self.cols + col) as u32;
        match self.marks.binary_search_by_key(&idx, |m| m.cell) {
            Ok(i) => {
                let m = self.marks[i];
                &self.mark_chars[m.start as usize..(m.start + m.len) as usize]
            }
            Err(_) => &[],
        }
    }

    /// The URI a link handle from this snapshot points at.
    pub fn link_uri(&self, id: LinkId) -> Option<&str> {
        self.link(id).map(Hyperlink::uri)
    }

    /// The OSC 8 `id=` of a link (a synthetic unique one when the program gave
    /// none). Two cells highlight together on hover when their handles match.
    pub fn link_name(&self, id: LinkId) -> Option<&str> {
        self.link(id).map(Hyperlink::id)
    }

    /// The URI of the link under `(row, col)`, if any.
    pub fn link_at(&self, row: usize, col: usize) -> Option<&str> {
        self.link_uri(self.get(row, col)?.link)
    }

    /// Distinct links in this snapshot.
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    fn link(&self, id: LinkId) -> Option<&Hyperlink> {
        self.links.get((id.0 as usize).checked_sub(1)?)
    }

    /// Buffer capacities `[cells, marks, mark_chars, links]`, so a test can
    /// assert a refill allocated nothing.
    #[cfg(test)]
    pub(crate) fn capacities(&self) -> [usize; 4] {
        [
            self.cells.capacity(),
            self.marks.capacity(),
            self.mark_chars.capacity(),
            self.links.capacity(),
        ]
    }

    /// Reset for a new fill of `rows x cols`, keeping capacity.
    pub(crate) fn begin(&mut self, rows: usize, cols: usize) {
        self.rows = rows;
        self.cols = cols;
        self.cells.clear();
        self.cells.reserve(rows * cols);
        self.marks.clear();
        self.mark_chars.clear();
        self.links.clear();
    }

    /// Record combining marks for the cell about to be pushed.
    pub(crate) fn push_marks(&mut self, marks: &[char]) {
        let cell = self.cells.len() as u32;
        let start = self.mark_chars.len() as u32;
        self.mark_chars.extend_from_slice(marks);
        self.marks.push(MarkSpan {
            cell,
            start,
            len: marks.len() as u32,
        });
    }

    /// The handle for `link`, adding it on first sight. Same-URI/same-id links
    /// collapse; consecutive cells of one link hit the pointer fast path.
    pub(crate) fn intern_link(&mut self, link: Hyperlink) -> LinkId {
        if let Some(last) = self.links.last()
            && std::ptr::eq(last.uri().as_ptr(), link.uri().as_ptr())
        {
            return LinkId(self.links.len() as u32);
        }
        if let Some(i) = self.links.iter().position(|l| *l == link) {
            return LinkId(i as u32 + 1);
        }
        self.links.push(link);
        LinkId(self.links.len() as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underline_kind_round_trips_and_does_not_disturb_bits() {
        let f = CellFlags::BOLD.with(CellFlags::STRIKEOUT);
        for k in [
            UnderlineKind::None,
            UnderlineKind::Single,
            UnderlineKind::Double,
            UnderlineKind::Curly,
            UnderlineKind::Dotted,
            UnderlineKind::Dashed,
        ] {
            let g = f.with_underline(k);
            assert_eq!(g.underline(), k);
            assert!(g.contains(CellFlags::BOLD) && g.contains(CellFlags::STRIKEOUT));
            assert!(!g.contains(CellFlags::ITALIC));
        }
        // Replacing, not OR-ing.
        assert_eq!(
            f.with_underline(UnderlineKind::Curly)
                .with_underline(UnderlineKind::Single)
                .underline(),
            UnderlineKind::Single
        );
    }

    #[test]
    fn flag_bits_are_distinct() {
        let all = [
            CellFlags::BOLD,
            CellFlags::DIM,
            CellFlags::ITALIC,
            CellFlags::INVERSE,
            CellFlags::HIDDEN,
            CellFlags::STRIKEOUT,
            CellFlags::WIDE,
            CellFlags::WIDE_SPACER,
            CellFlags::LEADING_WIDE_SPACER,
            CellFlags::WRAPLINE,
            CellFlags::HAS_MARKS,
        ];
        let mut seen = 0u16;
        for f in all {
            assert_eq!(f.bits().count_ones(), 1);
            assert_eq!(seen & f.bits(), 0);
            seen |= f.bits();
        }
        assert_eq!(seen & CellFlags::UNDERLINE_MASK, 0);
    }

    #[test]
    fn rich_cell_stays_small() {
        assert!(std::mem::size_of::<RichCell>() <= 28);
    }
}
