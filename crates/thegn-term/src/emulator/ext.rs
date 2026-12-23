//! The `alacritty_terminal`-backed halves of the fidelity API
//! ([`PaneEmulator`]'s defaulted methods). Kept out of `emulator.rs` so that
//! file stays the seam; every item here is reached through the trait.

use super::*;
use crate::damage::DamagedLine;
use crate::rich::{CellFlags, LinkId, RichCell, UnderlineKind};
use alacritty_terminal::index::{Column, Direction, Line, Point};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermDamage;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::search::{Match, RegexIter};
use alacritty_terminal::vte::ansi::Color;

/// How far past the viewport a match may start and still be reported (alacritty
/// bounds its own highlight scan the same way, so a pathological buffer of
/// wrapped lines cannot make a frame O(history)).
const MAX_SEARCH_LINES: i32 = 100;

/// The sequence replayed before a snapshot: leave the alternate screen, reset
/// attributes, scroll region, origin and insert modes, and the modes the
/// snapshot encoder itself only ever *sets* (DECCKM, bracketed paste, DECTCEM),
/// then home the cursor. Modes the encoder does not carry — mouse, focus,
/// kitty flags — are deliberately left as the live stream set them.
const SNAPSHOT_PRELUDE: &[u8] =
    b"\x1b[?1049l\x1b[0m\x1b[r\x1b[?6l\x1b[4l\x1b[?1l\x1b[?2004l\x1b[?25h\x1b[H";

fn conv_color_rich(c: Color) -> CellColor {
    use alacritty_terminal::vte::ansi::NamedColor;
    match c {
        Color::Indexed(i) => CellColor::Indexed(i),
        Color::Spec(rgb) => CellColor::Rgb(rgb.r, rgb.g, rgb.b),
        Color::Named(n) => match n {
            NamedColor::Foreground
            | NamedColor::Background
            | NamedColor::Cursor
            | NamedColor::BrightForeground
            | NamedColor::DimForeground => CellColor::Default,
            // 0..=15 are the ANSI colours; `Dim*` are the same hues, dimmed
            // by the renderer (the cell's DIM flag), so they map to normal.
            n if (n as usize) < 16 => CellColor::Indexed(n as u8),
            n => CellColor::Indexed(n.to_bright() as u8),
        },
    }
}

fn rich_flags(f: Flags) -> CellFlags {
    let mut out = CellFlags::empty();
    for (src, dst) in [
        (Flags::BOLD, CellFlags::BOLD),
        (Flags::DIM, CellFlags::DIM),
        (Flags::ITALIC, CellFlags::ITALIC),
        (Flags::INVERSE, CellFlags::INVERSE),
        (Flags::HIDDEN, CellFlags::HIDDEN),
        (Flags::STRIKEOUT, CellFlags::STRIKEOUT),
        (Flags::WIDE_CHAR, CellFlags::WIDE),
        (Flags::WIDE_CHAR_SPACER, CellFlags::WIDE_SPACER),
        (
            Flags::LEADING_WIDE_CHAR_SPACER,
            CellFlags::LEADING_WIDE_SPACER,
        ),
        (Flags::WRAPLINE, CellFlags::WRAPLINE),
    ] {
        if f.contains(src) {
            out = out.with(dst);
        }
    }
    let kind = if f.contains(Flags::DOUBLE_UNDERLINE) {
        UnderlineKind::Double
    } else if f.contains(Flags::UNDERCURL) {
        UnderlineKind::Curly
    } else if f.contains(Flags::DOTTED_UNDERLINE) {
        UnderlineKind::Dotted
    } else if f.contains(Flags::DASHED_UNDERLINE) {
        UnderlineKind::Dashed
    } else if f.contains(Flags::UNDERLINE) {
        UnderlineKind::Single
    } else {
        UnderlineKind::None
    };
    out.with_underline(kind)
}

fn abs(p: Point) -> AbsPoint {
    AbsPoint::new(p.line.0, p.column.0 as u16)
}

fn conv_match(m: Match) -> SearchMatch {
    SearchMatch {
        start: abs(*m.start()),
        end: abs(*m.end()),
    }
}

/// `p` clamped into the grid (history included).
fn clamp_abs(term: &Term<EventProxy>, p: AbsPoint) -> Point {
    let line = p
        .line
        .clamp(term.topmost_line().0, term.bottommost_line().0);
    let col = (p.col as usize).min(term.last_column().0);
    Point::new(Line(line), Column(col))
}

/// The grid point under viewport `(row, col)`.
fn viewport_point(term: &Term<EventProxy>, row: i32, col: u16) -> Point {
    let col = (col as usize).min(term.last_column().0);
    Point::new(Line(row - term.grid().display_offset() as i32), Column(col))
}

impl From<SelectionKind> for SelectionType {
    fn from(k: SelectionKind) -> Self {
        match k {
            SelectionKind::Simple => SelectionType::Simple,
            SelectionKind::Semantic => SelectionType::Semantic,
            SelectionKind::Lines => SelectionType::Lines,
            SelectionKind::Block => SelectionType::Block,
        }
    }
}

fn direction(side: CellSide) -> Direction {
    match side {
        CellSide::Left => Direction::Left,
        CellSide::Right => Direction::Right,
    }
}

impl AlacrittyEmulator {
    /// One pass over the displayed grid into `out`. Per cell: no allocation
    /// unless the cell carries marks or a link the buffers have not yet grown
    /// for (`Cell::extra` is an `Option<Arc>`, `None` for plain text).
    pub(super) fn fill_rich(&self, term: &Term<EventProxy>, out: &mut RichSnapshot) {
        let grid = term.grid();
        let (rows, cols) = (term.screen_lines(), term.columns());
        let display_offset = grid.display_offset();
        // Same lock, same instant as the cells: see `snapshot_cursor`.
        let cursor = grid.cursor.point;
        self.snap_cursor.store(
            pack_cursor(cursor.line.0 as u16, cursor.column.0 as u16),
            Ordering::Relaxed,
        );
        out.begin(rows, cols);
        out.display_offset = display_offset;
        out.history_len = term.history_size();
        out.cursor = (cursor.line.0 as u16, cursor.column.0 as u16);
        out.cursor_style = conv_cursor_style(term.cursor_style());
        out.cursor_visible = term.mode().contains(TermMode::SHOW_CURSOR);
        for row in 0..rows {
            let line = &grid[Line(row as i32 - display_offset as i32)];
            for col in 0..cols {
                let cell: &Cell = &line[Column(col)];
                let mut rc = RichCell {
                    ch: cell.c,
                    fg: conv_color_rich(cell.fg),
                    bg: conv_color_rich(cell.bg),
                    underline_color: CellColor::Default,
                    flags: rich_flags(cell.flags),
                    link: LinkId::NONE,
                };
                if cell.extra.is_some() {
                    if let Some(c) = cell.underline_color() {
                        rc.underline_color = conv_color_rich(c);
                    }
                    if let Some(link) = cell.hyperlink() {
                        rc.link = out.intern_link(link);
                    }
                    if let Some(marks) = cell.zerowidth().filter(|m| !m.is_empty()) {
                        out.push_marks(marks);
                        rc.flags = rc.flags.with(CellFlags::HAS_MARKS);
                    }
                }
                out.cells.push(rc);
            }
        }
    }

    /// Read the term's damage into `out` and reset it. `forced` (an overlay
    /// change, see `overlay_dirty`) makes it `Full`. Always calls
    /// `Term::damage` so its cursor bookkeeping advances regardless.
    pub(super) fn read_damage(term: &mut Term<EventProxy>, forced: bool, out: &mut Damage) {
        let (rows, cols) = (term.screen_lines(), term.columns());
        let mut lines = match std::mem::take(out) {
            Damage::Lines(v) => v,
            Damage::Full => Vec::new(),
        };
        lines.clear();
        let full = match term.damage() {
            TermDamage::Full => true,
            TermDamage::Partial(iter) => {
                lines.extend(iter.filter(|d| d.line < rows).map(|d| DamagedLine {
                    row: d.line as u16,
                    left: d.left.min(cols.saturating_sub(1)) as u16,
                    right: d.right.min(cols.saturating_sub(1)) as u16,
                }));
                false
            }
        };
        term.reset_damage();
        *out = if full || forced {
            Damage::Full
        } else {
            Damage::Lines(lines)
        };
    }

    /// See [`PaneEmulator::apply_snapshot`].
    ///
    /// **Semantics.** The visible screen is *replaced* by the snapshot and
    /// scrollback is *kept*:
    ///
    /// 1. the grid is resized to `rows x cols` (history reflows as on any
    ///    resize);
    /// 2. an open synchronized update is ended, the alternate screen is left,
    ///    and the modes the snapshot encoder sets (DECCKM, bracketed paste,
    ///    DECTCEM) are reset so the snapshot's own state wins;
    /// 3. the old visible rows are **discarded, not pushed to history** — they
    ///    are an earlier picture of the very screen the snapshot repaints, so
    ///    pushing them would duplicate content a reconnecting user already
    ///    scrolled past;
    /// 4. the view returns to the live tail and any selection is dropped;
    /// 5. `bytes` are fed as the program's output. A snapshot that embeds a
    ///    history tail therefore *appends* that tail to the kept scrollback:
    ///    ask the daemon for a screen-only snapshot when reconnecting, or call
    ///    [`PaneEmulator::clear_history`] first to replace history wholesale.
    ///
    /// Takes the emulator's own parser, so it must not be used on a pane whose
    /// stream a [`FeedSink`] drives. The active search is kept; the next
    /// `take_damage` is `Full`.
    pub(super) fn apply_snapshot_impl(&mut self, rows: u16, cols: u16, bytes: &[u8]) {
        let mut term = self.term.lock();
        if term.screen_lines() != rows as usize || term.columns() != cols as usize {
            term.resize(PaneSize {
                cols: cols as usize,
                rows: rows as usize,
            });
        }
        if self.feed.parser.sync_timeout().pending_timeout() {
            self.feed.parser.stop_sync(&mut *term);
        }
        // Attributes first: the wipe below fills with the cursor's background.
        self.feed.advance_locked(&mut term, SNAPSHOT_PRELUDE);
        term.selection = None;
        term.grid_mut().reset_region(..);
        term.scroll_display(Scroll::Bottom);
        self.feed.advance_locked(&mut term, bytes);
        drop(term);
        self.overlay_dirty = true;
    }

    pub(super) fn sel_start(&mut self, kind: SelectionKind, row: i32, col: u16, side: CellSide) {
        let mut term = self.term.lock();
        let p = viewport_point(&term, row, col);
        term.selection = Some(Selection::new(kind.into(), p, direction(side)));
        drop(term);
        self.overlay_dirty = true;
    }

    pub(super) fn sel_update(&mut self, row: i32, col: u16, side: CellSide) {
        let mut term = self.term.lock();
        let p = viewport_point(&term, row, col);
        if let Some(sel) = term.selection.as_mut() {
            sel.update(p, direction(side));
            drop(term);
            self.overlay_dirty = true;
        }
    }

    pub(super) fn sel_replace_relative(
        &mut self,
        start: AbsPoint,
        end: AbsPoint,
    ) -> Option<SelectionRange> {
        let mut term = self.term.lock();
        let origin = term.selection.as_ref()?.to_range(&term)?.start.line;
        let point = |p: AbsPoint| Point::new(origin + p.line, Column(p.col as usize));
        let mut sel = Selection::new(SelectionType::Simple, point(start), Direction::Left);
        sel.update(point(end), Direction::Right);
        let range = sel.to_range(&term);
        term.selection = Some(sel);
        drop(term);
        self.overlay_dirty = true;
        range.map(|r| SelectionRange {
            start: abs(r.start),
            end: abs(r.end),
            block: r.is_block,
        })
    }

    pub(super) fn sel_range(&self) -> Option<SelectionRange> {
        let term = self.term.lock();
        let r = term.selection.as_ref()?.to_range(&term)?;
        Some(SelectionRange {
            start: abs(r.start),
            end: abs(r.end),
            block: r.is_block,
        })
    }

    pub(super) fn search_next_impl(
        &mut self,
        dir: SearchDirection,
        from: AbsPoint,
    ) -> Option<SearchMatch> {
        let regex = self.search.as_mut()?;
        let term = self.term.lock();
        let origin = clamp_abs(&term, from);
        // The side picks which end of a match is compared with `from`: the
        // START going forward ("at or after"), the END going backward.
        let (d, side) = match dir {
            SearchDirection::Forward => (Direction::Right, Direction::Left),
            SearchDirection::Backward => (Direction::Left, Direction::Right),
        };
        term.search_next(regex, origin, d, side, None)
            .map(conv_match)
    }

    pub(super) fn search_all_impl(&mut self, max: usize) -> Vec<SearchMatch> {
        let Some(regex) = self.search.as_mut() else {
            return Vec::new();
        };
        let term = self.term.lock();
        let start = Point::new(term.topmost_line(), Column(0));
        let end = Point::new(term.bottommost_line(), term.last_column());
        RegexIter::new(start, end, Direction::Right, &term, regex)
            .take(max)
            .map(conv_match)
            .collect()
    }

    pub(super) fn viewport_matches(&mut self) -> Vec<SearchMatch> {
        let Some(regex) = self.search.as_mut() else {
            return Vec::new();
        };
        let term = self.term.lock();
        let top = Line(-(term.grid().display_offset() as i32));
        let bottom = Line(top.0 + term.screen_lines() as i32 - 1);
        let mut start = term.line_search_left(Point::new(top, Column(0)));
        let mut end = term.line_search_right(Point::new(bottom, Column(0)));
        start.line = Line(start.line.0.max(top.0 - MAX_SEARCH_LINES));
        end.line = Line(end.line.0.min(bottom.0 + MAX_SEARCH_LINES));
        RegexIter::new(start, end, Direction::Right, &term, regex)
            .skip_while(|m| m.end().line < top)
            .take_while(|m| m.start().line <= bottom)
            .map(conv_match)
            .collect()
    }
}
