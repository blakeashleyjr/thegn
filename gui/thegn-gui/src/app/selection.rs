//! Selecting terminal text with the pointer, and copying it.
//!
//! The selection itself lives in the pane's emulator (anchors are absolute
//! lines, so it survives output and scrolling, and the emulator expands words
//! and lines and joins soft-wrapped rows when it produces the text). This
//! module decides *what a press, drag and release mean*:
//!
//! - single press starts a simple selection; double selects a word; triple a
//!   logical line; Alt+press a block; Shift+press extends the current one;
//! - a press the running program owns (mouse reporting on, no Shift) never
//!   gets here: `press_route` sends it to the program;
//! - a drag past the pane's top or bottom edge scrolls while it is held,
//!   from a timer that exists only during such a drag;
//! - release copies when `App::copy_on_select` is set.
//!
//! The pure parts — click counting, the kind a press selects, the cell under
//! the pointer, the autoscroll speed and the conversion of an absolute range
//! to the viewport cells the renderer paints — are plain functions, tested
//! below.

use std::ops::RangeInclusive;
use std::time::Duration;

use thegn_gfx::pacing::Instant;
use thegn_gfx::{CellRange, Rect};
use thegn_term::emulator::PaneEmulator;
use thegn_term::input::Mods;
use thegn_term::rich::{CellFlags, RichSnapshot};
use thegn_term::select::{CellSide, SelectionKind, SelectionRange};
use thegn_ui_core::PaneId;

use super::{App, Drag, Effect};

/// Two presses count as a double click inside this window and one cell.
pub const MULTI_CLICK: Duration = Duration::from_millis(400);
/// How often a drag past the edge scrolls.
pub const AUTOSCROLL_TICK: Duration = Duration::from_millis(50);
/// The fastest autoscroll, lines per tick.
const AUTOSCROLL_MAX: i32 = 5;

/// Counts rapid presses on one cell: 1 (simple), 2 (word), 3 (line), then
/// back to 1.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClickTracker {
    last: Option<(Instant, (i32, u16), u8)>,
}

impl ClickTracker {
    /// Register a press at `cell` (viewport row, column) at `now`; the click
    /// count it completes.
    pub fn register(&mut self, now: Instant, cell: (i32, u16)) -> u8 {
        let n = match self.last {
            Some((t, c, n)) if c == cell && now.duration_since(t) <= MULTI_CLICK => n % 3 + 1,
            _ => 1,
        };
        self.last = Some((now, cell, n));
        n
    }
}

/// The selection a press of `count` clicks starts. Alt makes a single press a
/// rectangle.
pub fn kind_for(count: u8, alt: bool) -> SelectionKind {
    match count {
        2 => SelectionKind::Semantic,
        3 => SelectionKind::Lines,
        _ if alt => SelectionKind::Block,
        _ => SelectionKind::Simple,
    }
}

/// A pointer position as the emulator wants it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellHit {
    /// Viewport row; `-1` above the grid and `rows` below it (a drag past
    /// the edge), never further.
    pub row: i32,
    /// Column, clamped into the grid.
    pub col: u16,
    /// Which half of the cell the pointer is over.
    pub side: CellSide,
}

/// The cell under physical `(x, y)` for a grid whose top-left is `origin`.
pub fn locate(
    x: f32,
    y: f32,
    origin: (f32, f32),
    cell: (f32, f32),
    rows: u16,
    cols: u16,
) -> CellHit {
    let fx = (x - origin.0) / cell.0.max(1.0);
    let fy = (y - origin.1) / cell.1.max(1.0);
    let last = f32::from(cols.saturating_sub(1));
    let col = fx.floor().clamp(0.0, last) as u16;
    let row = (fy.floor().clamp(-1.0, f32::from(rows)) as i32).clamp(-1, i32::from(rows));
    let right_half = fx >= 0.0 && fx - fx.floor() >= 0.5;
    let side = if fx >= f32::from(cols) || right_half {
        CellSide::Right
    } else {
        CellSide::Left
    };
    CellHit { row, col, side }
}

/// Lines to scroll per tick while a drag is outside `top..bottom`: positive
/// scrolls back into history (the pointer is above), negative forward, 0 when
/// inside. Faster the farther out the pointer is.
pub fn autoscroll_lines(y: f32, top: f32, bottom: f32, cell_h: f32) -> i32 {
    let step = |d: f32| (1 + (d / cell_h.max(1.0)) as i32).clamp(1, AUTOSCROLL_MAX);
    if y < top {
        step(top - y)
    } else if y >= bottom {
        -step(y - bottom)
    } else {
        0
    }
}

/// Viewport cell ranges for a per-line column function over `rows` rows of a
/// view scrolled `offset` lines back.
fn ranges(
    rows: u16,
    cols: u16,
    offset: usize,
    f: impl Fn(i32) -> Option<RangeInclusive<u16>>,
) -> Vec<CellRange> {
    (0..rows)
        .filter_map(|row| {
            let line = i32::from(row) - offset as i32;
            f(line).filter(|c| *c.start() < cols).map(|c| CellRange {
                row,
                start: *c.start(),
                end: (*c.end() + 1).min(cols),
            })
        })
        .collect()
}

/// The cells of `sel` visible in a `rows × cols` view scrolled `offset` back.
pub fn selection_cells(
    sel: &SelectionRange,
    rows: u16,
    cols: u16,
    offset: usize,
) -> Vec<CellRange> {
    ranges(rows, cols, offset, |line| sel.cols_on_line(line, cols))
}

/// The cells of search match `m` visible in the same view.
pub fn match_cells(
    m: &thegn_term::select::SearchMatch,
    rows: u16,
    cols: u16,
    offset: usize,
) -> Vec<CellRange> {
    ranges(rows, cols, offset, |line| m.cols_on_line(line, cols))
}

/// The text of the displayed screen: trailing blanks trimmed, soft-wrapped
/// rows joined without a newline, a wide glyph once, combining marks kept.
pub fn snapshot_text(snap: &RichSnapshot) -> String {
    let mut out = String::new();
    for row in 0..snap.rows {
        let cells = snap.row(row);
        let mut line = String::new();
        for (col, c) in cells.iter().enumerate() {
            if c.flags.contains(CellFlags::WIDE_SPACER)
                || c.flags.contains(CellFlags::LEADING_WIDE_SPACER)
            {
                continue;
            }
            line.push(if c.ch.is_control() { ' ' } else { c.ch });
            line.extend(snap.marks(row, col).iter());
        }
        let wrapped = cells
            .last()
            .is_some_and(|c| c.flags.contains(CellFlags::WRAPLINE));
        if wrapped {
            out.push_str(&line);
        } else {
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    let trimmed = out.trim_end_matches('\n').len();
    out.truncate(trimmed);
    out
}

/// The cell size a pane was last drawn at, written by the view (an
/// observer's grid may be scaled to fit its pane, so the app's own cell size
/// is not what the pointer must be mapped with) and read by pointer code.
/// Two `f32`s in one atomic: the view holds `&App`.
#[derive(Debug, Default)]
pub struct DrawnCell(std::sync::atomic::AtomicU64);

impl DrawnCell {
    /// The last drawn cell `(w, h)`; `None` before the first draw.
    pub fn get(&self) -> Option<(f32, f32)> {
        let v = self.0.load(std::sync::atomic::Ordering::Relaxed);
        (v != 0).then(|| (f32::from_bits((v >> 32) as u32), f32::from_bits(v as u32)))
    }

    /// Record the cell the pane was drawn with.
    pub fn set(&self, cell: (f32, f32)) {
        let v = (u64::from(cell.0.to_bits()) << 32) | u64::from(cell.1.to_bits());
        self.0.store(v, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Per-pane selection state (the selection itself is the emulator's).
#[derive(Debug, Default)]
pub struct SelState {
    /// A selection was started and not cleared.
    pub active: bool,
    clicks: ClickTracker,
    count: u8,
    press: Option<(i32, u16)>,
    moved: bool,
}

impl App {
    /// `(content, cell, rows, cols)` of a pane's grid, with the cell size it
    /// was last drawn at (an observer's grid may be scaled to fit).
    pub(super) fn grid_geometry(&self, id: PaneId) -> Option<(Rect, (f32, f32), u16, u16)> {
        let content = self.content_of(id)?;
        let p = self.panes.get(&id)?;
        let (rows, cols) = p.term.size();
        let cell = p.drawn_cell.get().unwrap_or(self.cell);
        Some((content, (cell.0.max(1.0), cell.1.max(1.0)), rows, cols))
    }

    fn locate_in(&self, id: PaneId, x: f32, y: f32) -> Option<CellHit> {
        let (content, cell, rows, cols) = self.grid_geometry(id)?;
        Some(locate(x, y, (content.x, content.y), cell, rows, cols))
    }

    fn damage_selection(&mut self, id: PaneId) {
        self.damage.panes.insert(id);
        self.urgent = true;
    }

    /// A press the client owns, inside pane `id`: start (or extend) a selection.
    pub(super) fn select_press(&mut self, id: PaneId, x: f32, y: f32) {
        let Some(hit) = self.locate_in(id, x, y) else {
            return;
        };
        let (shift, alt) = (
            self.mods.contains(Mods::SHIFT),
            self.mods.contains(Mods::ALT),
        );
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let extend = shift && p.sel.active;
        {
            let mut emu = p.term.lock();
            if extend {
                emu.selection_update(hit.row, hit.col, hit.side);
            } else {
                let count = p.sel.clicks.register(self.now, (hit.row, hit.col));
                p.sel.count = count;
                emu.selection_start(kind_for(count, alt), hit.row, hit.col, hit.side);
                p.sel.press = Some((hit.row, hit.col));
            }
        }
        p.term.republish();
        if !extend {
            p.sel.moved = false;
        }
        p.sel.active = true;
        self.damage_selection(id);
    }

    /// The pointer moved with the primary button held after a local press.
    pub(super) fn select_drag(&mut self, id: PaneId, x: f32, y: f32) {
        let Some(hit) = self.locate_in(id, x, y) else {
            return;
        };
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        if p.sel.press != Some((hit.row, hit.col)) {
            p.sel.moved = true;
        }
        p.term.lock().selection_update(hit.row, hit.col, hit.side);
        p.term.republish();
        // Past the edge: keep scrolling from a timer until the pointer is back.
        let edge = self.edge_lines(id, y);
        self.autoscroll_due = (edge != 0).then(|| self.now + AUTOSCROLL_TICK);
        self.damage_selection(id);
    }

    /// Lines to autoscroll while the pointer is at `y`: 0 inside the pane, and
    /// 0 when the history has no room to go that way (a timer that scrolls
    /// nothing would only wake the app).
    fn edge_lines(&self, id: PaneId, y: f32) -> i32 {
        let Some((c, cell, _, _)) = self.grid_geometry(id) else {
            return 0;
        };
        let lines = autoscroll_lines(y, c.y, c.y + c.h, cell.1);
        let Some(p) = self.panes.get(&id) else {
            return 0;
        };
        let room = match lines {
            n if n > 0 => p.scrolled < p.term.meta().history_len,
            n if n < 0 => p.scrolled > 0,
            _ => false,
        };
        if room { lines } else { 0 }
    }

    /// The button came up: a click without a drag clears the old selection,
    /// and `copy_on_select` copies a real one.
    pub(super) fn select_release(&mut self, id: PaneId, fx: &mut Vec<Effect>) {
        self.autoscroll_due = None;
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        if !p.sel.moved && p.sel.count <= 1 {
            p.term.lock().selection_clear();
            p.term.republish();
            p.sel.active = false;
            self.damage_selection(id);
            return;
        }
        if self.copy_on_select {
            self.copy_selection(fx);
        }
    }

    /// When the next autoscroll step is due, while a drag is past the edge.
    pub(super) fn autoscroll_deadline(&self) -> Option<Instant> {
        self.autoscroll_due
    }

    /// One autoscroll step.
    pub(super) fn autoscroll_tick(&mut self, now: Instant) {
        if self.autoscroll_due.is_none_or(|d| d > now) {
            return;
        }
        let Some(Drag::Select(id)) = self.drag.clone() else {
            self.autoscroll_due = None;
            return;
        };
        let (x, y) = self.pointer;
        let lines = self.edge_lines(id, y);
        if lines == 0 {
            self.autoscroll_due = None;
            return;
        }
        self.scroll_pane(id, lines);
        self.select_drag(id, x, y);
        self.autoscroll_due = Some(now + AUTOSCROLL_TICK);
    }

    /// Drop the selection of pane `id` (typing, a new search).
    pub(super) fn clear_selection(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        if !p.sel.active {
            return;
        }
        p.term.lock().selection_clear();
        p.term.republish();
        p.sel.active = false;
        self.damage_selection(id);
    }

    /// The selection's text, when there is one.
    pub fn selected_text(&self) -> Option<String> {
        let id = self.input_target_id()?;
        let p = self.panes.get(&id)?;
        p.term.lock().selection_text().filter(|t| !t.is_empty())
    }

    /// Copy the focused pane's selection to the clipboard.
    pub(super) fn copy_selection(&mut self, fx: &mut Vec<Effect>) {
        match self.selected_text() {
            Some(text) => self.put_on_clipboard(text, "selection", fx),
            None => {
                self.notice = Some("nothing selected".into());
                self.damage.statusbar = true;
                self.urgent = true;
            }
        }
    }

    /// Copy the focused pane's visible screen (the TUI's `copy-pane`).
    pub(super) fn copy_pane(&mut self, fx: &mut Vec<Effect>) {
        let Some(id) = self.input_target_id() else {
            return;
        };
        let Some(p) = self.panes.get(&id) else { return };
        let mut snap = RichSnapshot::default();
        p.term.snapshot_full(&mut snap);
        self.put_on_clipboard(snapshot_text(&snap), "screen", fx);
    }

    fn put_on_clipboard(&mut self, text: String, what: &str, fx: &mut Vec<Effect>) {
        self.notice = Some(format!(
            "copied {what}: {} characters",
            text.chars().count()
        ));
        self.damage.statusbar = true;
        self.urgent = true;
        fx.push(Effect::WriteClipboard(text));
    }
}

#[cfg(test)]
mod tests;
