//! `GridSource` over the pane's published [`PaneView`].
//!
//! The UI never reads the emulator while it builds display lists. A
//! [`TermGrid`] owns one [`PaneView`] and refreshes it with
//! [`PaneTerm::take_view`] (an O(1) swap under a short lock); everything it
//! tells the grid renderer comes from that copy:
//!
//! - **Full-fidelity cells** — wide and spacer cells, combining marks,
//!   underline style and colour, strikeout, dim and hidden
//!   ([`GridSource::cell_extra`]).
//! - **Damage from the emulator**, not from diffing snapshots: `Lines` become
//!   the row list, `Full` (resize, scroll, snapshot adoption) becomes
//!   `RowDamage::All`. Row text is rebuilt only for damaged rows.
//! - **Scroll delta** ([`scroll_delta`]) so the renderer rotates its ring
//!   instead of rewriting every row when the view scrolls.
//! - **The cursor**: DECSCUSR shape, blink phase, hidden while the view is
//!   scrolled back; the hollow unfocused box is the renderer's
//!   (`GridRenderer::set_focused`).
//!
//! Colours come from the [`Theme`] (its 16 ANSI colours, then the xterm cube
//! and grey ramp), precomputed into a 256-entry table.

use thegn_gfx::{
    Cell, CellExtra, CellRange, CellWidth, CursorShape, GridCursor, GridSource, Rgba, RowDamage,
    UnderlineStyle,
};
use thegn_term::damage::Damage;
use thegn_term::emulator::{CellColor, PaneEmulator};
use thegn_term::modes::CursorShape as TermCursorShape;
use thegn_term::rich::{CellFlags, RichCell, RichSnapshot, UnderlineKind};

use crate::net::{PaneTerm, PaneView, SCROLLBACK};
use crate::theme::Theme;

/// A theme's terminal colours, flattened for per-cell lookup.
#[derive(Clone, Debug)]
pub struct TermColors {
    fg: Rgba,
    bg: Rgba,
    table: Box<[Rgba; 256]>,
}

impl TermColors {
    /// From a theme.
    pub fn new(theme: &Theme) -> Self {
        let mut table = Box::new([Rgba::TRANSPARENT; 256]);
        for (i, c) in table.iter_mut().enumerate() {
            *c = theme.indexed(i as u8);
        }
        Self {
            fg: theme.term_fg,
            bg: theme.term_bg,
            table,
        }
    }

    fn color(&self, c: CellColor, default: Rgba) -> Rgba {
        match c {
            CellColor::Default => default,
            CellColor::Indexed(i) => self.table[i as usize],
            CellColor::Rgb(r, g, b) => Rgba::rgb8(r, g, b),
        }
    }
}

impl Default for TermColors {
    fn default() -> Self {
        Self::new(&Theme::default())
    }
}

/// The facts about a snapshot that decide whether the content scrolled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// Grid rows.
    pub rows: usize,
    /// Grid columns.
    pub cols: usize,
    /// Rows the view is scrolled back.
    pub offset: usize,
    /// Lines of history above the screen.
    pub history: usize,
    /// The alternate screen shows.
    pub alt: bool,
}

impl Facts {
    /// Read them off a snapshot.
    pub fn of(snap: &RichSnapshot, alt: bool) -> Self {
        Self {
            rows: snap.rows,
            cols: snap.cols,
            offset: snap.display_offset,
            history: snap.history_len,
            alt,
        }
    }
}

/// How many rows the content moved **up** between two snapshots (negative:
/// down), or 0 when that cannot be known from the facts: a resize, an
/// alternate-screen swap, or history at its cap (a full history drops lines as
/// fast as it gains them, so its length no longer counts scrolled lines; the
/// renderer then finds the shift from its row hashes).
///
/// Content moves up by the lines scrolled off the top (growth of history) and
/// down by the rows the view was scrolled back, so a view held still while
/// output arrives (history and offset both grow) is 0.
pub fn scroll_delta(prev: Facts, now: Facts) -> i32 {
    if prev.rows != now.rows || prev.cols != now.cols || prev.alt != now.alt || prev.rows == 0 {
        return 0;
    }
    if prev.history >= SCROLLBACK || now.history >= SCROLLBACK {
        return 0;
    }
    let scrolled = now.history as i64 - prev.history as i64;
    let moved = scrolled - (now.offset as i64 - prev.offset as i64);
    let rows = now.rows as i64;
    moved.clamp(-rows, rows) as i32
}

static ASCII: [u8; 128] = {
    let mut t = [0u8; 128];
    let mut i = 0;
    while i < 128 {
        t[i] = i as u8;
        i += 1;
    }
    t
};

/// The one-character string of an ASCII byte (control bytes draw as a blank).
fn ascii_str(b: u8) -> &'static str {
    let b = if b < 0x20 || b == 0x7f { b' ' } else { b };
    std::str::from_utf8(&ASCII[b as usize..=b as usize]).unwrap_or(" ")
}

/// One row's cell text. An all-ASCII row (nearly every row) stores nothing:
/// its text is the static table.
#[derive(Debug, Default)]
struct RowText {
    ascii: bool,
    /// Non-ASCII rows: every cell's text, concatenated.
    text: String,
    /// `(start, len)` of each column's text in `text`.
    spans: Vec<(u32, u8)>,
    /// Combining marks of the row's cells that have any.
    marks: String,
    /// `(col, start, len)` into `marks`, ascending by column.
    mark_spans: Vec<(u16, u32, u32)>,
}

impl RowText {
    fn fill(&mut self, snap: &RichSnapshot, row: usize) {
        self.text.clear();
        self.spans.clear();
        self.marks.clear();
        self.mark_spans.clear();
        let cells = snap.row(row);
        self.ascii = cells.iter().all(|c| c.ch.is_ascii());
        if !self.ascii {
            for c in cells {
                let start = self.text.len() as u32;
                // A leading wide spacer and a wide glyph's right half draw nothing.
                let ch = if c.flags.contains(CellFlags::LEADING_WIDE_SPACER) {
                    ' '
                } else {
                    c.ch
                };
                self.text.push(ch);
                self.spans.push((start, ch.len_utf8() as u8));
            }
        }
        for (col, c) in cells.iter().enumerate() {
            if c.flags.contains(CellFlags::HAS_MARKS) {
                let marks = snap.marks(row, col);
                let start = self.marks.len() as u32;
                self.marks.extend(marks.iter());
                self.mark_spans
                    .push((col as u16, start, (self.marks.len() as u32) - start));
            }
        }
    }

    fn text_at(&self, col: usize, c: &RichCell) -> &str {
        if self.ascii {
            let ch = if c.flags.contains(CellFlags::LEADING_WIDE_SPACER) {
                ' '
            } else {
                c.ch
            };
            return ascii_str(ch as u8);
        }
        match self.spans.get(col) {
            Some(&(start, len)) => &self.text[start as usize..start as usize + len as usize],
            None => " ",
        }
    }

    fn marks_at(&self, col: usize) -> &str {
        match self.mark_spans.binary_search_by_key(&(col as u16), |m| m.0) {
            Ok(i) => {
                let (_, start, len) = self.mark_spans[i];
                &self.marks[start as usize..(start + len) as usize]
            }
            Err(_) => "",
        }
    }
}

/// The renderer's view of one pane's published snapshot.
#[derive(Debug, Default)]
pub struct TermGrid {
    colors: TermColors,
    view: PaneView,
    texts: Vec<RowText>,
    /// Rows the last sync (and any hover change since) damaged.
    dirty: Vec<u16>,
    all: bool,
    dims_changed: bool,
    scroll: i32,
    blink_on: bool,
    hover: Vec<CellRange>,
    pred: Vec<char>,
    pred_at: Option<(u16, u16)>,
    pred_scratch: Vec<char>,
}

impl TermGrid {
    /// An empty grid drawing in `theme`'s colours.
    pub fn new(theme: &Theme) -> Self {
        Self {
            colors: TermColors::new(theme),
            blink_on: true,
            all: true,
            ..Self::default()
        }
    }

    /// Switch colours (the caller must rebuild every row).
    pub fn set_theme(&mut self, theme: &Theme) {
        self.colors = TermColors::new(theme);
        self.all = true;
    }

    /// Take the pane's pending view, if it has news. Returns whether it did.
    /// Clears the previous sync's damage first: call it once per drawn frame,
    /// followed by the renderer's `update` (which consumes [`Self::damage`]).
    pub fn sync(&mut self, term: &PaneTerm) -> bool {
        self.dirty.clear();
        self.all = false;
        self.dims_changed = false;
        self.scroll = 0;
        let before = Facts::of(&self.view.snap, self.view.alt_screen);
        let mut news = term.take_view(&mut self.view);
        if !news && before.rows == 0 {
            // A grid made after another one already took this terminal's
            // pending view (a rebuilt view, a pane shown again) would stay
            // blank until the next output: copy the screen once, directly.
            let emu = term.lock();
            if emu.rich_snapshot_into(&mut self.view.snap) {
                self.view.damage = Damage::Full;
                self.view.alt_screen = emu.alt_screen();
                news = true;
            }
        }
        if news {
            let now = Facts::of(&self.view.snap, self.view.alt_screen);
            self.dims_changed = (before.rows, before.cols) != (now.rows, now.cols);
            let full = matches!(self.view.damage, Damage::Full);
            self.all = full || self.dims_changed;
            let rows = now.rows;
            self.texts.resize_with(rows, RowText::default);
            self.texts.truncate(rows);
            if self.all {
                for r in 0..rows {
                    self.texts[r].fill(&self.view.snap, r);
                }
                // Only a full repaint may carry a scroll hint: the renderer then
                // re-checks every row against its shifted hash.
                self.scroll = if self.dims_changed {
                    0
                } else {
                    scroll_delta(before, now)
                };
            } else if let Damage::Lines(lines) = &self.view.damage {
                for l in lines {
                    let r = usize::from(l.row);
                    if r < rows {
                        self.texts[r].fill(&self.view.snap, r);
                        self.dirty.push(l.row);
                    }
                }
            }
        }
        term.predicted_into(&mut self.pred_scratch);
        let old_at = self.pred_at;
        let old_pred = &self.pred;
        let snap = &self.view.snap;
        let next_at = if snap.display_offset != 0
            || self.view.alt_screen
            || !snap.cursor_visible
            || usize::from(snap.cursor.0) >= snap.rows
            || usize::from(snap.cursor.1) >= snap.cols
        {
            None
        } else {
            Some(snap.cursor)
        };
        let mut next = Vec::new();
        if let Some((row, col)) = next_at {
            let room = snap.cols.saturating_sub(usize::from(col));
            next.extend(
                self.pred_scratch
                    .iter()
                    .copied()
                    .take(room)
                    .take_while(|c| c.is_ascii_graphic() || *c == ' '),
            );
        }
        let next_at = (!next.is_empty()).then_some(next_at).flatten();
        let overlay_changed = old_at != next_at || old_pred != next.as_slice();
        if overlay_changed {
            if !self.all {
                for row in old_at.map(|a| a.0).into_iter().chain(next_at.map(|a| a.0)) {
                    if !self.dirty.contains(&row) {
                        self.dirty.push(row);
                    }
                }
                self.dirty.sort_unstable();
            }
            self.pred = next;
            self.pred_at = next_at;
        }
        news || overlay_changed
    }

    /// The exact text cells consumed by the pane renderer's latest sync.
    /// Wide continuations stay empty so terminal playback advances by the
    /// wide glyph's display width, and combining marks remain attached.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn recording_rows(&self) -> Vec<Vec<String>> {
        (0..self.view.snap.rows)
            .map(|row| {
                (0..self.view.snap.cols)
                    .map(|col| {
                        let cell = self.view.snap.get(row, col).unwrap_or_default();
                        if cell.flags.contains(CellFlags::WIDE_SPACER) {
                            return String::new();
                        }
                        let mut text = self
                            .texts
                            .get(row)
                            .map_or(" ", |t| t.text_at(col, &cell))
                            .to_string();
                        if let Some(marks) = self.texts.get(row).map(|t| t.marks_at(col)) {
                            text.push_str(marks);
                        }
                        if text.chars().any(char::is_control) {
                            " ".into()
                        } else {
                            text
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// What the renderer must re-read: everything, or the changed rows.
    pub fn damage(&self) -> RowDamage<'_> {
        if self.all {
            RowDamage::All
        } else {
            RowDamage::Rows(&self.dirty)
        }
    }

    /// Rows the content moved up by since the last sync (tell the renderer
    /// with `GridRenderer::scroll`); 0 when unknown or none.
    pub fn scroll_hint(&self) -> i32 {
        self.scroll
    }

    /// Whether the last sync changed the grid's dimensions.
    pub fn dims_changed(&self) -> bool {
        self.dims_changed
    }

    /// The pane's view as last taken.
    pub fn view(&self) -> &PaneView {
        &self.view
    }

    /// Column count as `f32` (layout helper).
    pub fn cols_f(&self) -> f32 {
        self.view.snap.cols as f32
    }

    /// Row count as `f32` (layout helper).
    pub fn rows_f(&self) -> f32 {
        self.view.snap.rows as f32
    }

    /// The cursor's blink phase: `false` draws a blinking cursor hidden. A
    /// steady cursor ignores it. Changing it needs no damage: the renderer
    /// re-reads the cursor row when the cursor appears or vanishes.
    pub fn set_blink_on(&mut self, on: bool) {
        self.blink_on = on;
    }

    /// Cells to underline as the hovered link; the rows that gain or lose the
    /// underline are damaged.
    pub fn set_hover(&mut self, ranges: &[CellRange]) {
        if self.hover == ranges {
            return;
        }
        for r in self.hover.iter().chain(ranges) {
            if !self.dirty.contains(&r.row) {
                self.dirty.push(r.row);
            }
        }
        self.dirty.sort_unstable();
        self.hover.clear();
        self.hover.extend_from_slice(ranges);
    }

    fn hovered(&self, row: u16, col: u16) -> bool {
        self.hover
            .iter()
            .any(|r| r.row == row && (r.start..r.end).contains(&col))
    }

    fn rich(&self, row: u16, col: u16) -> &RichCell {
        &self.view.snap.cells[usize::from(row) * self.view.snap.cols + usize::from(col)]
    }

    fn predicted_at(&self, row: u16, col: u16) -> Option<char> {
        let (pred_row, start) = self.pred_at?;
        if pred_row != row || col < start {
            return None;
        }
        self.pred.get(usize::from(col - start)).copied()
    }
}

fn cursor_shape(s: TermCursorShape) -> CursorShape {
    match s {
        TermCursorShape::Block | TermCursorShape::Hollow => CursorShape::Block,
        TermCursorShape::Beam => CursorShape::Beam,
        TermCursorShape::Underline => CursorShape::Underline,
    }
}

fn underline_style(k: UnderlineKind) -> UnderlineStyle {
    match k {
        UnderlineKind::None => UnderlineStyle::None,
        UnderlineKind::Single => UnderlineStyle::Single,
        UnderlineKind::Double => UnderlineStyle::Double,
        UnderlineKind::Curly => UnderlineStyle::Curly,
        UnderlineKind::Dotted => UnderlineStyle::Dotted,
        UnderlineKind::Dashed => UnderlineStyle::Dashed,
    }
}

impl GridSource for TermGrid {
    fn rows(&self) -> u16 {
        self.view.snap.rows as u16
    }

    fn cols(&self) -> u16 {
        self.view.snap.cols as u16
    }

    fn cell(&self, row: u16, col: u16) -> Cell<'_> {
        let c = self.rich(row, col);
        if let Some(ch) = self.predicted_at(row, col) {
            return Cell {
                text: ascii_str(ch as u8),
                fg: self.colors.fg,
                bg: self.colors.color(c.bg, self.colors.bg),
                bold: false,
                italic: false,
                underline: false,
                inverse: false,
            };
        }
        let text = match self.texts.get(usize::from(row)) {
            Some(t) => t.text_at(usize::from(col), c),
            None => " ",
        };
        Cell {
            text,
            fg: self.colors.color(c.fg, self.colors.fg),
            bg: self.colors.color(c.bg, self.colors.bg),
            bold: c.flags.contains(CellFlags::BOLD),
            italic: c.flags.contains(CellFlags::ITALIC),
            underline: c.flags.underline() != UnderlineKind::None,
            inverse: c.flags.contains(CellFlags::INVERSE),
        }
    }

    fn cell_extra(&self, row: u16, col: u16) -> CellExtra<'_> {
        if self.predicted_at(row, col).is_some() {
            return CellExtra::default()
                .with_width(CellWidth::Narrow)
                .with_dim(true);
        }
        let c = self.rich(row, col);
        let f = c.flags;
        let width = if f.contains(CellFlags::WIDE) {
            CellWidth::Wide
        } else if f.contains(CellFlags::WIDE_SPACER) {
            CellWidth::Spacer
        } else {
            CellWidth::Narrow
        };
        let mut underline = underline_style(f.underline());
        if underline == UnderlineStyle::None && self.hovered(row, col) {
            underline = UnderlineStyle::Single;
        }
        let ul_color = match c.underline_color {
            CellColor::Default => None,
            other => Some(self.colors.color(other, self.colors.fg)),
        };
        let marks = self
            .texts
            .get(usize::from(row))
            .map_or("", |t| t.marks_at(usize::from(col)));
        CellExtra::default()
            .with_width(width)
            .with_marks(marks)
            .with_underline(underline)
            .with_underline_color(ul_color)
            .with_strike(f.contains(CellFlags::STRIKEOUT))
            .with_dim(f.contains(CellFlags::DIM))
            .with_hidden(f.contains(CellFlags::HIDDEN))
    }

    fn cursor(&self) -> Option<GridCursor> {
        let s = &self.view.snap;
        let (row, col) = s.cursor;
        // A scrolled-back view shows no cursor; DECTCEM hides it too.
        if !s.cursor_visible
            || s.display_offset != 0
            || usize::from(row) >= s.rows
            || usize::from(col) >= s.cols
        {
            return None;
        }
        if s.cursor_style.blinking && !self.blink_on {
            return None;
        }
        let col = if self.pred.is_empty() {
            col
        } else {
            let (_, start) = self.pred_at?;
            start
                .saturating_add(self.pred.len() as u16)
                .min(s.cols as u16 - 1)
        };
        Some(GridCursor {
            row,
            col,
            shape: cursor_shape(s.cursor_style.shape),
        })
    }

    fn default_bg(&self) -> Rgba {
        self.colors.bg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(rows: u16, cols: u16) -> std::sync::Arc<PaneTerm> {
        PaneTerm::new(rows, cols)
    }

    fn fed(t: &PaneTerm, bytes: &[u8]) {
        t.feed(bytes);
        t.publish();
    }

    fn grid() -> TermGrid {
        TermGrid::new(&Theme::default())
    }

    fn rows_of(g: &TermGrid) -> Vec<u16> {
        match g.damage() {
            RowDamage::Rows(r) => r.to_vec(),
            RowDamage::All => panic!("expected row damage"),
        }
    }

    fn seed_predictor_slow(t: &PaneTerm) {
        t.predict_seed_slow();
    }

    #[test]
    fn predicted_cells_draw_dimmed_at_the_cursor_and_clear_on_echo() {
        let p = term(3, 20);
        seed_predictor_slow(&p);
        let mut g = grid();
        g.sync(&p);
        g.sync(&p);
        assert!(p.predict_input(b"ls"));
        assert!(g.sync(&p));
        assert_eq!(g.cell(0, 3).text, "l");
        assert!(g.cell_extra(0, 3).dim);
        assert_eq!(g.cursor().map(|cursor| cursor.col), Some(5));
        assert!(rows_of(&g).contains(&0));

        fed(&p, b"ls");
        assert!(g.sync(&p));
        assert_eq!(g.cell(0, 3).text, "l");
        assert!(!g.cell_extra(0, 3).dim);
        assert_eq!(g.cursor().map(|cursor| cursor.col), Some(5));
    }

    #[test]
    fn scrolled_back_view_paints_no_prediction() {
        let p = term(3, 20);
        let history: String = (0..10).map(|i| format!("line {i}\r\n")).collect();
        fed(&p, history.as_bytes());
        seed_predictor_slow(&p);
        assert!(p.predict_input(b"x"));
        p.scroll_by(1);
        let mut g = grid();
        g.sync(&p);
        assert_eq!(g.pred_at, None);
    }

    #[test]
    fn colours_come_from_the_theme() {
        let t = Theme::default();
        let p = term(2, 10);
        fed(&p, b"\x1b[31mr\x1b[0m\x1b[38;5;196mx\x1b[0m");
        let mut g = TermGrid::new(&t);
        g.sync(&p);
        assert_eq!(g.cell(0, 0).fg, t.ansi[1]);
        assert_eq!(g.cell(0, 1).fg, t.indexed(196));
        assert_eq!(g.cell(0, 2).fg, t.term_fg);
        assert_eq!(g.default_bg(), t.term_bg);
    }

    #[test]
    fn the_first_sync_is_a_full_repaint_then_only_damaged_rows_are_listed() {
        let p = term(4, 10);
        let mut g = grid();
        assert!(g.sync(&p));
        assert!(g.dims_changed() && matches!(g.damage(), RowDamage::All));
        fed(&p, b"\x1b[3;1Hhi");
        assert!(g.sync(&p));
        assert!(!g.dims_changed());
        assert!(rows_of(&g).contains(&2));
        assert_eq!(g.cell(2, 0).text, "h");
        assert!(!g.sync(&p), "nothing new: the view is not retaken");
        assert!(rows_of(&g).is_empty());
    }

    #[test]
    fn wide_marks_underline_strike_dim_and_hidden_reach_the_renderer() {
        let p = term(2, 20);
        // 日 (wide), e + combining acute, curly red underline, strike, dim, hidden.
        fed(
            &p,
            "日e\u{301}\x1b[4:3m\x1b[58;2;255;0;0mu\x1b[0m\x1b[9ms\x1b[0m\x1b[2md\x1b[0m\x1b[8mh\x1b[0m".as_bytes(),
        );
        let mut g = grid();
        g.sync(&p);
        assert_eq!(g.cell(0, 0).text, "日");
        assert_eq!(g.cell_extra(0, 0).width, CellWidth::Wide);
        assert_eq!(g.cell_extra(0, 1).width, CellWidth::Spacer);
        assert_eq!(g.cell(0, 2).text, "e");
        assert_eq!(g.cell_extra(0, 2).marks, "\u{301}");
        assert_eq!(g.cell_extra(0, 3).underline, UnderlineStyle::Curly);
        assert_eq!(
            g.cell_extra(0, 3).underline_color,
            Some(Rgba::rgb8(255, 0, 0))
        );
        assert!(g.cell_extra(0, 4).strike && !g.cell_extra(0, 4).dim);
        assert!(g.cell_extra(0, 5).dim);
        assert!(g.cell_extra(0, 6).hidden);
        assert_eq!(g.cell_extra(0, 7), CellExtra::default());
    }

    #[test]
    fn ascii_and_non_ascii_rows_both_read_back_their_text() {
        let p = term(2, 8);
        fed(&p, "ab\r\nçd".as_bytes());
        let mut g = grid();
        g.sync(&p);
        assert_eq!((g.cell(0, 0).text, g.cell(0, 1).text), ("a", "b"));
        assert_eq!((g.cell(1, 0).text, g.cell(1, 1).text), ("ç", "d"));
        assert_eq!(g.cell(1, 5).text, " ");
    }

    #[test]
    fn the_cursor_follows_decscusr_blink_and_the_scrolled_view() {
        let p = term(4, 10);
        fed(&p, b"\x1b[5 q\x1b[2;3H"); // blinking bar
        let mut g = grid();
        g.sync(&p);
        let c = g.cursor().expect("visible");
        assert_eq!((c.row, c.col, c.shape), (1, 2, CursorShape::Beam));
        g.set_blink_on(false);
        assert_eq!(g.cursor(), None, "blink off hides a blinking cursor");
        fed(&p, b"\x1b[2 q"); // steady block
        g.sync(&p);
        assert_eq!(
            g.cursor().map(|c| c.shape),
            Some(CursorShape::Block),
            "a steady cursor ignores the phase"
        );
        fed(&p, b"\x1b[?25l");
        g.sync(&p);
        assert_eq!(g.cursor(), None, "DECTCEM hides it");
        fed(&p, b"\x1b[?25h");
        for i in 0..30 {
            fed(&p, format!("l{i}\r\n").as_bytes());
        }
        p.scroll_by(3);
        g.sync(&p);
        assert_eq!(g.cursor(), None, "a scrolled-back view has no cursor");
    }

    #[test]
    fn scroll_delta_counts_lines_scrolled_off_minus_the_view_offset() {
        let f = |offset, history| Facts {
            rows: 24,
            cols: 80,
            offset,
            history,
            alt: false,
        };
        assert_eq!(
            scroll_delta(f(0, 10), f(0, 13)),
            3,
            "output scrolled the content up"
        );
        assert_eq!(
            scroll_delta(f(0, 10), f(4, 10)),
            -4,
            "the user scrolled back: content moves down"
        );
        assert_eq!(
            scroll_delta(f(5, 10), f(5 + 3, 13)),
            0,
            "a view held still while output arrives"
        );
        assert_eq!(scroll_delta(f(4, 10), f(0, 10)), 4, "scrolling forward");
        assert_eq!(scroll_delta(f(0, 10), f(0, 10)), 0);
        // Unknown: a resize, history at its cap, the alternate screen swap.
        assert_eq!(
            scroll_delta(
                f(0, 10),
                Facts {
                    rows: 30,
                    ..f(0, 13)
                }
            ),
            0
        );
        assert_eq!(scroll_delta(f(0, SCROLLBACK), f(0, SCROLLBACK)), 0);
        assert_eq!(
            scroll_delta(
                f(0, 10),
                Facts {
                    alt: true,
                    ..f(0, 13)
                }
            ),
            0
        );
        // Never more than a screen.
        assert_eq!(scroll_delta(f(0, 0), f(0, 400)), 24);
    }

    #[test]
    fn only_a_full_repaint_carries_a_scroll_hint() {
        let p = term(6, 10);
        let mut g = grid();
        g.sync(&p);
        for i in 0..20 {
            fed(&p, format!("line {i}\r\n").as_bytes());
        }
        g.sync(&p);
        assert!(
            matches!(g.damage(), RowDamage::All),
            "a scroll is a full repaint"
        );
        assert!(g.scroll_hint() > 0, "content moved up: {}", g.scroll_hint());
        p.scroll_by(2);
        g.sync(&p);
        assert_eq!(g.scroll_hint(), -2, "the user scrolled back two lines");
    }

    #[test]
    fn hovering_a_link_underlines_it_and_damages_exactly_its_rows() {
        let p = term(4, 20);
        fed(&p, b"see https://x.y now");
        let mut g = grid();
        g.sync(&p);
        g.sync(&p);
        g.set_hover(&[CellRange {
            row: 0,
            start: 4,
            end: 13,
        }]);
        assert_eq!(rows_of(&g), vec![0]);
        assert_eq!(g.cell_extra(0, 4).underline, UnderlineStyle::Single);
        assert_eq!(g.cell_extra(0, 3).underline, UnderlineStyle::None);
        assert_eq!(g.cell_extra(0, 13).underline, UnderlineStyle::None);
        // The same hover again damages nothing; moving away damages its row.
        g.sync(&p);
        g.set_hover(&[CellRange {
            row: 0,
            start: 4,
            end: 13,
        }]);
        assert!(rows_of(&g).is_empty());
        g.sync(&p);
        g.set_hover(&[]);
        assert_eq!(rows_of(&g), vec![0]);
        assert_eq!(g.cell_extra(0, 5).underline, UnderlineStyle::None);
    }

    #[test]
    fn a_fresh_attach_shows_history_and_a_resnapshot_keeps_it() {
        let p = term(4, 10);
        let history: String = (0..30).map(|i| format!("h{i}\r\n")).collect();
        p.reset(4, 10, history.as_bytes());
        assert!(
            p.meta().history_len >= 25,
            "the attach's history is scrollable: {}",
            p.meta().history_len
        );
        assert_eq!(p.scroll_by(5), 5);
        // A reconnect's screen-only snapshot replaces the screen, not the history.
        p.resync(4, 10, b"\x1b[Hscreen");
        assert!(
            p.meta().history_len >= 25,
            "kept across the resnapshot: {}",
            p.meta().history_len
        );
        let mut g = grid();
        g.sync(&p);
        assert_eq!(g.view().snap.history_len, p.meta().history_len);
    }

    #[test]
    fn a_second_grid_over_an_already_taken_terminal_still_gets_the_screen() {
        let p = term(3, 10);
        fed(&p, b"hi");
        let mut first = grid();
        assert!(first.sync(&p));
        // The pending view is gone; a grid built now (a rebuilt View) must not stay blank.
        let mut second = grid();
        assert!(second.sync(&p), "the screen is copied directly, once");
        assert_eq!((second.cell(0, 0).text, second.cell(0, 1).text), ("h", "i"));
        assert!(matches!(second.damage(), RowDamage::All));
        assert!(!second.sync(&p), "and then it is in step with the terminal");
    }

    #[test]
    fn a_resize_rebuilds_everything() {
        let p = term(4, 10);
        let mut g = grid();
        g.sync(&p);
        p.resize(6, 12);
        g.sync(&p);
        assert!(g.dims_changed() && matches!(g.damage(), RowDamage::All));
        assert_eq!((g.rows(), g.cols()), (6, 12));
    }
}
