//! Copy-mode primitives: a cell selection over a pane grid, text extraction,
//! and OSC 52 clipboard encoding. The selection model + extraction + base64 are
//! pure and unit-tested; the host wires a "copy" action that emits OSC 52 to the
//! outer terminal (the mouse-drag / keyboard-cursor UX that *builds* a selection
//! is the terminal-verified layer on top).

use std::borrow::Cow;

use thegn_term::select::{AbsPoint, CellSide, SelectionKind, SelectionRange};

use crate::emulator::GridCell;
use crate::emulator::PaneEmulator;

/// A press/release within one cell per axis and this interval is a click.
pub const MOUSE_CLICK_THRESHOLD: std::time::Duration = std::time::Duration::from_millis(300);

/// Whether a pane press should be treated as a click rather than a selection.
pub fn is_mouse_click(
    press: (usize, usize),
    release: (usize, usize),
    elapsed: std::time::Duration,
) -> bool {
    press.0.abs_diff(release.0) <= 1
        && press.1.abs_diff(release.1) <= 1
        && elapsed <= MOUSE_CLICK_THRESHOLD
}

/// Whether a pane press has crossed from a click candidate into a drag.
pub fn should_start_mouse_drag(
    press: (usize, usize),
    point: (usize, usize),
    elapsed: std::time::Duration,
    crossed_slop: bool,
) -> bool {
    crossed_slop
        || press.0.abs_diff(point.0) > 1
        || press.1.abs_diff(point.1) > 1
        || (press != point && elapsed > MOUSE_CLICK_THRESHOLD)
}

/// Whether releasing a pane gesture should enter the copy side-effect path.
pub fn should_copy_mouse_release(is_click: bool, has_selection: bool) -> bool {
    !is_click && has_selection
}

/// Two presses count as a double click inside this window, on one cell. The
/// native client uses the same rule (`gui/thegn-gui/src/app/selection.rs`).
// mechanism: one click rule shared with the native client
pub const MULTI_CLICK: std::time::Duration = std::time::Duration::from_millis(400);

/// Counts rapid presses on one pane cell: 1 (cell), 2 (word), 3 (line), then
/// back to 1.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClickTracker {
    last: Option<(std::time::Instant, (u32, usize, usize), u8)>,
}

impl ClickTracker {
    /// Register a press at `cell` (pane, row, column) at `now`; returns the
    /// click count it completes.
    pub fn register(&mut self, now: std::time::Instant, cell: (u32, usize, usize)) -> u8 {
        let count = match self.last {
            Some((at, last, n))
                if last == cell && now.saturating_duration_since(at) <= MULTI_CLICK =>
            {
                n % 3 + 1
            }
            _ => 1,
        };
        self.last = Some((now, cell, count));
        count
    }
}

/// The visible, styled cells captured when a mouse drag begins.
#[derive(Debug, Clone)]
pub struct MouseFreeze {
    pub rows: usize,
    pub cols: usize,
    pub display_offset: usize,
    pub cells: Vec<GridCell>,
    /// Each row's [`PaneEmulator::row_wrap`].
    pub wraps: Vec<Option<u16>>,
}

impl MouseFreeze {
    /// Capture the current visible grid without interrupting the emulator.
    pub fn capture(emu: &dyn PaneEmulator) -> Option<Self> {
        let rows = emu.size().0 as usize;
        let cols = emu.size().1 as usize;
        let (grid, wraps, display_offset) = emu.grid_snapshot_with_offset()?;
        let cells: Vec<GridCell> = grid
            .into_iter()
            .flatten()
            .take(rows.saturating_mul(cols))
            .collect();
        (cells.len() == rows.saturating_mul(cols)).then_some(Self {
            rows,
            cols,
            display_offset,
            cells,
            wraps,
        })
    }

    /// Cell from the frozen visible grid.
    pub fn cell(&self, row: usize, col: usize) -> Option<&GridCell> {
        (row < self.rows && col < self.cols).then(|| &self.cells[row * self.cols + col])
    }

    /// Extract text using the same inclusive selection bounds as live copy.
    pub fn extract(&self, sel: &Selection) -> String {
        let (mut sr, sc, mut er, ec) = sel.bounds();
        sr += self.display_offset as i32;
        er += self.display_offset as i32;
        if sr < 0 || er < 0 || er as usize >= self.rows || sc as usize >= self.cols {
            return String::new();
        }
        extract_cells(
            (sr, sc, er, ec),
            self.cols as u16,
            |row, col| {
                self.cell(row as usize, col as usize)
                    .map(|cell| Cow::Borrowed(cell.text.as_str()))
            },
            |row| self.wraps.get(row as usize).copied().flatten(),
        )
    }
}

/// A half-open-free inclusive cell selection. The row is an **absolute grid
/// line** (alacritty `Line`: 0 = top of the live screen, negative = scrollback
/// history) so the selection stays glued to its content as the viewport
/// scrolls; the col is a plain screen column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (i32, u16),
    pub cursor: (i32, u16),
}

impl Selection {
    /// Begin a selection at `anchor` (the mouse-down point, in absolute lines).
    pub fn new(anchor: (i32, u16)) -> Self {
        Self {
            anchor,
            cursor: anchor,
        }
    }

    /// Ordered bounds for the mouse-selection overlay renderer.
    pub fn ordered(&self) -> (i32, u16, i32, u16) {
        self.bounds()
    }

    /// Ordered bounds `(start_row, start_col, end_row, end_col)` with start ≤ end.
    fn bounds(&self) -> (i32, u16, i32, u16) {
        let (a, c) = (self.anchor, self.cursor);
        if (a.0, a.1) <= (c.0, c.1) {
            (a.0, a.1, c.0, c.1)
        } else {
            (c.0, c.1, a.0, a.1)
        }
    }
}

/// Whether a live mouse selection no longer describes what is on screen and
/// must be dropped. A selection stores grid cells, so it is only meaningful
/// while its pane keeps the size it was made at and stays shown:
///
/// - `size_before` / `size_after` are the selected pane's emulator size
///   `(rows, cols)` around a layout pass. A split, close, zoom, drawer toggle
///   or window resize changes it, the text reflows, and the same cells now hold
///   different text, so the highlight would sit over the wrong content.
/// - `visible` is whether the pane is still composited (the active tab's
///   displayed tree, or the drawer). A tab switch or a stack collapse hides it.
///
/// The text was already copied when the drag ended, so dropping the highlight
/// loses nothing.
pub fn selection_is_stale(
    size_before: Option<(u16, u16)>,
    size_after: Option<(u16, u16)>,
    visible: bool,
) -> bool {
    !visible || size_after.is_none() || size_before != size_after
}

/// A full-grid selection (used by "copy whole pane") — the currently visible
/// screen, expressed in absolute lines so it copies what's on screen even when
/// scrolled into history.
pub fn whole(emu: &dyn PaneEmulator) -> Selection {
    let (rows, cols) = emu.size();
    let off = emu.scrollback() as i32;
    Selection {
        anchor: (-off, 0),
        cursor: (rows.saturating_sub(1) as i32 - off, cols.saturating_sub(1)),
    }
}

/// Extract the selected text from `emu`'s grid, linewise with first/last column
/// bounds. Rows the terminal soft-wrapped are joined back into the line the
/// program printed; hard line ends become `\n`, with trailing blanks trimmed.
pub fn extract(emu: &dyn PaneEmulator, sel: &Selection) -> String {
    extract_cells(
        sel.bounds(),
        emu.size().1,
        |row, col| emu.cell_abs(row, col).map(|cell| Cow::Owned(cell.text)),
        |row| emu.row_wrap(row),
    )
}

/// The visible screen as one text line per grid row: a soft wrap stays a line
/// break, for callers that show the screen's own layout.
pub fn screen_rows(emu: &dyn PaneEmulator) -> String {
    extract_cells(
        whole(emu).bounds(),
        emu.size().1,
        |row, col| emu.cell_abs(row, col).map(|cell| Cow::Owned(cell.text)),
        |_| None,
    )
}

/// The one extraction loop behind [`extract`], [`screen_rows`] and
/// [`MouseFreeze::extract`]. `wrap` is [`PaneEmulator::row_wrap`] for a row.
fn extract_cells<'a>(
    (sr, sc, er, ec): (i32, u16, i32, u16),
    cols: u16,
    cell: impl Fn(i32, u16) -> Option<Cow<'a, str>>,
    wrap: impl Fn(i32) -> Option<u16>,
) -> String {
    let mut out = String::new();
    for r in sr..=er {
        let from = if r == sr { sc } else { 0 };
        let to = if r == er { ec.saturating_add(1) } else { cols };
        let wrapped = if r < er { wrap(r) } else { None };
        let to = to.min(wrapped.unwrap_or(cols)).min(cols);
        let mut line = String::new();
        // Skip the spacer cell that trails a double-width glyph: the emulator
        // fills it with a blank, so copying it verbatim inserts a spurious space
        // after every CJK/emoji glyph. Keyed on display width (same reasoning as
        // compose_pane), which is emulator-agnostic.
        let mut skip_spacer = false;
        for col in from..to {
            if skip_spacer {
                skip_spacer = false;
                continue;
            }
            match cell(r, col) {
                Some(text) if !text.is_empty() => {
                    if unicode_width::UnicodeWidthStr::width(text.as_ref()) > 1 {
                        skip_spacer = true;
                    }
                    line.push_str(&text);
                }
                _ => line.push(' '),
            }
        }
        if wrapped.is_some() {
            out.push_str(&line);
        } else {
            out.push_str(line.trim_end());
            if r < er {
                out.push('\n');
            }
        }
    }
    out
}

// ---- Selections that outlive the button ---------------------------------
//
// Grid lines are numbered from the live screen's top, so every line of output
// renumbers the text above it. The emulator already moves its own selection
// along with the text (and drops it when the text is erased or leaves
// history), whichever thread feeds it. The host therefore mirrors the mouse
// gesture into the emulator and reads the position back before painting.

impl From<SelectionRange> for Selection {
    fn from(range: SelectionRange) -> Self {
        Self {
            anchor: (range.start.line, range.start.col),
            cursor: (range.end.line, range.end.col),
        }
    }
}

/// Mark the pressed cell (viewport row and column) in the emulator, so the
/// release can find the same text again after output has scrolled it.
pub fn mark_press(emu: &mut dyn PaneEmulator, row: usize, col: usize) {
    let (row, col) = (row as i32, col as u16);
    emu.selection_start(SelectionKind::Simple, row, col, CellSide::Left);
    emu.selection_update(row, col, CellSide::Right);
}

/// The absolute line the marked press (see [`mark_press`]) is on now.
pub fn marked_line(emu: &dyn PaneEmulator) -> Option<i32> {
    emu.selection_range().map(|range| range.start.line)
}

/// Select what a multi-click at viewport `(row, col)` means: the word for
/// `count == 2`, the whole logical line (soft wraps included) for `3`. A word
/// ends at any of `separators`; a separator is selected alone, or up to its
/// partner when it is a matched bracket. `None` over a blank cell for a double
/// click.
pub fn select_multi(
    emu: &mut dyn PaneEmulator,
    count: u8,
    row: usize,
    col: usize,
    separators: &str,
) -> Option<Selection> {
    let (row, col) = (row as i32, col as u16);
    if count >= 3 {
        emu.selection_start(SelectionKind::Lines, row, col, CellSide::Left);
        return emu.selection_range().map(Into::into);
    }
    let is_separator =
        |text: &str| !text.is_empty() && text.chars().all(|c| separators.contains(c));
    let clicked = emu.cell(row as u16, col)?.text;
    if clicked.trim().is_empty() && !emu_wide_spacer(emu, row, col) {
        emu.selection_clear();
        return None;
    }
    emu.set_word_separators(separators);
    emu.selection_start(SelectionKind::Semantic, row, col, CellSide::Left);
    let range = emu.selection_range()?;
    let ends_on_separator = |p: AbsPoint| {
        emu.cell_abs(p.line, p.col)
            .is_some_and(|cell| is_separator(&cell.text))
    };
    let bracketed =
        range.start != range.end && ends_on_separator(range.start) && ends_on_separator(range.end);
    if is_separator(&clicked) && !clicked.trim().is_empty() && !bracketed {
        mark_press(emu, row as usize, col as usize);
        return emu.selection_range().map(Into::into);
    }
    Some(range.into())
}

/// Whether viewport `(row, col)` is the blank trailing half of a wide glyph.
fn emu_wide_spacer(emu: &dyn PaneEmulator, row: i32, col: u16) -> bool {
    col.checked_sub(1)
        .and_then(|left| emu.cell(row as u16, left))
        .is_some_and(|cell| unicode_width::UnicodeWidthStr::width(cell.text.as_str()) > 1)
}

/// Grow a multi-click selection to viewport `(row, col)`, by whole words or
/// lines.
pub fn extend_multi(emu: &mut dyn PaneEmulator, row: usize, col: usize) -> Option<Selection> {
    emu.selection_update(row as i32, col as u16, CellSide::Right);
    emu.selection_range().map(Into::into)
}

/// Keep the released `sel` highlighted: hand its exact cells to the emulator
/// and return where they are now. `sel.anchor` must be in the coordinates the
/// press was marked in. `None` when the copied `text` is no longer what those
/// cells show (output rewrote or dropped it during the drag): a highlight
/// there would claim text the user never selected.
pub fn hold_released(emu: &mut dyn PaneEmulator, sel: &Selection, text: &str) -> Option<Selection> {
    let (sr, sc, er, ec) = sel.bounds();
    let origin = sel.anchor.0;
    let held = emu
        .selection_replace_relative(
            AbsPoint::new(sr - origin, sc),
            AbsPoint::new(er - origin, ec),
        )
        .map(Selection::from)
        .filter(|held| extract(emu, held) == text);
    if held.is_none() {
        emu.selection_clear();
    }
    held
}

/// Where the held selection `sel` is now, or `None` once any of it is gone:
/// its text was erased, or its first line scrolled out of history (the
/// emulator then reports only the part that is left).
pub fn follow_held(emu: &dyn PaneEmulator, sel: &Selection, text: &str) -> Option<Selection> {
    let (sr, sc, er, ec) = sel.bounds();
    let now = Selection::from(emu.selection_range()?);
    let (nsr, nsc, ner, nec) = now.bounds();
    (ner - nsr == er - sr && (nsc, nec) == (sc, ec) && extract(emu, &now) == text).then_some(now)
}

/// Standard base64 (with padding) — a tiny encoder so we don't pull a dep just
/// for OSC 52.
fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(A[(b0 >> 2) as usize] as char);
        out.push(A[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            A[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Encode an OSC 52 "set clipboard" sequence for `text` (terminator BEL). The
/// outer terminal, if it supports OSC 52, copies this to the system clipboard.
pub fn osc52(text: &str) -> Vec<u8> {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes())).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulator::AlacrittyEmulator;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"hi"), "aGk=");
    }

    #[test]
    fn osc52_wraps_base64_in_the_escape() {
        let seq = String::from_utf8(osc52("hi")).unwrap();
        assert_eq!(seq, "\x1b]52;c;aGk=\x07");
    }

    #[test]
    fn a_selection_survives_only_an_unchanged_visible_pane() {
        let size = Some((24, 80));
        assert!(!selection_is_stale(size, size, true), "nothing moved");
        // A split halves the width: the text reflows under the same cells.
        assert!(selection_is_stale(size, Some((24, 40)), true));
        // A bottom drawer or a window resize changes only the height.
        assert!(selection_is_stale(size, Some((12, 80)), true));
        // Tab switch / stack collapse: same size, but no longer on screen.
        assert!(selection_is_stale(size, size, false));
        // The pane closed: no emulator to measure.
        assert!(selection_is_stale(size, None, true));
    }

    #[test]
    fn a_one_cell_jitter_within_the_click_window_is_a_click() {
        assert!(is_mouse_click(
            (4, 8),
            (4, 8),
            std::time::Duration::from_millis(0)
        ));
        assert!(is_mouse_click(
            (4, 8),
            (5, 7),
            std::time::Duration::from_millis(250)
        ));
        assert!(!is_mouse_click(
            (4, 8),
            (6, 8),
            std::time::Duration::from_millis(250)
        ));
        assert!(!is_mouse_click(
            (4, 8),
            (5, 8),
            MOUSE_CLICK_THRESHOLD + std::time::Duration::from_millis(1)
        ));
        assert!(!should_copy_mouse_release(true, true));
        assert!(should_copy_mouse_release(false, true));
    }

    #[test]
    fn drag_transition_latches_excursions_and_allows_a_slow_one_cell_drag() {
        assert!(should_start_mouse_drag(
            (4, 8),
            (4, 9),
            MOUSE_CLICK_THRESHOLD + std::time::Duration::from_millis(1),
            false,
        ));
        assert!(should_start_mouse_drag(
            (4, 8),
            (4, 8),
            std::time::Duration::from_millis(10),
            true,
        ));
        assert!(!should_start_mouse_drag(
            (4, 8),
            (5, 9),
            std::time::Duration::from_millis(250),
            false,
        ));
    }

    #[test]
    fn a_mouse_freeze_keeps_the_copied_text_when_the_emulator_redraws() {
        let mut emu = AlacrittyEmulator::new(2, 20, 10);
        emu.advance(b"under drag");
        let freeze = MouseFreeze::capture(&emu).expect("alacritty exposes a grid snapshot");
        let selection = Selection {
            anchor: (0, 0),
            cursor: (0, 9),
        };
        emu.advance(b"\x1b[2J\x1b[3J\x1b[Hchanged");
        assert_eq!(freeze.extract(&selection), "under drag");
        assert_ne!(extract(&emu, &selection), "under drag");
    }

    #[test]
    fn a_mouse_freeze_keeps_text_when_output_appends_lines() {
        let mut emu = AlacrittyEmulator::new(2, 20, 10);
        emu.advance(b"drag text");
        let freeze = MouseFreeze::capture(&emu).expect("alacritty exposes a grid snapshot");
        let selection = Selection {
            anchor: (0, 0),
            cursor: (0, 8),
        };
        emu.advance(b"\r\nnew output\r\nmore output");
        assert_eq!(freeze.extract(&selection), "drag text");
    }

    #[test]
    fn a_mouse_freeze_keeps_text_when_the_app_rewrites_a_row() {
        let mut emu = AlacrittyEmulator::new(2, 20, 10);
        emu.advance(b"selected row");
        let freeze = MouseFreeze::capture(&emu).expect("alacritty exposes a grid snapshot");
        let selection = Selection {
            anchor: (0, 0),
            cursor: (0, 11),
        };
        emu.advance(b"\r\x1b[2Krewritten row");
        assert_eq!(freeze.extract(&selection), "selected row");
        assert_ne!(extract(&emu, &selection), "selected row");
    }

    #[test]
    fn a_mouse_freeze_keeps_the_pressed_scrollback_frame_after_history_changes() {
        let mut emu = AlacrittyEmulator::new(3, 20, 100);
        for i in 1..=8 {
            emu.advance(format!("line{i}\r\n").as_bytes());
        }
        emu.scroll_up(1);
        let expected = emu.row_text(0).unwrap_or_default().trim_end().to_string();
        let freeze = MouseFreeze::capture(&emu).expect("alacritty exposes a grid snapshot");
        let row = -(freeze.display_offset as i32);
        let selection = Selection {
            anchor: (row, 0),
            cursor: (row, 19),
        };
        assert_eq!(freeze.extract(&selection), expected);

        emu.advance(b"\r\nnew output\r\nmore output\x1b[3J\x1b[Hrewritten");
        assert_eq!(freeze.extract(&selection), expected);
    }

    #[test]
    fn a_reflow_moves_text_out_from_under_a_selection() {
        // Why a resize must drop the selection: the same cells name different
        // text after a split narrows the pane.
        let mut e = AlacrittyEmulator::new(3, 20, 0);
        e.advance(b"abcdefghij klmnopqrs");
        let sel = Selection {
            anchor: (0, 11),
            cursor: (0, 15),
        };
        assert_eq!(extract(&e, &sel), "klmno");
        e.resize(3, 10);
        assert_ne!(extract(&e, &sel), "klmno");
    }

    #[test]
    fn extract_single_line_respects_column_bounds() {
        let mut e = AlacrittyEmulator::new(3, 20, 0);
        e.advance(b"hello world");
        // Select columns 6..=10 of row 0 -> "world".
        let sel = Selection {
            anchor: (0, 6),
            cursor: (0, 10),
        };
        assert_eq!(extract(&e, &sel), "world");
    }

    #[test]
    fn extract_does_not_double_space_wide_glyphs() {
        // Regression: the blank spacer trailing a double-width glyph used to be
        // copied as a real space, so "世界x" came back as "世 界 x".
        let mut e = AlacrittyEmulator::new(1, 20, 0);
        e.advance("世界x".as_bytes());
        // "世" spans cols 0-1, "界" spans 2-3, "x" is col 4.
        let sel = Selection {
            anchor: (0, 0),
            cursor: (0, 4),
        };
        assert_eq!(extract(&e, &sel), "世界x");
    }

    #[test]
    fn extract_multiline_takes_partial_first_last_rows() {
        let mut e = AlacrittyEmulator::new(3, 20, 0);
        e.advance(b"abcdef\r\nghijkl\r\nmnopqr");
        // From row0 col3 to row2 col2: "def" / "ghijkl" / "mno".
        let sel = Selection {
            anchor: (0, 3),
            cursor: (2, 2),
        };
        assert_eq!(extract(&e, &sel), "def\nghijkl\nmno");
    }

    #[test]
    fn selection_bounds_normalize_regardless_of_drag_direction() {
        // Dragging up-left still yields ordered bounds.
        let s = Selection {
            anchor: (2, 5),
            cursor: (0, 1),
        };
        assert_eq!(s.bounds(), (0, 1, 2, 5));
    }

    #[test]
    fn extract_reaches_rows_scrolled_off_into_history() {
        // 3 visible rows, 10-line scrollback. After 5 lines, `aaa`/`bbb` have
        // scrolled off the tail into history (absolute Lines -2 / -1); `ccc`/
        // `ddd`/`eee` are the visible Lines 0..2.
        let mut e = AlacrittyEmulator::new(3, 20, 10);
        e.advance(b"aaa\r\nbbb\r\nccc\r\nddd\r\neee");
        // Scroll the viewport up into history — the bug was that copying then
        // only kept on-screen rows. Absolute-line extraction must still reach
        // the scrolled-off lines regardless of viewport offset.
        e.scroll_up(2);
        let sel = Selection {
            anchor: (-2, 0), // history line `aaa`
            cursor: (0, 2),  // first visible line `ccc`
        };
        assert_eq!(extract(&e, &sel), "aaa\nbbb\nccc");
    }

    const SEPARATORS: &str = ",│`|:\"' ()[]{}<>\t";

    /// The text a multi-click at `(row, col)` copies.
    fn clicked(emu: &mut AlacrittyEmulator, count: u8, row: usize, col: usize) -> Option<String> {
        select_multi(emu, count, row, col, SEPARATORS).map(|sel| extract(emu, &sel))
    }

    #[test]
    fn rapid_presses_on_one_cell_count_to_three_and_wrap() {
        let start = std::time::Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        let mut clicks = ClickTracker::default();
        assert_eq!(clicks.register(at(0), (1, 2, 3)), 1);
        assert_eq!(clicks.register(at(200), (1, 2, 3)), 2);
        assert_eq!(clicks.register(at(400), (1, 2, 3)), 3);
        assert_eq!(clicks.register(at(600), (1, 2, 3)), 1);
        assert_eq!(clicks.register(at(700), (1, 2, 4)), 1, "another cell");
        assert_eq!(clicks.register(at(800), (2, 2, 4)), 1, "another pane");
        assert_eq!(clicks.register(at(1300), (2, 2, 4)), 1, "too slow");
    }

    #[test]
    fn double_click_selects_a_word_up_to_its_separators() {
        let mut e = AlacrittyEmulator::new(2, 40, 0);
        e.advance(b"open src/main.rs:12 (foo, bar)");
        assert_eq!(clicked(&mut e, 2, 0, 8).as_deref(), Some("src/main.rs"));
        assert_eq!(clicked(&mut e, 2, 0, 0).as_deref(), Some("open"));
        // A lone separator is not glued to the words around it.
        assert_eq!(clicked(&mut e, 2, 0, 16).as_deref(), Some(":"));
        // A matched bracket selects through its partner.
        assert_eq!(clicked(&mut e, 2, 0, 20).as_deref(), Some("(foo, bar)"));
        // Blank cells hold no word.
        assert_eq!(clicked(&mut e, 2, 0, 4), None);
        assert_eq!(clicked(&mut e, 2, 1, 10), None);
        // The separators are configurable.
        let sel = select_multi(&mut e, 2, 0, 10, " /").unwrap();
        assert_eq!(extract(&e, &sel), "main.rs:12");
    }

    #[test]
    fn a_multi_click_drag_grows_by_whole_words() {
        let mut e = AlacrittyEmulator::new(1, 40, 0);
        e.advance(b"alpha beta gamma");
        select_multi(&mut e, 2, 0, 7, SEPARATORS).unwrap();
        let sel = extend_multi(&mut e, 0, 13).unwrap();
        assert_eq!(extract(&e, &sel), "beta gamma");
        let sel = extend_multi(&mut e, 0, 2).unwrap();
        assert_eq!(extract(&e, &sel), "alpha beta");
    }

    #[test]
    fn triple_click_selects_the_whole_wrapped_line() {
        let mut e = AlacrittyEmulator::new(4, 10, 10);
        e.advance(b"first\r\nhello brave world\r\nlast");
        for row in [1, 2] {
            assert_eq!(
                clicked(&mut e, 3, row, 1).as_deref(),
                Some("hello brave world")
            );
        }
        // A word cut by the wrap is one word, too: "brave" spans the edge.
        assert_eq!(clicked(&mut e, 2, 1, 7).as_deref(), Some("brave"));
    }

    #[test]
    fn soft_wrapped_rows_are_joined_and_hard_ends_are_not() {
        let mut e = AlacrittyEmulator::new(4, 5, 10);
        // "ab cd ef" wraps with a blank in the last column, which must stay.
        e.advance(b"abcd efgh\r\nxy");
        let sel = Selection {
            anchor: (0, 0),
            cursor: (2, 1),
        };
        assert_eq!(extract(&e, &sel), "abcd efgh\nxy");
        let freeze = MouseFreeze::capture(&e).unwrap();
        assert_eq!(freeze.extract(&sel), "abcd efgh\nxy");
        // The plain screen dump keeps the grid's own rows.
        assert_eq!(screen_rows(&e), "abcd\nefgh\nxy\n");
    }

    #[test]
    fn a_wide_glyph_pushed_past_the_edge_adds_no_blank() {
        // "界" needs two cells and only one is left, so the terminal pads the
        // row and wraps. The pad is not text.
        let mut e = AlacrittyEmulator::new(3, 5, 0);
        e.advance("abcd界x".as_bytes());
        let sel = Selection {
            anchor: (0, 0),
            cursor: (1, 2),
        };
        assert_eq!(extract(&e, &sel), "abcd界x");
        assert_eq!(MouseFreeze::capture(&e).unwrap().extract(&sel), "abcd界x");
        assert_eq!(clicked(&mut e, 2, 1, 0).as_deref(), Some("abcd界x"));
        // Clicking the glyph's blank second half still hits the word.
        assert_eq!(clicked(&mut e, 2, 1, 1).as_deref(), Some("abcd界x"));
    }

    /// Drag over row 0, columns 0..=4 of a 3-row pane and release.
    fn hold_first_row(e: &mut AlacrittyEmulator, during: &[u8]) -> Option<Selection> {
        mark_press(e, 0, 0);
        let freeze = MouseFreeze::capture(e).unwrap();
        let sel = Selection {
            anchor: (0, 0),
            cursor: (0, 4),
        };
        e.advance(during);
        hold_released(e, &sel, &freeze.extract(&sel))
    }

    #[test]
    fn a_held_selection_follows_its_text_and_ends_with_it() {
        let mut e = AlacrittyEmulator::new(3, 20, 2);
        e.advance(b"alpha\r\nbeta\r\ngamma");
        // One line arrives during the drag: the text is already in history.
        let held = hold_first_row(&mut e, b"\r\none").expect("text is still there");
        assert_eq!(held.bounds(), (-1, 0, -1, 4));
        assert_eq!(extract(&e, &held), "alpha");

        e.advance(b"\r\ntwo");
        let moved = follow_held(&e, &held, "alpha").expect("still in history");
        assert_eq!(extract(&e, &moved), "alpha");
        // Scrolling the view does not move it.
        e.scroll_up(2);
        assert_eq!(follow_held(&e, &moved, "alpha"), Some(moved));
        // The history holds two lines, so a third pushes the text out.
        e.advance(b"\r\nthree");
        assert_eq!(follow_held(&e, &moved, "alpha"), None);
    }

    #[test]
    fn a_held_selection_ends_when_only_its_first_line_is_gone() {
        let mut e = AlacrittyEmulator::new(3, 20, 1);
        e.advance(b"alpha\r\nbeta\r\ngamma");
        mark_press(&mut e, 0, 0);
        let sel = Selection {
            anchor: (0, 0),
            cursor: (1, 3),
        };
        let held = hold_released(&mut e, &sel, "alpha\nbeta").unwrap();
        e.advance(b"\r\none");
        let held = follow_held(&e, &held, "alpha\nbeta").expect("both lines remain");
        e.advance(b"\r\ntwo");
        assert_eq!(follow_held(&e, &held, "alpha\nbeta"), None);
    }

    #[test]
    fn a_release_over_rewritten_text_holds_nothing() {
        let mut e = AlacrittyEmulator::new(3, 20, 0);
        e.advance(b"alpha");
        // Overwritten in place, and erased: neither shows what was copied.
        assert_eq!(hold_first_row(&mut e, b"\rOTHER"), None);
        assert_eq!(hold_first_row(&mut e, b"\x1b[2J"), None);
    }

    #[test]
    fn a_held_selection_is_dropped_when_output_rewrites_it_after_release() {
        let mut e = AlacrittyEmulator::new(3, 20, 0);
        e.advance(b"alpha");
        mark_press(&mut e, 0, 0);
        let sel = Selection {
            anchor: (0, 0),
            cursor: (0, 4),
        };
        let held = hold_released(&mut e, &sel, "alpha").expect("released highlight");
        e.advance(b"\rOTHER");
        assert_eq!(follow_held(&e, &held, "alpha"), None);
    }

    #[test]
    fn an_upward_drag_is_held_over_the_same_cells() {
        let mut e = AlacrittyEmulator::new(3, 20, 5);
        e.advance(b"alpha\r\nbeta");
        mark_press(&mut e, 1, 1);
        let sel = Selection {
            anchor: (1, 1),
            cursor: (0, 2),
        };
        let text = extract(&e, &sel);
        assert_eq!(text, "pha\nbe");
        let held = hold_released(&mut e, &sel, &text).unwrap();
        assert_eq!(held.bounds(), sel.bounds());
    }

    #[test]
    fn whole_pane_selection_copies_all_visible_rows() {
        let mut e = AlacrittyEmulator::new(2, 10, 0);
        e.advance(b"top\r\nbottom");
        let txt = extract(&e, &whole(&e));
        assert_eq!(txt, "top\nbottom");
    }
}
