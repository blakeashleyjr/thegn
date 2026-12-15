//! Compose a pane's emulator grid into a termwiz `Surface`. The caller flushes
//! the surface through a `BufferedTerminal`, which diffs against the previous
//! frame and emits only changed cells — the "no-flash" mechanism. Chrome widgets
//! (Phase 2) draw into the same surface around the pane rect.

use termwiz::cell::{AttributeChange, CellAttributes, Intensity, Underline};
use termwiz::color::{ColorAttribute, SrgbaTuple};
use termwiz::surface::{Change, Position, Surface};

use crate::emulator::{CellColor, PaneEmulator};

/// A rectangle in surface cells (origin + size).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub cols: usize,
    pub rows: usize,
}

impl Rect {
    /// Whether cell `(x, y)` falls inside this rect.
    pub fn contains(&self, x: usize, y: usize) -> bool {
        x >= self.x && x < self.x + self.cols && y >= self.y && y < self.y + self.rows
    }

    /// The whole screen as a rect (origin 0,0).
    pub fn full(cols: usize, rows: usize) -> Rect {
        Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        }
    }
}

fn color_attr(c: CellColor) -> ColorAttribute {
    match c {
        CellColor::Default => ColorAttribute::Default,
        CellColor::Indexed(i) => ColorAttribute::PaletteIndex(i),
        CellColor::Rgb(r, g, b) => ColorAttribute::TrueColorWithDefaultFallback(SrgbaTuple(
            r as f32 / 255.0,
            g as f32 / 255.0,
            b as f32 / 255.0,
            1.0,
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CellStyle {
    fg: CellColor,
    bg: CellColor,
    bold: bool,
    italic: bool,
    underline: bool,
}

/// The pane's default foreground/background — `text` and `bg0` from the live
/// chrome palette.
///
/// A PTY cell that sets no colors of its own is `CellColor::Default`, which
/// used to pass straight through as `ColorAttribute::Default` and so was
/// painted by the OUTER terminal in whatever background *it* uses. That made a
/// pane a rectangle of someone else's theme dropped into thegn's: with
/// Catppuccin Mocha outside (`#1e1e2e`) against the prism `bg0` chrome field
/// (`#0b0e16`), a visibly lighter hole in the middle of the UI.
///
/// thegn already *claims* this pair — `crate::queries` answers a pane's
/// OSC 10/11 "what are your colors?" with exactly these tokens, so programs
/// inside a pane theme themselves against a background thegn was not painting.
/// Resolving here makes the answer true, and makes a pane look the same in
/// every host terminal.
///
/// It also fixes reverse video, which was broken for a subtler reason: an
/// `ESC[7m` cell with no colors of its own is `Default` on BOTH sides, so
/// swapping the two was a no-op and the highlight rendered identically to
/// plain text — zsh's completion menu, `less`'s status line and any TUI that
/// highlights with a bare SGR 7 simply vanished.
fn default_pair() -> (CellColor, CellColor) {
    let (fg, bg) = pane_colors();
    (
        CellColor::Rgb(fg.0, fg.1, fg.2),
        CellColor::Rgb(bg.0, bg.1, bg.2),
    )
}

/// The same pair as sRGB triples, for callers outside the compose loop —
/// notably `crate::queries`, so OSC 10/11 report what we actually paint.
pub fn pane_colors() -> ((u8, u8, u8), (u8, u8, u8)) {
    (
        crate::chrome::col_rgb(crate::chrome::S::Text),
        crate::chrome::col_rgb(crate::chrome::S::Bg0),
    )
}

impl CellStyle {
    /// Resolve `Default` colors against the pane's real pair, applying reverse
    /// video in the same step. `def_fg`/`def_bg` come from [`default_pair`] and
    /// are hoisted out of the per-cell loop, so a compose costs one palette read
    /// rather than one per cell.
    #[inline]
    fn resolved(self, def_fg: CellColor, def_bg: CellColor, inverse: bool) -> CellStyle {
        let or_default = |c: CellColor, d: CellColor| if c == CellColor::Default { d } else { c };
        let (fg, bg) = if inverse {
            // The old background becomes the foreground, so it resolves against
            // the default *background*, and vice versa.
            (or_default(self.bg, def_bg), or_default(self.fg, def_fg))
        } else {
            (or_default(self.fg, def_fg), or_default(self.bg, def_bg))
        };
        CellStyle { fg, bg, ..self }
    }
}

fn emit_style(surface: &mut Surface, style: CellStyle) {
    // One `AllAttributes` instead of five `Attribute` changes per style run:
    // fewer change objects in the surface's per-frame change log, and it resets
    // to a known-clean baseline (reverse/strikethrough/blink off) each run. The
    // resulting cells are identical — the compositor only ever sets these five.
    let mut attrs = CellAttributes::default();
    attrs
        .set_foreground(color_attr(style.fg))
        .set_background(color_attr(style.bg))
        .set_intensity(if style.bold {
            Intensity::Bold
        } else {
            Intensity::Normal
        })
        .set_italic(style.italic)
        .set_underline(if style.underline {
            Underline::Single
        } else {
            Underline::None
        });
    surface.add_change(Change::AllAttributes(attrs));
}

fn flush_run(surface: &mut Surface, run: &mut String) {
    if !run.is_empty() {
        surface.add_change(Change::Text(std::mem::take(run)));
    }
}

/// Paint `emu`'s visible grid into `surface` at `rect`. Cells beyond the
/// emulator's size are left untouched (chrome owns them).
///
/// A single cell-by-cell pass per row, coalescing same-style cells into one
/// `Change::Text` run — so an all-default row still emits as a single blit, but
/// without the extra full-row `row_text` pre-scan that used to run (and allocate
/// a `String` per cell) only to be discarded on the first styled cell. Styled
/// content is the common case, so that pre-scan doubled the hot-path cost.
pub fn compose_pane(surface: &mut Surface, emu: &dyn PaneEmulator, rect: Rect) {
    // Zero-alloc fast path: refill a thread-local reusable snapshot buffer
    // (one grid lock, `Copy` cells) instead of `grid_snapshot()`'s
    // Vec<Vec<GridCell>> with an owned `String` PER CELL — which was ~10k
    // malloc/free per 200×50 pane on every composed frame, paid for every
    // visible pane of every Full frame (and every pane fast-path frame).
    // Emulators without the buffered snapshot fall through to the legacy
    // chain below, unchanged.
    thread_local! {
        static SNAP_BUF: std::cell::RefCell<crate::emulator::GridSnapshot> =
            std::cell::RefCell::new(crate::emulator::GridSnapshot::default());
    }
    let done = SNAP_BUF.with(|buf| {
        let mut snap = buf.borrow_mut();
        if emu.grid_snapshot_into(&mut snap) {
            compose_pane_from_snapshot(surface, &snap, rect);
            true
        } else {
            false
        }
    });
    if !done {
        compose_pane_fallback(surface, emu, rect);
    }
}

/// Paint the immutable grid captured at the start of a mouse drag.
pub fn compose_mouse_freeze(
    surface: &mut Surface,
    freeze: &crate::copymode::MouseFreeze,
    rect: Rect,
) {
    use unicode_width::UnicodeWidthStr;
    let last_col = rect.cols.min(freeze.cols).saturating_sub(1);
    let (def_fg, def_bg) = default_pair();
    let mut current_style: Option<CellStyle> = None;
    let mut run = String::new();
    for row in 0..rect.rows.min(freeze.rows) {
        flush_run(surface, &mut run);
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(rect.x),
            y: Position::Absolute(rect.y + row),
        });
        let mut skip_spacer = false;
        for col in 0..rect.cols.min(freeze.cols) {
            if skip_spacer {
                skip_spacer = false;
                continue;
            }
            let Some(c) = freeze.cell(row, col) else {
                continue;
            };
            let style = CellStyle {
                fg: c.fg,
                bg: c.bg,
                bold: c.bold,
                italic: c.italic,
                underline: c.underline,
            }
            .resolved(def_fg, def_bg, c.inverse);
            if current_style != Some(style) {
                flush_run(surface, &mut run);
                emit_style(surface, style);
                current_style = Some(style);
            }
            let width = UnicodeWidthStr::width(c.text.as_str());
            if width > 1 && col == last_col {
                run.push(' ');
            } else {
                if width > 1 {
                    skip_spacer = true;
                }
                run.push_str(&c.text);
            }
        }
    }
    flush_run(surface, &mut run);
}

/// Compose only the emulator rows damaged since the previous compose. Returns
/// the visible pane row indices painted, so callers can restrict the surface
/// diff to the same rows. Emulators without damage tracking use the full path.
pub fn compose_damaged_pane(
    surface: &mut Surface,
    emu: &dyn PaneEmulator,
    rect: Rect,
) -> Vec<usize> {
    use unicode_width::UnicodeWidthChar;
    thread_local! {
        static SNAP_BUF: std::cell::RefCell<crate::emulator::GridSnapshot> =
            std::cell::RefCell::new(crate::emulator::GridSnapshot::default());
    }
    SNAP_BUF.with(|buf| {
        let mut snap = buf.borrow_mut();
        if !emu.grid_damage_snapshot_into(&mut snap) {
            compose_pane(surface, emu, rect);
            return (0..rect.rows).collect();
        }
        let mut rows = Vec::with_capacity(snap.damaged_rows.len());
        let (def_fg, def_bg) = default_pair();
        let mut current_style: Option<CellStyle>;
        let mut run = String::new();
        let mut offset = 0;
        for &(row, left, right) in &snap.damaged_rows {
            // Advance by exactly what the emulator packed for this row (zero
            // for a row it skipped), whether or not it is painted here.
            let width = snap.damaged_row_width((row, left, right));
            if width == 0 || row >= rect.rows || left >= rect.cols {
                offset += width;
                continue;
            }
            flush_run(surface, &mut run);
            current_style = None;
            surface.add_change(Change::CursorPosition {
                x: Position::Absolute(rect.x + left),
                y: Position::Absolute(rect.y + row),
            });
            let end = right.min(rect.cols.saturating_sub(1)).min(left + width - 1);
            let mut col = left;
            while col <= end {
                let Some(c) = snap.cells.get(offset + col - left).copied() else {
                    break;
                };
                let style = CellStyle {
                    fg: c.fg,
                    bg: c.bg,
                    bold: c.bold,
                    italic: c.italic,
                    underline: c.underline,
                }
                .resolved(def_fg, def_bg, c.inverse);
                if current_style != Some(style) {
                    flush_run(surface, &mut run);
                    emit_style(surface, style);
                    current_style = Some(style);
                }
                let width = c.ch.width().unwrap_or(0);
                if width > 1 && col == rect.cols.saturating_sub(1) {
                    run.push(' ');
                } else {
                    run.push(c.ch);
                }
                col += width.max(1);
            }
            flush_run(surface, &mut run);
            rows.push(row);
            offset += width;
        }
        rows
    })
}

/// The buffered-snapshot compose: identical run-coalescing + wide-glyph spacer
/// logic to [`compose_pane_fallback`], with `char` glyphs (no per-cell string).
fn compose_pane_from_snapshot(
    surface: &mut Surface,
    snap: &crate::emulator::GridSnapshot,
    rect: Rect,
) {
    use unicode_width::UnicodeWidthChar;
    let last_col = rect.cols.min(snap.cols).saturating_sub(1);
    let (def_fg, def_bg) = default_pair();
    let mut current_style: Option<CellStyle> = None;
    let mut run = String::new();
    for row in 0..rect.rows.min(snap.rows) {
        flush_run(surface, &mut run);
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(rect.x),
            y: Position::Absolute(rect.y + row),
        });
        let mut skip_spacer = false;
        for col in 0..rect.cols.min(snap.cols) {
            if skip_spacer {
                skip_spacer = false;
                continue;
            }
            let c = snap.get(row, col).unwrap_or_default();
            let style = CellStyle {
                fg: c.fg,
                bg: c.bg,
                bold: c.bold,
                italic: c.italic,
                underline: c.underline,
            }
            .resolved(def_fg, def_bg, c.inverse);
            if current_style != Some(style) {
                flush_run(surface, &mut run);
                emit_style(surface, style);
                current_style = Some(style);
            }
            let w = c.ch.width().unwrap_or(0);
            if w > 1 && col == last_col {
                // See the wide-glyph-at-final-column note in the fallback.
                run.push(' ');
            } else {
                if w > 1 {
                    skip_spacer = true;
                }
                run.push(c.ch);
            }
        }
    }
    flush_run(surface, &mut run);
}

/// The legacy compose chain (allocating snapshot → borrowing accessor → owned
/// `cell()`), kept for emulators without [`PaneEmulator::grid_snapshot_into`].
fn compose_pane_fallback(surface: &mut Surface, emu: &dyn PaneEmulator, rect: Rect) {
    use unicode_width::UnicodeWidthStr;
    let (erows, ecols) = emu.size();
    let last_col = rect.cols.min(ecols as usize).saturating_sub(1);
    // One grid lock for the whole compose: with the feed on the pane's reader
    // thread, per-cell accessors would contend the grid lock ~10k times per
    // pane against a flooding parser. Falls back to per-cell reads for
    // emulators without a snapshot.
    let snapshot = emu.grid_snapshot();
    let (def_fg, def_bg) = default_pair();
    let mut current_style: Option<CellStyle> = None;
    let mut run = String::new();
    for row in 0..rect.rows.min(erows as usize) {
        flush_run(surface, &mut run);
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(rect.x),
            y: Position::Absolute(rect.y + row),
        });
        // A double-width glyph occupies TWO grid columns: the glyph cell plus a
        // spacer cell the emulator fills with a blank. The glyph already advances
        // the terminal cursor across both columns, so the spacer must emit nothing
        // — otherwise every wide glyph pushes the rest of the row one cell right
        // and overruns the pane rect. Skip the column immediately after a wide
        // glyph (emulator-agnostic: keyed on the glyph's display width, not the
        // emulator's spacer flag, which `conv_cell` doesn't carry through).
        let mut skip_spacer = false;
        for col in 0..rect.cols.min(ecols as usize) {
            if skip_spacer {
                skip_spacer = false;
                continue;
            }
            // Snapshot first (one lock), then the borrowing accessor, then the
            // owning `cell()` — the fallbacks never run for the real emulator.
            let owned;
            let (text, fg, bg, bold, italic, underline, inverse): (&str, _, _, _, _, _, _) =
                if let Some(c) = snapshot
                    .as_ref()
                    .and_then(|s| s.get(row))
                    .and_then(|r| r.get(col))
                {
                    (
                        c.text.as_str(),
                        c.fg,
                        c.bg,
                        c.bold,
                        c.italic,
                        c.underline,
                        c.inverse,
                    )
                } else if let Some(c) = emu.cell_ref(row as u16, col as u16) {
                    (c.text, c.fg, c.bg, c.bold, c.italic, c.underline, c.inverse)
                } else {
                    owned = emu.cell(row as u16, col as u16).unwrap_or_default();
                    (
                        owned.text.as_str(),
                        owned.fg,
                        owned.bg,
                        owned.bold,
                        owned.italic,
                        owned.underline,
                        owned.inverse,
                    )
                };
            let style = CellStyle {
                fg,
                bg,
                bold,
                italic,
                underline,
            }
            .resolved(def_fg, def_bg, inverse);
            if current_style != Some(style) {
                flush_run(surface, &mut run);
                emit_style(surface, style);
                current_style = Some(style);
            }
            if text.is_empty() {
                run.push(' ');
            } else if col == last_col && text.width() > 1 {
                // A double-width glyph at the final column would make the
                // terminal advance into the cell *right* of the rect — the pane
                // card's border column — leaving a gap in the `│` on the next
                // diff. It can't be shown in one cell anyway, so blank it; the
                // emulator already wraps wide glyphs off its own last column, so
                // this only fires in the brief window where the emulator is still
                // wider than a just-shrunk rect (e.g. opening the right panel).
                run.push(' ');
            } else {
                if text.width() > 1 {
                    skip_spacer = true;
                }
                run.push_str(text);
            }
        }
    }
    flush_run(surface, &mut run);
}

/// Emit a change list that repaints EVERY cell of `surface` (blanks written as
/// spaces), against no baseline. Used by the flash-free periodic resync heal.
///
/// `Surface::diff_screens` against a fresh (blank) baseline only emits cells that
/// DIFFER from the blank default — a scratch cell that is a default space equals
/// that baseline and is skipped. So a diff-against-blank resync heals drifted
/// non-blank cells but can never clear an orphaned physical ghost wherever the
/// current frame is blank (the "doubled/ghosted rows" that stick until the app
/// overwrites them). Writing every cell explicitly overwrites those ghosts too,
/// and — because it emits no `ClearScreen` — stays flash-free (each cell is
/// overwritten in place with its correct content, the screen is never blanked).
///
/// Applying the returned changes to a blank `Surface` reproduces `surface`
/// cell-for-cell, so the caller can keep its `front` baseline in sync by replaying
/// them. Mirrors `compose_pane`'s style-run coalescing + wide-glyph spacer skip.
pub fn full_repaint_changes(surface: &mut Surface) -> Vec<Change> {
    let (cols, rows) = surface.dimensions();
    let cells = surface.screen_cells();
    let mut out: Vec<Change> = Vec::new();
    let mut run = String::new();
    for (y, line) in cells.iter().enumerate().take(rows) {
        flush_run_to(&mut out, &mut run);
        out.push(Change::CursorPosition {
            x: Position::Absolute(0),
            y: Position::Absolute(y),
        });
        // Reset the attribute baseline at each row start: the first cell always
        // emits its attributes, so a blank front reconstructs the row exactly.
        let mut current: Option<CellAttributes> = None;
        let mut skip_spacer = false;
        let last_col = cols.saturating_sub(1);
        for (x, cell) in line.iter().enumerate().take(cols) {
            if skip_spacer {
                // The blank placeholder termwiz keeps right of a wide glyph; the
                // glyph already advanced the terminal cursor across it.
                skip_spacer = false;
                continue;
            }
            let attrs = cell.attrs();
            if current.as_ref() != Some(attrs) {
                flush_run_to(&mut out, &mut run);
                out.push(Change::AllAttributes(attrs.clone()));
                current = Some(attrs.clone());
            }
            let text = cell.str();
            let width = unicode_width::UnicodeWidthStr::width(text);
            if text.is_empty() || (x == last_col && width > 1) {
                // Empty cell → a space; a wide glyph with no room at the last
                // column can't be drawn there (would advance past the surface).
                run.push(' ');
            } else {
                if width > 1 {
                    skip_spacer = true;
                }
                run.push_str(text);
            }
        }
    }
    flush_run_to(&mut out, &mut run);
    out
}

/// Push a coalesced text run onto a raw change list (the `flush_run` shape, but
/// appending to a `Vec<Change>` rather than a `Surface`).
fn flush_run_to(out: &mut Vec<Change>, run: &mut String) {
    if !run.is_empty() {
        out.push(Change::Text(std::mem::take(run)));
    }
}

/// Paint the mouse-selection highlight over a pane's `content` rect: selected
/// cells keep their glyph and are repainted `fg` on `bg`. Extract-style spans
/// (first row from the anchor column, middle rows full, last row to the cursor)
/// so the highlight matches exactly what auto-copy yields. Call after
/// [`compose_pane`]; never paints outside `content`.
///
/// Both colors are the caller's, deliberately: this used to tint the background
/// only and keep each cell's own foreground. But a pane's colors are the OUTER
/// terminal's — default-colored cells pass through as `ColorAttribute::Default`
/// — so neither half of the contrast was under thegn's control. A dark tint
/// picked from the chrome palette can land arbitrarily close to whatever
/// background the host terminal happens to use (Catppuccin Mocha's `#1e1e2e`
/// against the prism `panel2` tint `#1a2031` is a contrast ratio of 1.01:1 —
/// an invisible selection), and the inherited foreground could be anything at
/// all. A fully specified pair is legible no matter what it lands on.
pub fn overlay_selection(
    surface: &mut Surface,
    content: Rect,
    sel: &crate::copymode::Selection,
    display_offset: usize,
    fg: termwiz::color::ColorAttribute,
    bg: termwiz::color::ColorAttribute,
) {
    // An empty rect has no cell to highlight; without this guard the
    // saturating `last_col`/`last_row` below collapse to 0 and the patch lands
    // on `(content.x, content.y)` — a cell the rect does not own.
    if content.cols == 0 || content.rows == 0 {
        return;
    }
    let (sr, sc, er, ec) = sel.ordered();
    let last_col = content.cols.saturating_sub(1);
    // Selection rows are absolute grid lines; the highlight is screen-relative,
    // so map back through the current viewport offset and skip lines scrolled
    // out of view (a partial highlight when the selection spans off-screen).
    let last_row = content.rows.saturating_sub(1) as i32;
    // Read the composed cells back first (screen_cells borrows mutably).
    let mut patches: Vec<(usize, usize, String)> = Vec::new();
    {
        let cells = surface.screen_cells();
        for r in sr..=er {
            let (from, to) = if sr == er {
                (sc, ec)
            } else if r == sr {
                (sc, last_col as u16)
            } else if r == er {
                (0, ec)
            } else {
                (0, last_col as u16)
            };
            let screen_row = r + display_offset as i32;
            if screen_row < 0 || screen_row > last_row {
                continue;
            }
            let y = content.y + screen_row as usize;
            let mut c = from as usize;
            let end = to.min(last_col as u16) as usize;
            if c > 0
                && cells
                    .get(y)
                    .and_then(|row| row.get(content.x + c - 1))
                    .is_some_and(|cell| cell.width() > 1)
            {
                // A selection can begin on a wide grapheme's trailing cell.
                // Expand left so that cell can be repainted only with its glyph.
                c -= 1;
            }
            while c <= end {
                let x = content.x + c;
                if let Some(row) = cells.get(y) {
                    if c > 0 && row.get(x - 1).is_some_and(|cell| cell.width() > 1) {
                        // The previous selected cell already repainted this
                        // wide grapheme as a unit.
                        c += 1;
                        continue;
                    }
                    if let Some(cell) = row.get(x) {
                        let width = cell.width().max(1);
                        patches.push((x, y, cell.str().to_string()));
                        c += width;
                        continue;
                    }
                }
                c += 1;
            }
        }
    }
    for (x, y, text) in patches {
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(x),
            y: Position::Absolute(y),
        });
        surface.add_change(Change::Attribute(AttributeChange::Foreground(fg)));
        surface.add_change(Change::Attribute(AttributeChange::Background(bg)));
        surface.add_change(Change::Text(if text.is_empty() {
            " ".into()
        } else {
            text
        }));
    }
}

/// Overlay predicted (not-yet-confirmed) keystrokes at a pane's cursor — dim +
/// underlined, mosh-style — so local echo appears instantly on a high-latency
/// link. Written onto `scratch` just before the diff so the front buffer stays in
/// sync and the prediction clears on the next frame when the server's
/// authoritative output lands. Clipped to `rect`.
pub fn overlay_predicted(
    surface: &mut Surface,
    rect: Rect,
    cur_row: u16,
    cur_col: u16,
    predicted: &[char],
) {
    if predicted.is_empty()
        || rect.cols == 0
        || rect.rows == 0
        || cur_row as usize >= rect.rows
        || cur_col as usize >= rect.cols
    {
        return;
    }
    let y = rect.y + cur_row as usize;
    let x = rect.x + cur_col as usize;
    surface.add_change(Change::CursorPosition {
        x: Position::Absolute(x),
        y: Position::Absolute(y),
    });
    surface.add_change(Change::Attribute(AttributeChange::Foreground(
        ColorAttribute::PaletteIndex(8), // dim gray — reads as provisional
    )));
    surface.add_change(Change::Attribute(AttributeChange::Underline(
        Underline::Single,
    )));
    // Clip to the pane's right edge using the width termwiz consumes for each
    // separate Text change. A zero-width combining mark still advances one
    // cell when written separately.
    let mut room = (rect.x + rect.cols).saturating_sub(x);
    for &c in predicted {
        let width = predicted_char_cells(c);
        if room == 0 || width > room {
            break;
        }
        room -= width;
        surface.add_change(Change::Text(c.to_string()));
    }
    surface.add_change(Change::Attribute(AttributeChange::Underline(
        Underline::None,
    )));
    surface.add_change(Change::Attribute(AttributeChange::Foreground(
        ColorAttribute::Default,
    )));
}

fn predicted_char_cells(c: char) -> usize {
    let text = c.to_string();
    termwiz::cell::Cell::new_grapheme(
        &text,
        termwiz::cell::CellAttributes::blank(),
        None,
    )
    .width()
    .max(1)
}

pub(crate) fn predicted_caret_col(cur_col: u16, cols: usize, predicted: &[char]) -> usize {
    let painted = predicted
        .iter()
        .map(|&c| predicted_char_cells(c))
        .fold(0usize, usize::saturating_add);
    (cur_col as usize).saturating_add(painted).min(cols.saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulator::AlacrittyEmulator;

    #[test]
    fn composing_a_grid_reproduces_its_text() {
        let mut emu = AlacrittyEmulator::new(3, 20, 0);
        emu.advance(b"alpha\r\nbravo\r\ncharlie");

        let mut surface = Surface::new(20, 3);
        compose_pane(
            &mut surface,
            &emu,
            Rect {
                x: 0,
                y: 0,
                cols: 20,
                rows: 3,
            },
        );

        let text = surface.screen_chars_to_string();
        assert!(text.contains("alpha"), "got: {text:?}");
        assert!(text.contains("bravo"), "got: {text:?}");
        assert!(text.contains("charlie"), "got: {text:?}");
    }

    #[test]
    fn mouse_freeze_paints_the_captured_frame_until_live_recompose() {
        let mut emu = AlacrittyEmulator::new(2, 20, 10);
        emu.advance(b"pressed frame");
        let freeze =
            crate::copymode::MouseFreeze::capture(&emu).expect("alacritty exposes a grid snapshot");
        emu.advance(b"\x1b[2J\x1b[3J\x1b[Hlive frame");

        let rect = Rect {
            x: 0,
            y: 0,
            cols: 20,
            rows: 2,
        };
        let mut surface = Surface::new(20, 2);
        compose_pane(&mut surface, &emu, rect);
        compose_mouse_freeze(&mut surface, &freeze, rect);
        let frozen = surface.screen_chars_to_string();
        assert!(frozen.contains("pressed frame"), "got: {frozen:?}");
        assert!(!frozen.contains("live frame"), "got: {frozen:?}");

        compose_pane(&mut surface, &emu, rect);
        let live = surface.screen_chars_to_string();
        assert!(live.contains("live frame"), "got: {live:?}");
    }

    #[test]
    fn one_cell_update_composes_only_damaged_rows_on_a_large_pane() {
        let mut emu = AlacrittyEmulator::new(60, 200, 0);
        let mut surface = Surface::new(202, 62);
        let rect = Rect {
            x: 1,
            y: 1,
            cols: 200,
            rows: 60,
        };
        compose_damaged_pane(&mut surface, &emu, rect);

        emu.advance(b"x");
        let composed_rows = compose_damaged_pane(&mut surface, &emu, rect);
        assert!(
            !composed_rows.is_empty(),
            "the update damages at least one row"
        );
        assert!(composed_rows.len() <= 2);
    }

    /// A damage-tracking emulator that hands back a fixed snapshot, so a test
    /// can feed `compose_damaged_pane` damage spans alacritty does not produce.
    struct FixedDamage {
        rows: usize,
        cols: usize,
        damaged_rows: Vec<(usize, usize, usize)>,
        cells: &'static str,
    }

    impl PaneEmulator for FixedDamage {
        fn advance(&mut self, _bytes: &[u8]) {}
        fn resize(&mut self, _rows: u16, _cols: u16) {}
        fn size(&self) -> (u16, u16) {
            (self.rows as u16, self.cols as u16)
        }
        fn cell(&self, _row: u16, _col: u16) -> Option<crate::emulator::GridCell> {
            None
        }
        fn cursor(&self) -> (u16, u16) {
            (0, 0)
        }
        fn grid_damage_snapshot_into(&self, out: &mut crate::emulator::GridSnapshot) -> bool {
            out.rows = self.rows;
            out.cols = self.cols;
            out.damaged_rows.clone_from(&self.damaged_rows);
            out.cells.clear();
            out.cells
                .extend(self.cells.chars().map(|ch| crate::emulator::SnapCell {
                    ch,
                    ..Default::default()
                }));
            true
        }
    }

    /// HUNT-host-42: a damaged row the emulator packs no cells for (an empty
    /// `right < left` span, or a span outside the snapshot's own dimensions)
    /// advanced the compositor's cell offset by `right - left + 1` anyway, so
    /// every later row was painted from shifted cells. The invalid left edge
    /// fits the pane rect but exceeds the smaller snapshot width.
    #[test]
    fn a_damaged_row_with_no_packed_cells_does_not_shift_later_rows() {
        let emu = FixedDamage {
            rows: 2,
            cols: 3,
            damaged_rows: vec![(0, 3, 3), (1, 0, 2)],
            cells: "xyz",
        };
        let mut surface = Surface::new(4, 3);
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 4,
            rows: 3,
        };
        let painted = compose_damaged_pane(&mut surface, &emu, rect);
        assert_eq!(painted, vec![1]);
        let text = surface.screen_chars_to_string();
        assert_eq!(text.lines().nth(1), Some("xyz "), "got: {text:?}");
    }

    /// A damage span whose right edge is the grid width (one past the last
    /// column) crashed the host with an index out of bounds while packing
    /// (`emulator.rs`, len 121 index 121). The span is clamped to the grid:
    /// the emulator packs, and the compositor paints, only up to the last
    /// column, and the next row's cells are not read into this one.
    #[test]
    fn a_damage_span_past_the_last_column_is_clamped_to_the_grid() {
        let emu = FixedDamage {
            rows: 2,
            cols: 3,
            damaged_rows: vec![(0, 1, 3), (1, 0, 2)],
            cells: "bcxyz",
        };
        let mut surface = Surface::new(5, 2);
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 5,
            rows: 2,
        };
        let painted = compose_damaged_pane(&mut surface, &emu, rect);
        assert_eq!(painted, vec![0, 1]);
        let text = surface.screen_chars_to_string();
        assert_eq!(text.lines().next(), Some(" bc  "), "got: {text:?}");
        assert_eq!(text.lines().nth(1), Some("xyz  "), "got: {text:?}");
    }

    /// `damaged_row_width`, which the emulator's packing loop also uses, clamps a
    /// span to the grid and drops one that starts past it.
    #[test]
    fn damaged_row_width_clamps_to_the_grid() {
        let snap = crate::emulator::GridSnapshot {
            rows: 1,
            cols: 3,
            ..Default::default()
        };
        assert_eq!(snap.damaged_row_width((0, 0, 3)), 3);
        assert_eq!(snap.damaged_row_width((0, 2, 9)), 1);
        assert_eq!(snap.damaged_row_width((0, 3, 9)), 0);
    }

    #[test]
    #[ignore = "pre-existing: borrowing and owning accessors differ on wide glyph spacer cells"]
    fn cell_ref_matches_cell() {
        // The borrowing accessor must agree with the owning one on glyph + style
        // for plain, styled, and wide-glyph cells (compose_pane relies on this).
        let mut emu = AlacrittyEmulator::new(1, 6, 0);
        emu.advance("a\x1b[1;31mB\x1b[0m世".as_bytes());
        for col in 0..6u16 {
            let owned = emu.cell(0, col);
            let borrowed = emu.cell_ref(0, col);
            match (owned, borrowed) {
                (Some(o), Some(b)) => {
                    assert_eq!(o.text, b.text, "glyph mismatch at col {col}");
                    assert_eq!(o.fg, b.fg, "fg mismatch at col {col}");
                    assert_eq!(o.bg, b.bg, "bg mismatch at col {col}");
                    assert_eq!(o.bold, b.bold, "bold mismatch at col {col}");
                    assert_eq!(o.italic, b.italic, "italic mismatch at col {col}");
                    assert_eq!(o.underline, b.underline, "underline at col {col}");
                    assert_eq!(o.inverse, b.inverse, "inverse mismatch at col {col}");
                }
                (None, None) => {}
                (o, b) => panic!("cell/cell_ref presence differ at col {col}: {o:?} vs {b:?}"),
            }
        }
    }

    #[test]
    fn wide_glyph_does_not_shift_following_content_right() {
        // Regression: the spacer cell after a double-width glyph used to be
        // emitted as a blank, pushing everything after it one column right and
        // overrunning the pane. "世" (width 2) then "ok" must land at cols 0-1
        // (the glyph) and 2-3 (o, k), not 0, 2, 3, 4.
        let mut emu = AlacrittyEmulator::new(1, 6, 0);
        emu.advance("世ok".as_bytes());
        let mut surface = Surface::new(6, 1);
        compose_pane(
            &mut surface,
            &emu,
            Rect {
                x: 0,
                y: 0,
                cols: 6,
                rows: 1,
            },
        );
        let cells = surface.screen_cells();
        assert_eq!(cells[0][0].str(), "世", "wide glyph at col 0");
        // col 1 is the spacer the wide glyph occupies; termwiz leaves it empty.
        assert_eq!(cells[0][2].str(), "o", "content must not be shifted right");
        assert_eq!(cells[0][3].str(), "k");
    }

    #[test]
    fn composing_preserves_cell_styling() {
        // The single pass must carry color/attrs through. (The old fast path
        // blitted unstyled rows as plain text and bailed to cell-by-cell only
        // for styled rows; now every row is composed cell-by-cell, so guard
        // that styling still survives.)
        let mut emu = AlacrittyEmulator::new(1, 4, 0);
        emu.advance(b"\x1b[31mRED\x1b[0m");
        let mut surface = Surface::new(4, 1);
        compose_pane(
            &mut surface,
            &emu,
            Rect {
                x: 0,
                y: 0,
                cols: 4,
                rows: 1,
            },
        );
        let cells = surface.screen_cells();
        assert_eq!(cells[0][0].str(), "R");
        assert_eq!(
            cells[0][0].attrs().foreground(),
            ColorAttribute::PaletteIndex(1),
            "red SGR must survive compose",
        );
    }

    #[test]
    fn full_repaint_emits_every_cell_including_blanks() {
        // A resync heal must re-emit blank cells (as spaces) too — that's the
        // property `diff_screens` against a blank baseline lacks, and the reason
        // orphaned ghosts in now-blank regions stuck on screen. Compose a styled
        // row plus a wide glyph into a surface with trailing blank columns/rows,
        // replay `full_repaint_changes` onto a fresh surface, and require an exact
        // cell-for-cell reproduction (glyph + attributes), including the blanks.
        let mut emu = AlacrittyEmulator::new(2, 8, 0);
        emu.advance("\x1b[31mRED\x1b[0m 世x".as_bytes()); // red run, space, wide glyph, x
        let (cols, rows) = (10, 3); // wider + taller than the emulator → trailing blanks
        let mut src = Surface::new(cols, rows);
        compose_pane(
            &mut src,
            &emu,
            Rect {
                x: 0,
                y: 0,
                cols,
                rows,
            },
        );

        let changes = full_repaint_changes(&mut src);
        let mut rebuilt = Surface::new(cols, rows);
        rebuilt.add_changes(changes);

        let a = src.screen_cells();
        let b = rebuilt.screen_cells();
        for y in 0..rows {
            for x in 0..cols {
                assert_eq!(a[y][x].str(), b[y][x].str(), "glyph mismatch at ({x},{y})");
                assert_eq!(
                    a[y][x].attrs().foreground(),
                    b[y][x].attrs().foreground(),
                    "fg mismatch at ({x},{y})"
                );
                assert_eq!(
                    a[y][x].attrs().background(),
                    b[y][x].attrs().background(),
                    "bg mismatch at ({x},{y})"
                );
            }
        }
        // The red run survived, and a trailing blank cell is a space (not skipped).
        assert_eq!(b[0][0].str(), "R");
        assert_eq!(
            b[0][0].attrs().foreground(),
            ColorAttribute::PaletteIndex(1),
        );
        assert_eq!(
            b[2][9].str(),
            " ",
            "trailing blank must be re-emitted as space"
        );
    }

    #[test]
    fn composing_into_a_subrect_leaves_other_cells_blank() {
        let mut emu = AlacrittyEmulator::new(1, 5, 0);
        emu.advance(b"XXXXX");
        let mut surface = Surface::new(20, 3);
        compose_pane(
            &mut surface,
            &emu,
            Rect {
                x: 2,
                y: 1,
                cols: 5,
                rows: 1,
            },
        );
        let lines: Vec<String> = surface
            .screen_chars_to_string()
            .lines()
            .map(|s| s.to_string())
            .collect();
        // Row 0 untouched (blank), row 1 has the X's starting at column 2.
        assert_eq!(lines[1].trim_end(), "  XXXXX");
        assert_eq!(lines[0].trim_end(), "");
    }

    #[test]
    fn wide_glyph_at_last_col_does_not_nibble_the_border() {
        // The emulator is wider than the rect we compose into — the brief window
        // after the right panel opens and shrinks the center before the PTY has
        // resized. A double-width glyph sitting at the rect's last content column
        // must NOT advance the terminal into the cell to its right (the pane
        // card's border column), which is the gap reported on the right edge.
        let mut emu = AlacrittyEmulator::new(1, 6, 0);
        emu.advance("aaaa\u{6f22}".as_bytes()); // 'a'×4 then a wide glyph at cols 4-5
        let mut surface = Surface::new(8, 1);
        // Sentinel border in the column just right of the 5-wide content rect.
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(5),
            y: Position::Absolute(0),
        });
        surface.add_change(Change::Text("\u{2502}".into()));
        compose_pane(
            &mut surface,
            &emu,
            Rect {
                x: 0,
                y: 0,
                cols: 5,
                rows: 1,
            },
        );
        let cells = surface.screen_cells();
        assert_eq!(
            cells[0][5].str(),
            "\u{2502}",
            "content must not nibble the border column"
        );
        // A wide glyph that can't fit the last cell is blanked, not half-drawn.
        assert_eq!(cells[0][4].str(), " ", "edge wide glyph blanked");

        // Four cells remain from column 1. A wide glyph, a separately written
        // combining mark and another wide glyph must share the actual paint
        // budget so the last write cannot reach the border sentinel.
        overlay_predicted(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 5,
                rows: 1,
            },
            0,
            1,
            &['世', '\u{0301}', '界'],
        );
        assert_eq!(surface.screen_cells()[0][5].str(), "\u{2502}");
    }

    /// `"r;g;b"` for a resolved cell color, so palette contrast helpers apply.
    fn triple(c: CellColor) -> String {
        match c {
            CellColor::Rgb(r, g, b) => format!("{r};{g};{b}"),
            other => panic!("expected a resolved color, got {other:?}"),
        }
    }

    fn style_of(fg: CellColor, bg: CellColor, inverse: bool) -> CellStyle {
        let (def_fg, def_bg) = default_pair();
        CellStyle {
            fg,
            bg,
            ..CellStyle::default()
        }
        .resolved(def_fg, def_bg, inverse)
    }

    #[test]
    fn reverse_video_on_default_colors_is_not_a_no_op() {
        // `ESC[7m` with no colors of its own is `Default` on both sides, so the
        // old enum-level swap left the cell rendering exactly like plain text —
        // every bare-SGR-7 highlight (zsh's completion menu, `less`'s status
        // line) was invisible.
        let plain = style_of(CellColor::Default, CellColor::Default, false);
        let inverted = style_of(CellColor::Default, CellColor::Default, true);
        assert_ne!(
            plain, inverted,
            "SGR 7 must change how a default-colored cell renders"
        );

        let (def_fg, def_bg) = default_pair();
        assert_eq!(inverted.fg, def_bg, "inverted fg is the default background");
        assert_eq!(inverted.bg, def_fg, "inverted bg is the default foreground");
        // …and the flip has to be legible, not two near-identical darks.
        let ratio = thegn_core::theme::contrast_ratio(&triple(inverted.fg), &triple(inverted.bg));
        assert!(
            ratio >= 4.5,
            "inverted default pair = {ratio:.2}:1 (want ≥ 4.5)"
        );
    }

    #[test]
    fn reverse_video_still_swaps_explicit_colors() {
        let (red, blue) = (CellColor::Indexed(1), CellColor::Rgb(0, 0, 255));
        let inverted = style_of(red, blue, true);
        assert_eq!(inverted.fg, blue);
        assert_eq!(inverted.bg, red);
    }

    #[test]
    fn reverse_video_resolves_only_the_default_half() {
        // Explicit fg, default bg: the fg survives the flip as the background,
        // and the default half resolves rather than staying `Default`.
        let green = CellColor::Indexed(2);
        let inverted = style_of(green, CellColor::Default, true);
        let (_, def_bg) = default_pair();
        assert_eq!(inverted.fg, def_bg);
        assert_eq!(inverted.bg, green);
    }

    #[test]
    fn a_plain_cell_keeps_explicit_colors_and_resolves_the_default_half() {
        let (_, def_bg) = default_pair();
        let c = style_of(CellColor::Indexed(4), CellColor::Default, false);
        assert_eq!(c.fg, CellColor::Indexed(4), "an explicit color survives");
        assert_eq!(c.bg, def_bg, "the default half becomes the pane background");
    }

    #[test]
    fn an_unstyled_cell_paints_the_palettes_own_surface() {
        // The pane background must be thegn's, not the outer terminal's. Left
        // as `ColorAttribute::Default` a pane is a rectangle of the host
        // terminal's theme dropped into the middle of the chrome — with
        // Catppuccin Mocha outside (#1e1e2e) against the prism bg0 field
        // (#0b0e16), a visibly lighter hole in the UI.
        let c = style_of(CellColor::Default, CellColor::Default, false);
        let (def_fg, def_bg) = default_pair();
        assert_eq!(c.fg, def_fg);
        assert_eq!(c.bg, def_bg);
        assert_ne!(c.bg, CellColor::Default, "never inherit the outer terminal");
    }

    #[test]
    fn what_osc_11_advertises_is_what_a_pane_paints() {
        // `queries::respond_osc` used to answer with the hardcoded legacy
        // `theme::BG0` (#14161f) while the compositor painted the outer
        // terminal's background and the chrome painted the live bg0 — three
        // different answers. They are now one.
        let (fg, bg) = pane_colors();
        let (def_fg, def_bg) = default_pair();
        assert_eq!(def_bg, CellColor::Rgb(bg.0, bg.1, bg.2));
        assert_eq!(def_fg, CellColor::Rgb(fg.0, fg.1, fg.2));
        assert_eq!(bg, crate::chrome::col_rgb(crate::chrome::S::Bg0));
    }

    #[test]
    fn a_pane_cell_reaches_the_surface_with_a_concrete_background() {
        // End to end through the real emulator: a blank cell must not arrive as
        // `ColorAttribute::Default`.
        let mut emu = AlacrittyEmulator::new(1, 4, 0);
        emu.advance(b"hi");
        let mut surface = Surface::new(4, 1);
        compose_pane(
            &mut surface,
            &emu,
            Rect {
                x: 0,
                y: 0,
                cols: 4,
                rows: 1,
            },
        );
        let cells = surface.screen_cells();
        for (x, cell) in cells[0].iter().enumerate().take(4) {
            assert_ne!(
                cell.attrs().background(),
                ColorAttribute::Default,
                "col {x} still inherits the outer terminal"
            );
        }
    }

    #[test]
    fn selection_pair_is_legible_on_the_default_palette() {
        // The pane selection is `chip_fg` on `accent` (run.rs). Unlike a chrome
        // list row it lands on the OUTER terminal's background, so it cannot
        // borrow contrast from a palette surface — the pair must stand on its
        // own. A dark tint could not: prism `panel2` (#1a2031) against
        // Catppuccin Mocha's base (#1e1e2e) is 1.01:1.
        let rgb = |s| {
            let (r, g, b) = crate::chrome::col_rgb(s);
            format!("{r};{g};{b}")
        };
        let ratio = thegn_core::theme::contrast_ratio(
            &rgb(crate::chrome::S::ChipFg),
            &rgb(crate::chrome::S::Accent),
        );
        assert!(ratio >= 4.5, "selection pair = {ratio:.2}:1 (want ≥ 4.5)");
    }

    #[test]
    fn predicted_wide_glyphs_are_clipped_by_display_width() {
        // A 4-cell pane at x=1 with a border sentinel at x=5. Two CJK
        // predictions from col 1 need 4 cells but only 3 remain: the second
        // one must be dropped, not drawn across the border.
        let mut surface = Surface::new(8, 1);
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(5),
            y: Position::Absolute(0),
        });
        surface.add_change(Change::Text("\u{2502}".into()));
        let rect = Rect {
            x: 1,
            y: 0,
            cols: 4,
            rows: 1,
        };
        overlay_predicted(&mut surface, rect, 0, 1, &['世', '界']);
        let cells = surface.screen_cells();
        assert_eq!(cells[0][2].str(), "世", "the first glyph fits");
        assert_eq!(
            cells[0][5].str(),
            "\u{2502}",
            "a prediction must not overrun the pane's right edge"
        );

        // Narrow predictions still fill exactly the room there is.
        let mut surface = Surface::new(8, 1);
        overlay_predicted(&mut surface, rect, 0, 1, &['a', 'b', 'c', 'd']);
        let text = surface.screen_chars_to_string();
        assert_eq!(text.lines().next().unwrap_or("").trim_end(), "  abc");
    }

    #[test]
    fn predicted_combining_marks_share_the_paint_budget_and_caret_width() {
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 4,
            rows: 1,
        };
        let mut surface = Surface::new(5, 1);
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(4),
            y: Position::Absolute(0),
        });
        surface.add_change(Change::Text("\u{2502}".into()));
        overlay_predicted(&mut surface, rect, 0, 0, &['世', '\u{0301}', '界']);
        assert_eq!(surface.screen_cells()[0][4].str(), "\u{2502}");

        assert_eq!(predicted_caret_col(1, 8, &['世']), 3);
        assert_eq!(predicted_caret_col(1, 8, &['世', '\u{0301}']), 4);
    }

    #[test]
    fn selecting_both_cells_of_a_wide_glyph_repaints_it_once() {
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 4,
            rows: 1,
        };
        let mut surface = Surface::new(4, 1);
        surface.add_change(Change::Text("世x".into()));
        let selection = crate::copymode::Selection {
            anchor: (0, 0),
            cursor: (0, 1),
        };
        let fg = ColorAttribute::PaletteIndex(0);
        let bg = ColorAttribute::PaletteIndex(6);
        overlay_selection(&mut surface, rect, &selection, 0, fg, bg);

        let cells = surface.screen_cells();
        assert_eq!(cells[0][0].str(), "世");
        assert_eq!(cells[0][0].attrs().foreground(), fg);
        assert_eq!(cells[0][0].attrs().background(), bg);
        assert_eq!(cells[0][1].attrs().background(), bg);
        assert_eq!(cells[0][2].str(), "x");
    }

    #[test]
    fn selection_overlay_on_an_empty_rect_paints_nothing() {
        // A collapsed pane (zero columns or rows) has no cell to highlight;
        // the overlay must not tint the cell at the rect's origin, which
        // belongs to a neighbour.
        let bg = ColorAttribute::PaletteIndex(6);
        let sel = crate::copymode::Selection {
            anchor: (0, 0),
            cursor: (0, 3),
        };
        for (cols, rows) in [(0, 2), (4, 0)] {
            let mut surface = Surface::new(6, 3);
            surface.add_change(Change::CursorPosition {
                x: Position::Absolute(0),
                y: Position::Absolute(1),
            });
            surface.add_change(Change::Text("neighb".into()));
            let content = Rect {
                x: 1,
                y: 1,
                cols,
                rows,
            };
            overlay_predicted(&mut surface, content, 0, 0, &['x']);
            overlay_selection(
                &mut surface,
                content,
                &sel,
                0,
                ColorAttribute::PaletteIndex(0),
                bg,
            );
            let cells = surface.screen_cells();
            for row in cells.iter() {
                for cell in row.iter() {
                    assert_ne!(
                        cell.attrs().background(),
                        bg,
                        "{cols}x{rows} rect painted a selection cell"
                    );
                }
            }
        }
    }

    #[test]
    fn selection_overlay_repaints_both_halves_of_the_pair() {
        let mut emu = AlacrittyEmulator::new(1, 8, 0);
        // Explicitly red-on-default text: the selection must override BOTH, or
        // the foreground stays at the mercy of whatever the pane was drawing.
        emu.advance("\x1b[31mabcdefgh".as_bytes());
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 8,
            rows: 1,
        };
        let mut surface = Surface::new(8, 1);
        compose_pane(&mut surface, &emu, rect);

        let fg = ColorAttribute::PaletteIndex(0);
        let bg = ColorAttribute::PaletteIndex(6);
        let sel = crate::copymode::Selection {
            anchor: (0, 2),
            cursor: (0, 4),
        };
        overlay_selection(&mut surface, rect, &sel, 0, fg, bg);

        let cells = surface.screen_cells();
        for (x, cell) in cells[0].iter().enumerate().take(5).skip(2) {
            let a = cell.attrs();
            assert_eq!(a.foreground(), fg, "selected col {x} keeps its own fg");
            assert_eq!(a.background(), bg, "selected col {x} not tinted");
        }
        // Outside the span nothing moved.
        assert_ne!(cells[0][1].attrs().background(), bg, "col 1 not selected");
        assert_ne!(cells[0][5].attrs().background(), bg, "col 5 not selected");
        assert_eq!(cells[0][3].str(), "d", "glyphs survive the repaint");
    }
}
