//! Copy-mode primitives: a cell selection over a pane grid, text extraction,
//! and OSC 52 clipboard encoding. The selection model + extraction + base64 are
//! pure and unit-tested; the host wires a "copy" action that emits OSC 52 to the
//! outer terminal (the mouse-drag / keyboard-cursor UX that *builds* a selection
//! is the terminal-verified layer on top).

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

/// The visible, styled cells captured when a mouse drag begins.
#[derive(Debug, Clone)]
pub struct MouseFreeze {
    pub rows: usize,
    pub cols: usize,
    pub display_offset: usize,
    pub cells: Vec<GridCell>,
}

impl MouseFreeze {
    /// Capture the current visible grid without interrupting the emulator.
    pub fn capture(emu: &dyn PaneEmulator) -> Option<Self> {
        let rows = emu.size().0 as usize;
        let cols = emu.size().1 as usize;
        let (grid, display_offset) = emu.grid_snapshot_with_offset()?;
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
        let mut lines = Vec::new();
        for row in sr as usize..=er as usize {
            let (from, to) = if sr == er {
                (sc as usize, ec.saturating_add(1) as usize)
            } else if row == sr as usize {
                (sc as usize, self.cols)
            } else if row == er as usize {
                (0, ec.saturating_add(1) as usize)
            } else {
                (0, self.cols)
            };
            let mut line = String::new();
            let mut skip_spacer = false;
            for col in from..to.min(self.cols) {
                if skip_spacer {
                    skip_spacer = false;
                    continue;
                }
                match self.cell(row, col) {
                    Some(cell) if !cell.text.is_empty() => {
                        if unicode_width::UnicodeWidthStr::width(cell.text.as_str()) > 1 {
                            skip_spacer = true;
                        }
                        line.push_str(&cell.text);
                    }
                    _ => line.push(' '),
                }
            }
            lines.push(line.trim_end().to_string());
        }
        lines.join("\n")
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
/// bounds, trailing blanks per line trimmed, rows joined by `\n`.
pub fn extract(emu: &dyn PaneEmulator, sel: &Selection) -> String {
    let (_, cols) = emu.size();
    let (sr, sc, er, ec) = sel.bounds();
    let mut lines = Vec::new();
    for r in sr..=er {
        let (from, to) = if sr == er {
            (sc, ec.saturating_add(1))
        } else if r == sr {
            (sc, cols)
        } else if r == er {
            (0, ec.saturating_add(1))
        } else {
            (0, cols)
        };
        let mut line = String::new();
        // Skip the spacer cell that trails a double-width glyph: the emulator
        // fills it with a blank, so copying it verbatim inserts a spurious space
        // after every CJK/emoji glyph. Keyed on display width (same reasoning as
        // compose_pane), which is emulator-agnostic.
        let mut skip_spacer = false;
        for col in from..to.min(cols) {
            if skip_spacer {
                skip_spacer = false;
                continue;
            }
            match emu.cell_abs(r, col) {
                Some(c) if !c.text.is_empty() => {
                    if unicode_width::UnicodeWidthStr::width(c.text.as_str()) > 1 {
                        skip_spacer = true;
                    }
                    line.push_str(&c.text);
                }
                _ => line.push(' '),
            }
        }
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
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

    #[test]
    fn whole_pane_selection_copies_all_visible_rows() {
        let mut e = AlacrittyEmulator::new(2, 10, 0);
        e.advance(b"top\r\nbottom");
        let txt = extract(&e, &whole(&e));
        assert_eq!(txt, "top\nbottom");
    }
}
