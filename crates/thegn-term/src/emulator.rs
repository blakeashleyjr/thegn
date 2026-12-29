//! The pane terminal-emulator seam.
//!
//! A `PaneEmulator` turns a PTY byte stream into a readable grid of styled
//! cells. The compositor reads that grid to paint the focused pane; background
//! panes still `advance()` (drain-without-render) so a backgrounded agent keeps
//! progressing.
//!
//! The only impl is [`AlacrittyEmulator`] (`alacritty_terminal`). It is
//! intentionally behind a trait: image-protocol support (sixel/kitty) via an
//! escape-interception passthrough layer, or a `wezterm-term` git dep (unpublished
//! on crates.io), can swap in without touching the compositor.

use alacritty_terminal::event::{Event as AlacrittyEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{self, Timeout};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::damage::Damage;
use crate::events::{ClipboardKind, EventQueue, OscScanner, TermEvent};
use crate::modes::{CursorStyle, KittyFlags};
use crate::rich::RichSnapshot;
use crate::select::{
    AbsPoint, CellSide, SearchDirection, SearchError, SearchMatch, SelectionKind, SelectionRange,
};

mod ext;

/// The synchronized-update (`CSI ? 2026 h`) deadline the escape parser arms.
///
/// vte's default handler stamps it with `std::time::Instant::now()`, which
/// panics at runtime on wasm32-unknown-unknown — any pane printing a
/// synchronized update would abort a browser client. `web_time::Instant` is
/// `std::time::Instant` itself on native targets and a `performance.now()`
/// clock in the browser, so behaviour is unchanged everywhere else.
#[derive(Debug, Default)]
pub struct SyncTimeout {
    deadline: Option<web_time::Instant>,
}

impl SyncTimeout {
    /// When the pending synchronized update expires, if one is open.
    pub fn deadline(&self) -> Option<web_time::Instant> {
        self.deadline
    }
}

impl Timeout for SyncTimeout {
    fn set_timeout(&mut self, duration: Duration) {
        self.deadline = Some(web_time::Instant::now() + duration);
    }

    fn clear_timeout(&mut self) {
        self.deadline = None;
    }

    fn pending_timeout(&self) -> bool {
        self.deadline.is_some()
    }
}

/// The escape parser every emulator here uses (see [`SyncTimeout`]).
type Processor = ansi::Processor<SyncTimeout>;

/// One styled cell, renderer-agnostic.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GridCell {
    /// Cell contents (usually one grapheme; empty == blank).
    pub text: String,
    pub fg: CellColor,
    pub bg: CellColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

/// A borrowing view of a cell — same fields as [`GridCell`] but the glyph is a
/// `&str` into the emulator's own grid instead of an owned `String`. The render
/// hot path (the host's `compositor::compose_pane`) reads every visible cell every
/// frame and only ever appends the glyph to a run buffer, so borrowing here
/// avoids a heap allocation per cell per frame (vt100 stores glyphs inline, so
/// `Cell::contents()` is already a cheap borrow).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellRef<'a> {
    pub text: &'a str,
    pub fg: CellColor,
    pub bg: CellColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

/// A color in terminal terms, normalized away from any one library's enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CellColor {
    #[default]
    Default,
    /// One of the 256 indexed colors.
    Indexed(u8),
    /// A 24-bit truecolor value.
    Rgb(u8, u8, u8),
}

/// A `Copy` cell for the reusable-buffer snapshot path: the glyph is a plain
/// `char`, exactly what `conv_cell` reduces alacritty's cell to before
/// calling `.to_string()` on it. The `String` per cell was ~10k mallocs per
/// 200×50 pane per composed frame — pure overhead, since the compositor only
/// ever appends the glyph to a run buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapCell {
    pub ch: char,
    pub fg: CellColor,
    pub bg: CellColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

impl Default for SnapCell {
    fn default() -> Self {
        SnapCell {
            ch: ' ',
            fg: CellColor::Default,
            bg: CellColor::Default,
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
        }
    }
}

/// A reusable, flat (row-major, `rows × cols`) visible-grid snapshot filled by
/// [`PaneEmulator::grid_snapshot_into`]. The compositor keeps one per thread
/// and refills it each compose — zero steady-state allocation, one grid lock.
#[derive(Debug, Default)]
pub struct GridSnapshot {
    pub rows: usize,
    pub cols: usize,
    pub cells: Vec<SnapCell>,
    /// Visible rows copied by a damage snapshot, stored as `(row, left, right)`.
    /// `cells` stores these rows densely, in this order.
    pub damaged_rows: Vec<(usize, usize, usize)>,
}

/// Drop damage spans that lie outside a `rows × cols` grid and clamp `right`
/// to the last column, so every remaining `(row, left, right)` entry maps to
/// exactly `right - left + 1` copied cells. The compositor advances its cell
/// offset by that width for every entry, so an entry kept without its cells
/// would misalign every later row (THE-3459).
fn retain_in_bounds_damage(
    damaged_rows: &mut Vec<(usize, usize, usize)>,
    rows: usize,
    cols: usize,
) {
    damaged_rows.retain_mut(|(row, left, right)| {
        if *row >= rows || *left >= cols || *right < *left {
            return false;
        }
        *right = (*right).min(cols - 1);
        true
    });
}

/// Filter damage and copy every retained span densely. Keeping filtering and
/// copying in one production helper makes the row/cell offset contract testable.
fn copy_damage_spans(
    damaged_rows: &mut Vec<(usize, usize, usize)>,
    rows: usize,
    cols: usize,
    cells: &mut Vec<SnapCell>,
    mut cell_at: impl FnMut(usize, usize) -> SnapCell,
) {
    retain_in_bounds_damage(damaged_rows, rows, cols);
    for &(row, left, right) in damaged_rows.iter() {
        for col in left..=right {
            cells.push(cell_at(row, col));
        }
    }
}

impl GridSnapshot {
    /// The cell at `(row, col)`, or `None` outside the snapshot's dimensions.
    #[inline]
    pub fn get(&self, row: usize, col: usize) -> Option<SnapCell> {
        (row < self.rows && col < self.cols).then(|| self.cells[row * self.cols + col])
    }

    /// How many cells a damage snapshot packs into `cells` for the damaged row
    /// `(row, left, right)`: none for a row or `left` outside this snapshot's
    /// `rows × cols`, or for an empty span (`right < left`); the whole span
    /// otherwise. The emulator packs with this and the compositor walks `cells`
    /// with it, so a row skipped on either side can never shift the rows after
    /// it.
    #[inline]
    pub fn damaged_row_width(&self, (row, left, right): (usize, usize, usize)) -> usize {
        if row >= self.rows || left >= self.cols || right < left {
            0
        } else {
            // A damage span can reach past the last column (seen live: right == cols after a
            // resize); clamp it to the grid so packing and painting never index past a row.
            right.min(self.cols - 1) - left + 1
        }
    }
}

/// A sink that can feed a pane's grid from OFF the event loop (the pane's
/// reader thread). Owns its own escape parser; exactly one feeder OR the
/// loop-side [`PaneEmulator::advance`] drives a given pane's stream — never
/// both (two parsers on one stream would split escape state).
pub trait FeedSink: Send {
    /// Parse + apply PTY output bytes to the shared grid.
    fn advance(&mut self, bytes: &[u8]);
}

/// A terminal emulator for a single pane.
pub trait PaneEmulator: Send {
    /// Feed PTY output bytes (advances the screen; never renders).
    fn advance(&mut self, bytes: &[u8]);
    /// A handle that feeds this emulator's grid from another thread (the pane
    /// reader), or `None` when the emulator can't share its grid — the pane
    /// then stays loop-fed. See `pane_feed` in the module docs of `pane.rs`.
    fn feeder(&self) -> Option<Box<dyn FeedSink>> {
        None
    }
    /// Resize the screen to `rows` x `cols`.
    fn resize(&mut self, rows: u16, cols: u16);
    /// Current grid size as `(rows, cols)`.
    fn size(&self) -> (u16, u16);
    /// Cell at `(row, col)`, or `None` if out of range.
    fn cell(&self, row: u16, col: u16) -> Option<GridCell>;
    /// Read a cell by absolute grid line (alacritty `Line`: 0 = top of the live
    /// screen, negative = scrollback history), independent of the current
    /// viewport. Copy-mode uses this so a selection can span rows that have
    /// scrolled off screen. Default `None` for emulators without scrollback.
    fn cell_abs(&self, _line: i32, _col: u16) -> Option<GridCell> {
        None
    }
    /// Whether the row at absolute `line` soft-wraps into the next one, and
    /// where its text ends: `Some(cols)` is the number of leading columns that
    /// hold text (one short of the width when a wide glyph did not fit in the
    /// last column and moved to the next row whole). `None` for a row with a
    /// hard line end, or one outside the grid.
    fn row_wrap(&self, _line: i32) -> Option<u16> {
        None
    }
    /// Borrowing view of the cell at `(row, col)` — the allocation-free path the
    /// compositor uses. Defaults to `None`; emulators that can expose the glyph
    /// as a borrow override it (the compositor falls back to [`Self::cell`] when
    /// this returns `None`).
    fn cell_ref(&self, _row: u16, _col: u16) -> Option<CellRef<'_>> {
        None
    }
    /// One-lock bulk read of the visible grid (row-major, `rows × cols`) for
    /// composition. With the feed running on the pane's READER thread, the
    /// per-cell accessors would take (and contend) the grid lock once per cell
    /// — ~10k lock round-trips per pane compose racing a flood's parser. The
    /// snapshot pays one lock + one pass. Default `None` → per-cell path.
    fn grid_snapshot(&self) -> Option<Vec<Vec<GridCell>>> {
        None
    }
    /// Visible cells, each visible row's [`Self::row_wrap`] and the viewport
    /// offset, captured from the same grid state.
    #[allow(clippy::type_complexity)]
    fn grid_snapshot_with_offset(&self) -> Option<(Vec<Vec<GridCell>>, Vec<Option<u16>>, usize)> {
        let offset = self.scrollback();
        self.grid_snapshot().map(|grid| {
            let wraps = (0..grid.len())
                .map(|row| self.row_wrap(row as i32 - offset as i32))
                .collect();
            (grid, wraps, offset)
        })
    }
    /// Zero-alloc variant of [`Self::grid_snapshot`]: refill the caller's
    /// reusable [`GridSnapshot`] buffer and return `true`, or return `false`
    /// (buffer untouched) to send the caller down the allocating fallback
    /// chain. Same one-lock/one-pass contract as `grid_snapshot`, and the
    /// implementation must also latch [`Self::snapshot_cursor`] under that
    /// lock.
    fn grid_snapshot_into(&self, _out: &mut GridSnapshot) -> bool {
        false
    }
    /// Copy only damaged visible rows into `out`, returning false when the
    /// emulator has no damage-aware snapshot implementation.
    fn grid_damage_snapshot_into(&self, _out: &mut GridSnapshot) -> bool {
        false
    }
    /// The OSC window title (OSC 0/2) the app last set, if any. `None` when the
    /// app has set no title, so callers can fall back to a derived name.
    fn title(&self) -> Option<String> {
        None
    }
    /// Cursor position as `(row, col)`.
    fn cursor(&self) -> (u16, u16);
    /// The cursor as of the last [`Self::grid_snapshot`] — the position that
    /// belongs to the cells currently composed into the frame.
    ///
    /// The grid is parsed on the pane's READER thread (`pane_pty::open_pty`),
    /// so it advances between any two lock acquisitions the loop makes. Reading
    /// the live cursor at flush time therefore paints a frame whose content is
    /// from the compose-time snapshot but whose caret is from some later state
    /// — visibly, the caret teleports to where the app is mid-redraw (typically
    /// the start of the next line) and snaps back a frame later. Taking the
    /// cursor inside the snapshot's lock keeps caret and cells consistent.
    ///
    /// Emulators without a snapshot read the grid per cell anyway, so they fall
    /// back to the live cursor.
    fn snapshot_cursor(&self) -> (u16, u16) {
        self.cursor()
    }
    /// Whether the inner application had its cursor visible in the last grid snapshot.
    fn snapshot_cursor_visible(&self) -> bool {
        true
    }
    /// Cursor shape and blink mode as of the last grid snapshot; `None` when
    /// the program left it at the terminal's default.
    fn snapshot_cursor_shape(&self) -> Option<CursorStyle> {
        None
    }
    /// Scroll the viewport up into history by `n` rows (copy-mode / scrollback).
    fn scroll_up(&mut self, _n: usize) {}
    /// Scroll the viewport back down toward the live tail by `n` rows.
    fn scroll_down(&mut self, _n: usize) {}
    /// Jump back to the live tail (offset 0).
    fn scroll_reset(&mut self) {}
    /// The CURRENT SCROLLBACK OFFSET in rows (0 == live tail) — **not** the
    /// amount of history. Despite the name it is how far the view is scrolled
    /// up; use [`Self::history_len`] for how much scrollback exists and
    /// [`Self::display_offset`] for this value under an unambiguous name.
    fn scrollback(&self) -> usize {
        0
    }
    /// The last `max_lines` LOGICAL lines of the primary-screen grid, oldest first:
    /// scrollback above the screen, plus the live screen rows when `include_screen`.
    /// Soft-wrapped rows (alacritty WRAPLINE on the last cell) are joined, wide-char
    /// spacers skipped, trailing spaces trimmed, trailing blank lines dropped.
    /// None when the emulator has no scrollback or the alt screen is active. One lock.
    fn scrollback_text(&self, _max_lines: usize, _include_screen: bool) -> Option<Vec<String>> {
        None
    }
    /// As `scrollback_text`, but stops after observing more than `max_bytes`
    /// of logical text. `Some(Err(n))` reports an observed lower bound when
    /// the copy is too large, without returning a truncated copy.
    fn scrollback_text_bounded(
        &self,
        max_lines: usize,
        include_screen: bool,
        max_bytes: usize,
    ) -> Option<Result<Vec<String>, usize>> {
        self.scrollback_text(max_lines, include_screen)
            .map(|lines| {
                let bytes = lines
                    .iter()
                    .fold(0usize, |total, line| total.saturating_add(line.len()))
                    .saturating_add(lines.len().saturating_sub(1));
                if bytes > max_bytes {
                    Err(bytes)
                } else {
                    Ok(lines)
                }
            })
    }
    /// Logical primary-screen lines for search. Includes soft-wrapped rows even
    /// when the grid has no scrollback; other history consumers retain the
    /// `scrollback_text` fallback signal.
    fn search_text(&self, max_lines: usize) -> Option<Vec<String>> {
        self.scrollback_text(max_lines, true)
    }
    /// As `locate_line`, plus the logical line's top absolute grid line and its
    /// row count (wrapped rows included): `(offset, top_line, rows)`.
    fn locate_line_span(&self, _text: &str, _hint_from_bottom: usize) -> Option<(usize, i32, u16)> {
        None
    }
    /// Display offset (rows scrolled up from the live bottom) that brings the
    /// newest-nearest logical line equal to `text` (trailing spaces trimmed,
    /// soft wraps joined) into view, picking the occurrence whose logical
    /// distance from the bottom is closest to `hint_from_bottom`.
    /// None when the alt screen is active or the line is not in the grid. One
    /// lock.
    #[cfg(test)]
    fn locate_line(&self, text: &str, hint_from_bottom: usize) -> Option<usize> {
        self.locate_line_span(text, hint_from_bottom)
            .map(|(offset, _, _)| offset)
    }
    /// Borrow a visible row as a single plain string when it carries no
    /// styling, else `None`. The compositor composes cell-by-cell (so this is
    /// no longer on its hot path), but it stays as a cheap accessor that tests
    /// use to assert PTY output landed in the grid.
    #[allow(dead_code)]
    fn row_text(&self, _row: u16) -> Option<String> {
        None
    }
    /// DECCKM: when set, arrows/Home/End must be sent SS3-encoded (`ESC O A`).
    fn application_cursor(&self) -> bool {
        false
    }
    /// DECKPAM (`ESC =`): when set, keypad keys are sent SS3-encoded
    /// (`ESC O p` for keypad 0) instead of as the characters on their caps.
    /// Consumed by [`crate::input::TermModes::from_emulator`].
    fn application_keypad(&self) -> bool {
        false
    }
    /// DECTCEM (`CSI ? 25 h/l`): whether the program wants the text cursor
    /// shown. A renderer draws no caret while this is `false`. Default `true`
    /// for emulators that do not track the mode.
    fn cursor_visible(&self) -> bool {
        true
    }
    /// Alternate-screen active (a full-screen TUI). Predictive echo never fires
    /// here. Default `false` for non-alacritty emulators.
    fn alt_screen(&self) -> bool {
        false
    }
    /// Bracketed paste: when set, pastes are wrapped in `ESC[200~ … ESC[201~`.
    fn bracketed_paste(&self) -> bool {
        false
    }
    /// The mouse reporting the app requested: `(mode, SGR encoding?)`. The
    /// host forwards matching mouse events into the pane instead of using
    /// them for its own selection (hold Shift to force host selection).
    fn mouse_mode(&self) -> (MouseMode, bool) {
        (MouseMode::None, false)
    }
    /// DECSET 1005 UTF-8 mouse encoding.
    fn utf8_mouse(&self) -> bool {
        false
    }

    // ---- Fidelity API for the GPU client -------------------------------
    //
    // Everything below is additive and defaulted, so emulators that predate it
    // (the host's inert one) keep compiling and report "unsupported" values.

    /// Full-fidelity variant of [`Self::grid_snapshot_into`]: refill `out` with
    /// every attribute the grid stores (see [`RichCell`](crate::rich::RichCell)),
    /// the hyperlink and combining-mark side tables, the display offset, the
    /// history length and the cursor, all under ONE grid lock. Also latches
    /// [`Self::snapshot_cursor`]. `false` (buffer untouched) when unsupported.
    fn rich_snapshot_into(&self, _out: &mut RichSnapshot) -> bool {
        false
    }
    /// [`Self::take_damage_into`] then [`Self::rich_snapshot_into`] under one
    /// grid lock, so the damage can never describe a newer grid than the
    /// snapshot. The default calls the two in that order, which is also safe
    /// (see [`Damage`]) but not atomic.
    fn rich_snapshot_damage_into(&mut self, out: &mut RichSnapshot, damage: &mut Damage) -> bool {
        self.take_damage_into(damage);
        self.rich_snapshot_into(out)
    }
    /// Report and reset what changed since the last call. Default: `Full`
    /// every time (an emulator that cannot track damage always repaints).
    fn take_damage_into(&mut self, out: &mut Damage) {
        *out = Damage::Full;
    }
    /// Allocating form of [`Self::take_damage_into`].
    fn take_damage(&mut self) -> Damage {
        let mut d = Damage::default();
        self.take_damage_into(&mut d);
        d
    }
    /// The cursor shape and blink the program selected with DECSCUSR.
    fn cursor_style(&self) -> CursorStyle {
        CursorStyle::default()
    }
    /// Lines of scrollback above the screen (`0` on the alternate screen,
    /// which keeps none). **This is a length**; [`Self::scrollback`] is not.
    fn history_len(&self) -> usize {
        0
    }
    /// How many rows the view is scrolled up into history; `0` is the live
    /// tail. Same value as [`Self::scrollback`], under a name that cannot be
    /// mistaken for the history length.
    fn display_offset(&self) -> usize {
        self.scrollback()
    }
    /// Scroll the view to `offset` rows above the live tail, clamped to
    /// [`Self::history_len`]. A change is a full [`Damage`].
    fn scroll_to(&mut self, offset: usize) {
        let cur = self.display_offset();
        if offset > cur {
            self.scroll_up(offset - cur);
        } else {
            self.scroll_down(cur - offset);
        }
    }
    /// Drop all scrollback; the screen is untouched.
    fn clear_history(&mut self) {}
    /// Adopt a screen snapshot (the ANSI repaint the daemon sends on attach or
    /// resync) WITHOUT losing scrollback. See
    /// [`AlacrittyEmulator::apply_snapshot`](AlacrittyEmulator) for the exact
    /// semantics. Default: resize, then feed the bytes.
    fn apply_snapshot(&mut self, rows: u16, cols: u16, bytes: &[u8]) {
        self.resize(rows, cols);
        self.advance(bytes);
    }

    /// Start a selection at viewport `(row, col)` (row may lie outside the
    /// viewport mid-drag; the column is clamped). Replaces any selection.
    fn selection_start(&mut self, _kind: SelectionKind, _row: i32, _col: u16, _side: CellSide) {}
    /// Move the selection's moving end to viewport `(row, col)`.
    fn selection_update(&mut self, _row: i32, _col: u16, _side: CellSide) {}
    /// Replace the selection by a cell-to-cell one from `start` to `end`
    /// (inclusive, ordered) and return the range it now covers. The two lines
    /// count from the **current** selection's first line (`0`), not from the
    /// screen: output that scrolled the grid since that selection was made
    /// moved it along, so the caller's older coordinates still land on the
    /// text they named. One lock. `None` when there is no selection left to
    /// count from (its text was erased or scrolled out of history).
    fn selection_replace_relative(
        &mut self,
        _start: AbsPoint,
        _end: AbsPoint,
    ) -> Option<SelectionRange> {
        None
    }
    /// The characters that end a word for [`SelectionKind::Semantic`].
    fn set_word_separators(&mut self, _separators: &str) {}
    /// Drop the selection.
    fn selection_clear(&mut self) {}
    /// The selection to paint, in absolute coordinates; `None` when there is
    /// none or it is empty. The emulator drops it itself when the text under
    /// it is erased or reflowed.
    fn selection_range(&self) -> Option<SelectionRange> {
        None
    }
    /// The selected text: soft-wrapped rows are joined without a newline,
    /// hard line ends become `\n`, trailing blanks are trimmed, a wide glyph
    /// is emitted once. A `Lines` selection ends with `\n`.
    fn selection_text(&self) -> Option<String> {
        None
    }

    /// Compile `pattern` as the active search (smart-case: case-insensitive
    /// unless it contains an uppercase letter).
    fn search_set(&mut self, _pattern: &str) -> Result<(), SearchError> {
        Err(SearchError("search is not supported".into()))
    }
    /// Forget the active search.
    fn search_clear(&mut self) {}
    /// The next match of the active search at or after `from` (forward) or at
    /// or before it (backward), wrapping around the whole buffer. `None` when
    /// nothing matches or no search is active.
    fn search_next(&mut self, _dir: SearchDirection, _from: AbsPoint) -> Option<SearchMatch> {
        None
    }
    /// [`Self::search_set`] then [`Self::search_next`].
    fn search(
        &mut self,
        pattern: &str,
        dir: SearchDirection,
        from: AbsPoint,
    ) -> Result<Option<SearchMatch>, SearchError> {
        self.search_set(pattern)?;
        Ok(self.search_next(dir, from))
    }
    /// Every match of the active search in screen and scrollback (for a count
    /// or scrollbar ticks), oldest first, at most `max`.
    fn search_all(&mut self, _max: usize) -> Vec<SearchMatch> {
        Vec::new()
    }
    /// The active search's matches that touch the displayed rows, for
    /// highlight painting. Re-query after output or a scroll.
    fn matches_in_viewport(&mut self) -> Vec<SearchMatch> {
        Vec::new()
    }

    /// DECSET 1004: the program wants `CSI I` / `CSI O` on focus changes
    /// ([`crate::input::encode_focus`]).
    fn focus_reporting(&self) -> bool {
        false
    }
    /// DECSET 1007: on the alternate screen the wheel should be sent as
    /// arrow keys when no mouse mode is on. (alacritty's default is on.)
    fn alternate_scroll(&self) -> bool {
        false
    }
    /// A synchronized update (`CSI ? 2026 h`) is open: output is being held
    /// back, so the grid still shows the previous frame.
    fn synchronized_update(&self) -> bool {
        false
    }
    /// When the open synchronized update expires (150 ms after it began). The
    /// owner must wake then and call [`Self::poll_sync_timeout`].
    fn sync_deadline(&self) -> Option<web_time::Instant> {
        None
    }
    /// If the synchronized update has expired, apply the held output and
    /// return `true`. A no-op for a feeder-driven emulator, whose feeder does
    /// this itself on its next chunk.
    fn poll_sync_timeout(&mut self) -> bool {
        false
    }
    /// The kitty keyboard flags the program has pushed (empty = legacy).
    fn kitty_flags(&self) -> KittyFlags {
        KittyFlags::NONE
    }
    /// Drain queued [`TermEvent`]s (title, icon, bell, notification, OSC 52),
    /// oldest first. The queue is bounded; see [`crate::events`].
    fn take_events(&mut self) -> Vec<TermEvent> {
        Vec::new()
    }
}

/// Mouse reporting level an app can request (DECSET 9/1000/1002/1003),
/// normalized away from any one library's enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseMode {
    #[default]
    None,
    Press,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

/// State the emulator, its [`EventProxy`] and every feeder share.
#[derive(Default)]
struct Shared {
    /// Events the frontend has not drained yet.
    events: Mutex<EventQueue>,
    /// Mirror of the driving parser's synchronized-update deadline.
    sync_deadline: Mutex<Option<web_time::Instant>>,
}

impl Shared {
    fn push(&self, ev: TermEvent) {
        if let Ok(mut q) = self.events.lock() {
            q.push(ev);
        }
    }

    fn deadline(&self) -> Option<web_time::Instant> {
        self.sync_deadline.lock().ok().and_then(|d| *d)
    }
}

/// The Term's event sink. The OSC-0/2 title lands in a shared
/// `Mutex<Option<String>>` that [`AlacrittyEmulator::title`] reads back; title,
/// bell and OSC 52 stores are also queued for [`PaneEmulator::take_events`].
/// Everything else the alacritty core emits (PTY writes, colour and size
/// requests, cursor blink) the daemon's query parser answers, so we drop it.
/// The proxy is owned by the single `Term`, so both the loop-side `advance`
/// and the reader-thread [`AlacrittyFeeder`] update the same state.
#[derive(Clone)]
pub struct EventProxy {
    title: Arc<Mutex<Option<String>>>,
    shared: Arc<Shared>,
}

/// Limit retained terminal titles before they reach tabs and other chrome.
const MAX_TERMINAL_TITLE_CHARS: usize = 128;

fn safe_terminal_title(raw: &str) -> String {
    let bounded: String = raw.chars().take(MAX_TERMINAL_TITLE_CHARS * 4).collect();
    thegn_proto::terminal_text::display_text(&bounded)
        .chars()
        .take(MAX_TERMINAL_TITLE_CHARS)
        .collect()
}

impl EventProxy {
    fn new() -> Self {
        Self {
            title: Arc::new(Mutex::new(None)),
            shared: Arc::new(Shared::default()),
        }
    }
}

/// Bumped on every OSC title set/reset across ALL panes. The loop's
/// `collect_window_titles` used to lock every pane's title mutex (active
/// session + every parked workspace) and rebuild a BTreeMap on EVERY rendered
/// frame; titles change rarely, so it now skips the sweep entirely while this
/// generation is unchanged. Process-global on purpose: one u64 load per frame
/// versus per-pane bookkeeping.
static TITLE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The current title generation (see `TITLE_GEN`).
pub fn title_generation() -> u64 {
    TITLE_GEN.load(Ordering::Relaxed)
}

impl EventListener for EventProxy {
    fn send_event(&self, event: AlacrittyEvent) {
        match event {
            AlacrittyEvent::Title(t) => {
                let safe = safe_terminal_title(&t);
                if let Ok(mut g) = self.title.lock() {
                    *g = Some(safe.clone());
                }
                TITLE_GEN.fetch_add(1, Ordering::Relaxed);
                self.shared.push(TermEvent::Title(Some(safe)));
            }
            AlacrittyEvent::ResetTitle => {
                if let Ok(mut g) = self.title.lock() {
                    *g = None;
                }
                TITLE_GEN.fetch_add(1, Ordering::Relaxed);
                self.shared.push(TermEvent::Title(None));
            }
            AlacrittyEvent::Bell => self.shared.push(TermEvent::Bell),
            AlacrittyEvent::ClipboardStore(ty, text) => {
                use alacritty_terminal::term::ClipboardType;
                let kind = match ty {
                    ClipboardType::Clipboard => ClipboardKind::Clipboard,
                    ClipboardType::Selection => ClipboardKind::Primary,
                };
                self.shared.push(TermEvent::ClipboardStore { kind, text });
            }
            _ => {}
        }
    }
}

/// How far above the configured scrollback a narrowed pane's history may grow
/// to hold a reflow (see [`AlacrittyEmulator`]'s `resize`).
const HISTORY_REFLOW_FACTOR: usize = 4;

pub struct AlacrittyEmulator {
    term: Arc<FairMutex<Term<EventProxy>>>,
    config: Config,
    /// The scrollback the pane was created with (`config` may hold a
    /// temporarily raised value while narrowed, see [`PaneEmulator::resize`]).
    configured_history: usize,
    /// The loop-side parser (see [`AlacrittyFeeder`], which it shares a type
    /// with: one drives a given stream, never both).
    feed: AlacrittyFeeder,
    /// Shared with the [`EventProxy`] inside `term`; holds the last OSC title.
    title: Arc<Mutex<Option<String>>>,
    shared: Arc<Shared>,
    /// The cursor read inside the last [`PaneEmulator::grid_snapshot`] lock,
    /// packed `row << 16 | col` (`NO_SNAP_CURSOR` until the first snapshot).
    /// An atomic because the compositor holds only `&dyn PaneEmulator`, and it
    /// keeps the render hot path lock-free — same pattern as the undercurl
    /// atomic in `seg.rs` and the caps atomics in `caps.rs`.
    snap_cursor: AtomicU32,
    snap_cursor_visible: AtomicBool,
    snap_cursor_shape: AtomicU8,
    /// The compiled active search ([`PaneEmulator::search_set`]).
    search: Option<alacritty_terminal::term::search::RegexSearch>,
    /// Something a renderer must repaint that the grid's own damage cannot
    /// see (selection, search, an adopted snapshot): the next
    /// `take_damage_into` reports `Full`.
    overlay_dirty: bool,
}

/// `snap_cursor` sentinel: no snapshot has been taken yet, so
/// [`PaneEmulator::snapshot_cursor`] falls back to the live cursor.
const NO_SNAP_CURSOR: u32 = u32::MAX;
const JUMP_CONTEXT_ROWS: usize = 3;

fn pack_cursor(row: u16, col: u16) -> u32 {
    ((row as u32) << 16) | col as u32
}

fn unpack_cursor(v: u32) -> (u16, u16) {
    ((v >> 16) as u16, (v & 0xffff) as u16)
}

fn pack_cursor_shape(style: alacritty_terminal::vte::ansi::CursorStyle) -> u8 {
    use alacritty_terminal::vte::ansi::CursorShape;
    match (style.shape, style.blinking) {
        (CursorShape::Block, true) => 1,
        (CursorShape::Block, false) => 2,
        (CursorShape::Underline, true) => 3,
        (CursorShape::Underline, false) => 4,
        (CursorShape::Beam, true) => 5,
        (CursorShape::Beam, false) => 6,
        (CursorShape::HollowBlock | CursorShape::Hidden, _) => 0,
    }
}

fn unpack_cursor_shape(value: u8) -> Option<CursorStyle> {
    use crate::modes::CursorShape;
    let (shape, blinking) = match value {
        1 => (CursorShape::Block, true),
        2 => (CursorShape::Block, false),
        3 => (CursorShape::Underline, true),
        4 => (CursorShape::Underline, false),
        5 => (CursorShape::Beam, true),
        6 => (CursorShape::Beam, false),
        _ => return None,
    };
    Some(CursorStyle { shape, blinking })
}

#[derive(Clone, Copy)]
struct PaneSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for PaneSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

impl AlacrittyEmulator {
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        let size = PaneSize {
            cols: cols as usize,
            rows: rows as usize,
        };
        let config = Config {
            scrolling_history: scrollback,
            // Track the kitty keyboard flags the program pushes so a client
            // can encode keys for it ([`PaneEmulator::kitty_flags`]). The
            // `CSI ? u` reply it would write is dropped by `EventProxy`; the
            // daemon's query parser answers it.
            kitty_keyboard: true,
            ..Default::default()
        };

        let proxy = EventProxy::new();
        let title = Arc::clone(&proxy.title);
        let shared = Arc::clone(&proxy.shared);
        let term = Arc::new(FairMutex::new(Term::new(config.clone(), &size, proxy)));
        Self {
            feed: AlacrittyFeeder::new(Arc::clone(&term), Arc::clone(&shared)),
            term,
            config,
            configured_history: scrollback,
            title,
            shared,
            snap_cursor: AtomicU32::new(NO_SNAP_CURSOR),
            snap_cursor_visible: AtomicBool::new(true),
            snap_cursor_shape: AtomicU8::new(0),
            search: None,
            overlay_dirty: false,
        }
    }
}

fn conv_cell(cell: &alacritty_terminal::term::cell::Cell) -> GridCell {
    use alacritty_terminal::term::cell::Flags;
    GridCell {
        text: cell.c.to_string(),
        fg: conv_color(cell.fg),
        bg: conv_color(cell.bg),
        bold: cell.flags.contains(Flags::BOLD),
        italic: cell.flags.contains(Flags::ITALIC),
        underline: cell.flags.contains(Flags::UNDERLINE),
        inverse: cell.flags.contains(Flags::INVERSE),
    }
}

/// See [`PaneEmulator::row_wrap`]; `line` must be inside the grid.
fn wrapped_cols(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    line: alacritty_terminal::index::Line,
) -> Option<u16> {
    use alacritty_terminal::term::cell::Flags;
    let cols = grid.columns();
    let last = &grid[line][alacritty_terminal::index::Column(cols.checked_sub(1)?)];
    last.flags.contains(Flags::WRAPLINE).then(|| {
        if last.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
            cols as u16 - 1
        } else {
            cols as u16
        }
    })
}

fn conv_color(c: alacritty_terminal::vte::ansi::Color) -> CellColor {
    use alacritty_terminal::vte::ansi::Color;
    use alacritty_terminal::vte::ansi::NamedColor;
    match c {
        Color::Indexed(i) => CellColor::Indexed(i),
        Color::Spec(rgb) => CellColor::Rgb(rgb.r, rgb.g, rgb.b),
        Color::Named(NamedColor::Foreground) | Color::Named(NamedColor::Background) => {
            CellColor::Default
        }
        Color::Named(n) => CellColor::Indexed(n as u8),
    }
}

fn collect_logical_grid_lines(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    first: i32,
    last: i32,
    max_lines: usize,
) -> Vec<String> {
    collect_logical_grid_lines_bounded(grid, first, last, max_lines, usize::MAX).unwrap_or_default()
}

/// The rows of one logical line, newest first, without its trailing spaces.
#[derive(Default)]
struct LogicalLine {
    rows: Vec<String>,
    bytes: usize,
}

impl LogicalLine {
    fn prepend(&mut self, mut row: String) {
        if self.bytes == 0 {
            // Only blanks below: this row now ends the line, so the padding
            // after its text is dropped and never counts against a limit.
            self.rows.clear();
            row.truncate(row.trim_end_matches(' ').len());
        }
        self.bytes = self.bytes.saturating_add(row.len());
        self.rows.push(row);
    }
}

/// Logical lines collected newest first, bounded by their joined size.
struct NewestLines {
    lines: Vec<String>,
    /// Bytes of `lines` joined with newlines.
    bytes: usize,
    max_bytes: usize,
}

impl NewestLines {
    /// Refuse once `extra` more bytes, plus a separator, cannot fit.
    fn check(&self, extra: usize) -> Result<usize, usize> {
        let separator = usize::from(!self.lines.is_empty());
        let total = self.bytes.saturating_add(separator).saturating_add(extra);
        // Blank lines below the newest text are dropped, not counted.
        if extra > 0 && total > self.max_bytes {
            return Err(self.max_bytes.saturating_add(1));
        }
        Ok(total)
    }

    fn push(&mut self, line: LogicalLine) -> Result<(), usize> {
        let text: String = line.rows.iter().rev().map(String::as_str).collect();
        if self.lines.is_empty() && text.trim().is_empty() {
            return Ok(());
        }
        let total = self.check(text.len())?;
        if total > self.max_bytes {
            return Err(self.max_bytes.saturating_add(1));
        }
        self.bytes = total;
        self.lines.push(text);
        Ok(())
    }
}

fn collect_logical_grid_lines_bounded(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    first: i32,
    last: i32,
    max_lines: usize,
    max_bytes: usize,
) -> Result<Vec<String>, usize> {
    use alacritty_terminal::index::{Column, Line, Point};
    use alacritty_terminal::term::cell::Flags;

    if max_lines == 0 || grid.columns() == 0 {
        return Ok(Vec::new());
    }
    let cols = grid.columns();
    let mut lines = NewestLines {
        lines: Vec::new(),
        bytes: 0,
        max_bytes,
    };
    // Rows are read bottom to top. A row with WRAPLINE continues into the row
    // below it, so the logical line being collected is complete only once the
    // row above is known not to wrap. Its rows stay fragments until then:
    // prepending each older row to one String was quadratic for a long line.
    let mut current: Option<LogicalLine> = None;

    for line_no in (first..last).rev() {
        let line = Line(line_no);
        let mut segment = String::with_capacity(cols);
        for col in 0..cols {
            let cell = &grid[Point::new(line, Column(col))];
            if !cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                segment.push(cell.c);
            }
        }
        let wraps = grid[line][Column(cols - 1)].flags.contains(Flags::WRAPLINE);
        if !wraps && let Some(complete) = current.take() {
            lines.push(complete)?;
            if lines.lines.len() >= max_lines {
                break;
            }
        }
        let collecting = current.get_or_insert_default();
        collecting.prepend(segment);
        lines.check(collecting.bytes)?;
    }

    if lines.lines.len() < max_lines
        && let Some(complete) = current
    {
        lines.push(complete)?;
    }
    let mut newest = lines.lines;
    newest.reverse();
    Ok(newest)
}

/// The feed handle for [`AlacrittyEmulator`]: a clone of the
/// `FairMutex<Term>` plus its own `Processor`. This is alacritty's shipped
/// architecture — its reader thread parses into the shared Term while the
/// render thread reads it; the FairMutex prevents either side starving the
/// other. Feeds lock once per (≤64KB) chunk, so loop-side reads (compose,
/// copymode, cursor) never wait long. The emulator's own loop-side parser is
/// the same type.
pub struct AlacrittyFeeder {
    term: Arc<FairMutex<Term<EventProxy>>>,
    parser: Processor,
    /// Recovers the OSCs alacritty does not surface (icon, notifications).
    tap: OscScanner,
    shared: Arc<Shared>,
    /// What this parser last published to `shared.sync_deadline`.
    published_deadline: Option<web_time::Instant>,
}

impl AlacrittyFeeder {
    fn new(term: Arc<FairMutex<Term<EventProxy>>>, shared: Arc<Shared>) -> Self {
        Self {
            term,
            parser: Processor::new(),
            tap: OscScanner::default(),
            shared,
            published_deadline: None,
        }
    }

    /// Parse `bytes` into the grid, ending an expired synchronized update first.
    fn feed(&mut self, bytes: &[u8]) {
        // The scanner's events are interleaved with the parser's (title,
        // bell, ...) at the byte where each sequence ended, so the queue keeps
        // the order the program wrote them in.
        let mut found: Vec<(usize, TermEvent)> = Vec::new();
        self.tap.feed(bytes, |end, ev| found.push((end, ev)));
        let term = Arc::clone(&self.term);
        let mut term = term.lock();
        let mut at = 0;
        for (end, ev) in found {
            self.advance_locked(&mut term, &bytes[at..end]);
            self.shared.push(ev);
            at = end;
        }
        self.advance_locked(&mut term, &bytes[at..]);
    }

    /// [`Self::feed`] with the grid lock already held.
    fn advance_locked(&mut self, term: &mut Term<EventProxy>, bytes: &[u8]) {
        if self
            .published_deadline
            .is_some_and(|d| web_time::Instant::now() >= d)
        {
            self.parser.stop_sync(term);
        }
        self.parser.advance(term, bytes);
        self.publish_sync();
    }

    fn publish_sync(&mut self) {
        let now = self.parser.sync_timeout().deadline();
        if now != self.published_deadline {
            self.published_deadline = now;
            if let Ok(mut d) = self.shared.sync_deadline.lock() {
                *d = now;
            }
        }
    }
}

impl FeedSink for AlacrittyFeeder {
    fn advance(&mut self, bytes: &[u8]) {
        self.feed(bytes);
    }
}

impl PaneEmulator for AlacrittyEmulator {
    fn advance(&mut self, bytes: &[u8]) {
        self.feed.feed(bytes);
    }

    fn feeder(&self) -> Option<Box<dyn FeedSink>> {
        Some(Box::new(AlacrittyFeeder::new(
            Arc::clone(&self.term),
            Arc::clone(&self.shared),
        )))
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let mut term = self.term.lock();
        let old_cols = term.columns();
        let old_rows = term.screen_lines();
        let old_history = term.grid().total_lines().saturating_sub(old_rows);
        let new_cols = cols as usize;
        let new_rows = rows as usize;

        // Reflowing a full history to fewer columns can turn each retained row
        // into several rows, and the grid's scrollback limit would silently
        // discard the oldest. While narrowed, allow what the reflow needs, but
        // never beyond a fixed multiple of the configured limit: a pane
        // squeezed to a few columns must not turn the user's `scrollback`
        // setting into an unbounded allowance (the daemon holds every pane's
        // grid). Widening returns to the configured limit.
        let ceiling = self
            .configured_history
            .saturating_mul(HISTORY_REFLOW_FACTOR);
        let mut wanted = self.config.scrolling_history;
        if new_cols > 0 && new_cols < old_cols {
            let old_buffer_rows = old_history.saturating_add(old_rows);
            let reflowed_rows = old_buffer_rows
                .saturating_mul(old_cols)
                .saturating_add(new_cols - 1)
                / new_cols;
            let required_history = reflowed_rows.saturating_sub(new_rows);
            wanted = wanted.max(required_history.min(ceiling));
        }
        let restore = new_cols > old_cols;
        if wanted != self.config.scrolling_history {
            self.config.scrolling_history = wanted;
            term.set_options(self.config.clone());
        }
        let size = PaneSize {
            cols: new_cols,
            rows: new_rows,
        };
        term.resize(size);
        if restore && self.config.scrolling_history != self.configured_history {
            self.config.scrolling_history = self.configured_history;
            term.set_options(self.config.clone());
        }
    }

    fn size(&self) -> (u16, u16) {
        let term = self.term.lock();
        (term.screen_lines() as u16, term.columns() as u16)
    }

    fn cell(&self, row: u16, col: u16) -> Option<GridCell> {
        let term = self.term.lock();
        if row >= term.screen_lines() as u16 || col >= term.columns() as u16 {
            return None;
        }
        let display_offset = term.grid().display_offset();
        let point = alacritty_terminal::index::Point::new(
            alacritty_terminal::index::Line(row as i32 - display_offset as i32),
            alacritty_terminal::index::Column(col as usize),
        );
        Some(conv_cell(&term.grid()[point]))
    }

    fn cell_abs(&self, line: i32, col: u16) -> Option<GridCell> {
        let term = self.term.lock();
        let grid = term.grid();
        let (cols, screen, total) = (grid.columns(), grid.screen_lines(), grid.total_lines());
        let history = total.saturating_sub(screen); // == grid.history_size()
        // Valid Line range is -(history) ..= screen-1. Out-of-range indexing into
        // alacritty's ring storage silently returns the WRONG row, so guard first.
        if col as usize >= cols || line < -(history as i32) || line > screen as i32 - 1 {
            return None;
        }
        let point = alacritty_terminal::index::Point::new(
            alacritty_terminal::index::Line(line),
            alacritty_terminal::index::Column(col as usize),
        );
        Some(conv_cell(&grid[point]))
    }

    fn row_wrap(&self, line: i32) -> Option<u16> {
        let term = self.term.lock();
        let grid = term.grid();
        let history = grid.total_lines().saturating_sub(grid.screen_lines());
        // Same guard as `cell_abs`: the ring storage does not bounds-check.
        if line < -(history as i32) || line > grid.screen_lines() as i32 - 1 {
            return None;
        }
        wrapped_cols(grid, alacritty_terminal::index::Line(line))
    }

    fn grid_snapshot(&self) -> Option<Vec<Vec<GridCell>>> {
        let term = self.term.lock();
        let (rows, cols) = (term.screen_lines(), term.columns());
        let display_offset = term.grid().display_offset() as i32;
        let grid = term.grid();
        // Same lock, same instant as the cells: the caret this frame paints
        // must belong to the grid this frame paints. See `snapshot_cursor`.
        let cursor = grid.cursor.point;
        self.snap_cursor.store(
            pack_cursor(cursor.line.0 as u16, cursor.column.0 as u16),
            Ordering::Relaxed,
        );
        self.snap_cursor_visible.store(
            term.mode().contains(TermMode::SHOW_CURSOR),
            Ordering::Relaxed,
        );
        self.snap_cursor_shape
            .store(pack_cursor_shape(term.cursor_style()), Ordering::Relaxed);
        let mut out = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut line = Vec::with_capacity(cols);
            for col in 0..cols {
                let point = alacritty_terminal::index::Point::new(
                    alacritty_terminal::index::Line(row as i32 - display_offset),
                    alacritty_terminal::index::Column(col),
                );
                line.push(conv_cell(&grid[point]));
            }
            out.push(line);
        }
        Some(out)
    }

    fn grid_snapshot_with_offset(&self) -> Option<(Vec<Vec<GridCell>>, Vec<Option<u16>>, usize)> {
        let term = self.term.lock();
        let (rows, cols) = (term.screen_lines(), term.columns());
        let display_offset = term.grid().display_offset();
        let grid = term.grid();
        let mut out = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut line = Vec::with_capacity(cols);
            for col in 0..cols {
                let point = alacritty_terminal::index::Point::new(
                    alacritty_terminal::index::Line(row as i32 - display_offset as i32),
                    alacritty_terminal::index::Column(col),
                );
                line.push(conv_cell(&grid[point]));
            }
            out.push(line);
        }
        let wraps = (0..rows)
            .map(|row| {
                let line = row as i32 - display_offset as i32;
                wrapped_cols(grid, alacritty_terminal::index::Line(line))
            })
            .collect();
        Some((out, wraps, display_offset))
    }

    fn grid_snapshot_into(&self, out: &mut GridSnapshot) -> bool {
        let mut term = self.term.lock();
        let (rows, cols) = (term.screen_lines(), term.columns());
        let display_offset = term.grid().display_offset() as i32;
        // A complete compose supersedes all pending incremental damage.
        let _ = term.damage();
        term.reset_damage();
        let grid = term.grid();
        // Same lock, same instant as the cells: the caret this frame paints
        // must belong to the grid this frame paints. See `snapshot_cursor`.
        let cursor = grid.cursor.point;
        self.snap_cursor.store(
            pack_cursor(cursor.line.0 as u16, cursor.column.0 as u16),
            Ordering::Relaxed,
        );
        self.snap_cursor_visible.store(
            term.mode().contains(TermMode::SHOW_CURSOR),
            Ordering::Relaxed,
        );
        self.snap_cursor_shape
            .store(pack_cursor_shape(term.cursor_style()), Ordering::Relaxed);
        out.rows = rows;
        out.cols = cols;
        out.cells.clear();
        out.damaged_rows.clear();
        out.cells.reserve(rows * cols);
        for row in 0..rows {
            for col in 0..cols {
                use alacritty_terminal::term::cell::Flags;
                let point = alacritty_terminal::index::Point::new(
                    alacritty_terminal::index::Line(row as i32 - display_offset),
                    alacritty_terminal::index::Column(col),
                );
                let cell = &grid[point];
                out.cells.push(SnapCell {
                    ch: cell.c,
                    fg: conv_color(cell.fg),
                    bg: conv_color(cell.bg),
                    bold: cell.flags.contains(Flags::BOLD),
                    italic: cell.flags.contains(Flags::ITALIC),
                    underline: cell.flags.contains(Flags::UNDERLINE),
                    inverse: cell.flags.contains(Flags::INVERSE),
                });
            }
        }
        true
    }

    fn grid_damage_snapshot_into(&self, out: &mut GridSnapshot) -> bool {
        let mut term = self.term.lock();
        let (rows, cols) = (term.screen_lines(), term.columns());
        let display_offset = term.grid().display_offset() as i32;
        out.rows = rows;
        out.cols = cols;
        out.cells.clear();
        out.damaged_rows.clear();
        match term.damage() {
            alacritty_terminal::term::TermDamage::Full => {
                out.damaged_rows
                    .extend((0..rows).map(|row| (row, 0, cols.saturating_sub(1))));
            }
            alacritty_terminal::term::TermDamage::Partial(lines) => {
                out.damaged_rows
                    .extend(lines.map(|line| (line.line, line.left, line.right)));
            }
        }
        term.reset_damage();
        let grid = term.grid();
        let cursor = grid.cursor.point;
        self.snap_cursor.store(
            pack_cursor(cursor.line.0 as u16, cursor.column.0 as u16),
            Ordering::Relaxed,
        );
        self.snap_cursor_visible.store(
            term.mode().contains(TermMode::SHOW_CURSOR),
            Ordering::Relaxed,
        );
        self.snap_cursor_shape
            .store(pack_cursor_shape(term.cursor_style()), Ordering::Relaxed);
        copy_damage_spans(
            &mut out.damaged_rows,
            rows,
            cols,
            &mut out.cells,
            |row, col| {
                use alacritty_terminal::term::cell::Flags;
                let point = alacritty_terminal::index::Point::new(
                    alacritty_terminal::index::Line(row as i32 - display_offset),
                    alacritty_terminal::index::Column(col),
                );
                let cell = &grid[point];
                SnapCell {
                    ch: cell.c,
                    fg: conv_color(cell.fg),
                    bg: conv_color(cell.bg),
                    bold: cell.flags.contains(Flags::BOLD),
                    italic: cell.flags.contains(Flags::ITALIC),
                    underline: cell.flags.contains(Flags::UNDERLINE),
                    inverse: cell.flags.contains(Flags::INVERSE),
                }
            },
        );
        true
    }

    fn title(&self) -> Option<String> {
        // OSC 0/2 titles arrive via the shared `EventProxy` (see its docs); read
        // the last one back here. A blank title is treated as "none" so callers
        // fall back to a derived pane name instead of showing an empty label.
        self.title
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .filter(|t| !t.is_empty())
    }

    fn cursor(&self) -> (u16, u16) {
        let term = self.term.lock();
        let point = term.grid().cursor.point;
        (point.line.0 as u16, point.column.0 as u16)
    }

    fn snapshot_cursor(&self) -> (u16, u16) {
        match self.snap_cursor.load(Ordering::Relaxed) {
            NO_SNAP_CURSOR => self.cursor(),
            packed => unpack_cursor(packed),
        }
    }

    fn snapshot_cursor_visible(&self) -> bool {
        self.snap_cursor_visible.load(Ordering::Relaxed)
    }

    fn snapshot_cursor_shape(&self) -> Option<CursorStyle> {
        let value = self.snap_cursor_shape.load(Ordering::Relaxed);
        unpack_cursor_shape(value)
    }

    fn scroll_up(&mut self, n: usize) {
        // Delta is added to `display_offset as i32` before Alacritty clamps it.
        // A large request must therefore go directly to Top instead of adding
        // a saturated i32 to a non-zero offset (which can overflow).
        let mut term = self.term.lock();
        let grid = term.grid();
        let offset = grid.display_offset();
        let remaining = grid.history_size().saturating_sub(offset);
        if n >= remaining {
            term.scroll_display(Scroll::Top);
        } else {
            let safe_delta = i32::MAX.saturating_sub(offset as i32);
            let n_i32 = i32::try_from(n).unwrap_or(i32::MAX).min(safe_delta);
            term.scroll_display(Scroll::Delta(n_i32));
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let n_i32 = i32::try_from(n).unwrap_or(i32::MAX);
        self.term.lock().scroll_display(Scroll::Delta(-n_i32));
    }

    fn scroll_reset(&mut self) {
        self.term.lock().scroll_display(Scroll::Bottom);
    }

    fn scrollback(&self) -> usize {
        self.term.lock().grid().display_offset()
    }

    fn scrollback_text(&self, max_lines: usize, include_screen: bool) -> Option<Vec<String>> {
        let term = self.term.lock();
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }

        let grid = term.grid();
        let history = grid.history_size();
        if history == 0 {
            return None;
        }
        let screen = grid.screen_lines() as i32;
        let first = -(history as i32);
        let last = if include_screen { screen } else { 0 };
        Some(collect_logical_grid_lines(grid, first, last, max_lines))
    }

    fn scrollback_text_bounded(
        &self,
        max_lines: usize,
        include_screen: bool,
        max_bytes: usize,
    ) -> Option<Result<Vec<String>, usize>> {
        let term = self.term.lock();
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let grid = term.grid();
        let history = grid.history_size();
        if history == 0 {
            return None;
        }
        let screen = grid.screen_lines() as i32;
        let first = -(history as i32);
        let last = if include_screen { screen } else { 0 };
        Some(collect_logical_grid_lines_bounded(
            grid, first, last, max_lines, max_bytes,
        ))
    }

    fn search_text(&self, max_lines: usize) -> Option<Vec<String>> {
        let term = self.term.lock();
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let grid = term.grid();
        let history = grid.history_size();
        let screen = grid.screen_lines() as i32;
        Some(collect_logical_grid_lines(
            grid,
            -(history as i32),
            screen,
            max_lines,
        ))
    }

    fn locate_line_span(&self, text: &str, hint_from_bottom: usize) -> Option<(usize, i32, u16)> {
        use alacritty_terminal::index::{Column, Line, Point};
        use alacritty_terminal::term::cell::Flags;

        let term = self.term.lock();
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }

        let grid = term.grid();
        let (cols, screen, history) = (grid.columns(), grid.screen_lines(), grid.history_size());
        if cols == 0 || screen == 0 {
            return None;
        }

        let target = text.trim_end_matches(' ');
        let first = -(history as i32);
        let last = screen as i32;
        // Ordinals follow `scrollback_text(_, true)`, the text search sources
        // are built from (`SearchMatch::from_tail` 0 is its newest line):
        // trailing blank logical lines (the rows below the cursor) are dropped
        // and get no ordinal; every logical line above them, including a
        // non-blank unterminated prompt on the cursor row, is counted.
        let mut current: Option<String> = None;
        let mut current_top = 0i32;
        let mut current_rows = 0u16;
        let mut best: Option<(usize, i32, u16, usize)> = None;
        let mut next_ordinal = 0usize;
        let mut skipping_trailing_blanks = true;

        let mut consider = |logical: String, top: i32, rows: u16, ordinal: Option<usize>| {
            if logical.trim_end_matches(' ') != target {
                return;
            }
            let offset = if top < 0 { (-top) as usize } else { 0 };
            // SearchMatch::from_tail counts logical history lines. `offset`
            // counts physical grid rows, which diverge when preceding output
            // wraps; use the logical line ordinal to resolve duplicate text.
            // A line outside the ring is only a last resort (never nearest).
            let distance = ordinal.map_or(usize::MAX, |o| o.abs_diff(hint_from_bottom));
            if best.is_none_or(|(_, _, _, best_distance)| distance < best_distance) {
                best = Some((offset, top, rows, distance));
            }
        };
        let mut ordinal_for = |logical: &str| -> Option<usize> {
            if skipping_trailing_blanks && logical.trim().is_empty() {
                return None;
            }
            skipping_trailing_blanks = false;
            let ordinal = next_ordinal;
            next_ordinal = next_ordinal.saturating_add(1);
            Some(ordinal)
        };

        for line_no in (first..last).rev() {
            let line = Line(line_no);
            let mut segment = String::with_capacity(cols);
            for col in 0..cols {
                let cell = &grid[Point::new(line, Column(col))];
                if !cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    segment.push(cell.c);
                }
            }
            let wraps = grid[line][Column(cols - 1)].flags.contains(Flags::WRAPLINE);

            match current.take() {
                Some(logical) if wraps => {
                    segment.push_str(&logical);
                    current = Some(segment);
                    current_top = line_no;
                    current_rows = current_rows.saturating_add(1);
                }
                Some(logical) => {
                    let ordinal = ordinal_for(&logical);
                    consider(logical, current_top, current_rows, ordinal);
                    current = Some(segment);
                    current_top = line_no;
                    current_rows = 1;
                }
                None => {
                    current = Some(segment);
                    current_top = line_no;
                    current_rows = 1;
                }
            }
        }

        if let Some(logical) = current {
            let ordinal = ordinal_for(&logical);
            consider(logical, current_top, current_rows, ordinal);
        }

        best.map(|(offset, top, rows, _)| {
            (
                if offset == 0 {
                    0
                } else {
                    offset.saturating_add(JUMP_CONTEXT_ROWS)
                },
                top,
                rows,
            )
        })
    }

    fn row_text(&self, row: u16) -> Option<String> {
        let (_, cols) = self.size();
        let mut s = String::new();
        for col in 0..cols {
            match self.cell(row, col) {
                Some(c) => {
                    if c.bold
                        || c.italic
                        || c.underline
                        || c.inverse
                        || c.fg != CellColor::Default
                        || c.bg != CellColor::Default
                    {
                        return None;
                    }
                    if c.text.is_empty() {
                        s.push(' ');
                    } else {
                        s.push_str(&c.text);
                    }
                }
                _ => s.push(' '),
            }
        }
        Some(s)
    }

    fn application_cursor(&self) -> bool {
        self.term.lock().mode().contains(TermMode::APP_CURSOR)
    }

    fn application_keypad(&self) -> bool {
        self.term.lock().mode().contains(TermMode::APP_KEYPAD)
    }

    fn cursor_visible(&self) -> bool {
        self.term.lock().mode().contains(TermMode::SHOW_CURSOR)
    }

    fn alt_screen(&self) -> bool {
        self.term.lock().mode().contains(TermMode::ALT_SCREEN)
    }

    fn bracketed_paste(&self) -> bool {
        self.term.lock().mode().contains(TermMode::BRACKETED_PASTE)
    }

    fn mouse_mode(&self) -> (MouseMode, bool) {
        let term = self.term.lock();
        let mode = term.mode();
        let mm = if mode.contains(TermMode::MOUSE_MOTION) {
            MouseMode::AnyMotion
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            MouseMode::ButtonMotion
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            MouseMode::PressRelease
        } else {
            MouseMode::None
        };
        let sgr = mode.contains(TermMode::SGR_MOUSE);
        (mm, sgr)
    }

    fn utf8_mouse(&self) -> bool {
        self.term.lock().mode().contains(TermMode::UTF8_MOUSE)
    }

    fn rich_snapshot_into(&self, out: &mut RichSnapshot) -> bool {
        let term = self.term.lock();
        self.fill_rich(&term, out);
        true
    }

    fn rich_snapshot_damage_into(&mut self, out: &mut RichSnapshot, damage: &mut Damage) -> bool {
        let forced = std::mem::take(&mut self.overlay_dirty);
        let mut term = self.term.lock();
        Self::read_damage(&mut term, forced, damage);
        self.fill_rich(&term, out);
        true
    }

    fn take_damage_into(&mut self, out: &mut Damage) {
        let forced = std::mem::take(&mut self.overlay_dirty);
        let mut term = self.term.lock();
        Self::read_damage(&mut term, forced, out);
    }

    fn cursor_style(&self) -> CursorStyle {
        conv_cursor_style(self.term.lock().cursor_style())
    }

    fn history_len(&self) -> usize {
        let term = self.term.lock();
        term.history_size()
    }

    fn scroll_to(&mut self, offset: usize) {
        let mut term = self.term.lock();
        let cur = term.grid().display_offset();
        let delta = offset as i64 - cur as i64;
        let delta = delta.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        term.scroll_display(Scroll::Delta(delta));
    }

    fn clear_history(&mut self) {
        let mut term = self.term.lock();
        term.grid_mut().clear_history();
        self.overlay_dirty = true;
    }

    fn apply_snapshot(&mut self, rows: u16, cols: u16, bytes: &[u8]) {
        self.apply_snapshot_impl(rows, cols, bytes);
    }

    fn selection_start(&mut self, kind: SelectionKind, row: i32, col: u16, side: CellSide) {
        self.sel_start(kind, row, col, side);
    }

    fn selection_update(&mut self, row: i32, col: u16, side: CellSide) {
        self.sel_update(row, col, side);
    }

    fn selection_replace_relative(
        &mut self,
        start: AbsPoint,
        end: AbsPoint,
    ) -> Option<SelectionRange> {
        self.sel_replace_relative(start, end)
    }

    fn set_word_separators(&mut self, separators: &str) {
        if self.config.semantic_escape_chars != separators {
            self.config.semantic_escape_chars = separators.to_owned();
            self.term.lock().set_options(self.config.clone());
        }
    }

    fn selection_clear(&mut self) {
        self.term.lock().selection = None;
        self.overlay_dirty = true;
    }

    fn selection_range(&self) -> Option<SelectionRange> {
        self.sel_range()
    }

    fn selection_text(&self) -> Option<String> {
        self.term.lock().selection_to_string()
    }

    fn search_set(&mut self, pattern: &str) -> Result<(), SearchError> {
        self.search = Some(
            alacritty_terminal::term::search::RegexSearch::new(pattern)
                .map_err(|e| SearchError(e.to_string()))?,
        );
        self.overlay_dirty = true;
        Ok(())
    }

    fn search_clear(&mut self) {
        self.search = None;
        self.overlay_dirty = true;
    }

    fn search_next(&mut self, dir: SearchDirection, from: AbsPoint) -> Option<SearchMatch> {
        self.search_next_impl(dir, from)
    }

    fn search_all(&mut self, max: usize) -> Vec<SearchMatch> {
        self.search_all_impl(max)
    }

    fn matches_in_viewport(&mut self) -> Vec<SearchMatch> {
        self.viewport_matches()
    }

    fn focus_reporting(&self) -> bool {
        self.term.lock().mode().contains(TermMode::FOCUS_IN_OUT)
    }

    fn alternate_scroll(&self) -> bool {
        self.term.lock().mode().contains(TermMode::ALTERNATE_SCROLL)
    }

    fn synchronized_update(&self) -> bool {
        self.shared.deadline().is_some()
    }

    fn sync_deadline(&self) -> Option<web_time::Instant> {
        self.shared.deadline()
    }

    fn poll_sync_timeout(&mut self) -> bool {
        let expired = self
            .shared
            .deadline()
            .is_some_and(|d| web_time::Instant::now() >= d);
        if !expired || !self.feed.parser.sync_timeout().pending_timeout() {
            return false;
        }
        let mut term = self.term.lock();
        self.feed.parser.stop_sync(&mut *term);
        self.feed.publish_sync();
        true
    }

    fn kitty_flags(&self) -> KittyFlags {
        conv_kitty(*self.term.lock().mode())
    }

    fn take_events(&mut self) -> Vec<TermEvent> {
        self.shared
            .events
            .lock()
            .map(|mut q| q.drain())
            .unwrap_or_default()
    }
}

fn conv_cursor_style(s: ansi::CursorStyle) -> CursorStyle {
    use crate::modes::CursorShape;
    CursorStyle {
        shape: match s.shape {
            ansi::CursorShape::Block | ansi::CursorShape::Hidden => CursorShape::Block,
            ansi::CursorShape::Underline => CursorShape::Underline,
            ansi::CursorShape::Beam => CursorShape::Beam,
            ansi::CursorShape::HollowBlock => CursorShape::Hollow,
        },
        blinking: s.blinking,
    }
}

fn conv_kitty(mode: TermMode) -> KittyFlags {
    [
        (TermMode::DISAMBIGUATE_ESC_CODES, KittyFlags::DISAMBIGUATE),
        (TermMode::REPORT_EVENT_TYPES, KittyFlags::REPORT_EVENT_TYPES),
        (
            TermMode::REPORT_ALTERNATE_KEYS,
            KittyFlags::REPORT_ALTERNATE_KEYS,
        ),
        (
            TermMode::REPORT_ALL_KEYS_AS_ESC,
            KittyFlags::REPORT_ALL_KEYS,
        ),
        (
            TermMode::REPORT_ASSOCIATED_TEXT,
            KittyFlags::REPORT_ASSOCIATED_TEXT,
        ),
    ]
    .into_iter()
    .filter(|(m, _)| mode.contains(*m))
    .fold(KittyFlags::NONE, |acc, (_, f)| acc | f)
}

#[cfg(test)]
mod fidelity_tests;

#[cfg(test)]
mod sync_timeout_tests {
    use super::*;

    #[test]
    fn synchronized_update_arms_and_clears_the_portable_deadline() {
        let mut parser = Processor::new();
        let mut term = Term::new(
            Config::default(),
            &alacritty_terminal::term::test::TermSize::new(10, 4),
            alacritty_terminal::event::VoidListener,
        );
        parser.advance(&mut term, b"\x1b[?2026h");
        assert!(parser.sync_timeout().pending_timeout());
        assert!(parser.sync_timeout().deadline().is_some());
        parser.advance(&mut term, b"hi\x1b[?2026l");
        assert!(!parser.sync_timeout().pending_timeout());
        assert_eq!(parser.sync_timeout().deadline(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_lands_in_the_grid() {
        let mut e = AlacrittyEmulator::new(24, 80, 0);
        e.advance(b"hello world");
        assert_eq!(
            e.row_text(0).map(|r| r.trim_end().to_string()),
            Some("hello world".to_string())
        );
        assert_eq!(e.cursor(), (0, 11));
    }

    #[test]
    fn kitty_flags_follow_the_active_screen_stack() {
        let mut emulator = AlacrittyEmulator::new(4, 20, 100);
        emulator.advance(b"\x1b[>5u");
        assert_eq!(emulator.kitty_flags().bits(), 5);

        emulator.advance(b"\x1b[?1049h");
        assert_eq!(emulator.kitty_flags().bits(), 0);

        emulator.advance(b"\x1b[?1049l");
        assert_eq!(emulator.kitty_flags().bits(), 5);
    }

    #[test]
    fn snapshot_cursor_belongs_to_the_snapshotted_grid() {
        let mut e = AlacrittyEmulator::new(24, 80, 0);
        e.advance(b"hello");
        // Before any snapshot there is nothing cached, so fall back to live.
        assert_eq!(e.snapshot_cursor(), e.cursor());

        let snap = e.grid_snapshot().expect("alacritty exposes a snapshot");
        assert_eq!(snap[0][0].text, "h");
        assert_eq!(e.snapshot_cursor(), (0, 5));

        // The pane's reader thread advances the grid between the compose and
        // the flush. The live cursor moves; the snapshot's must not, or the
        // frame paints row 0's cells with row 1's caret.
        e.advance(b"\r\nworld");
        assert_eq!(e.cursor(), (1, 5));
        assert_eq!(
            e.snapshot_cursor(),
            (0, 5),
            "the caret must stay with the grid the frame composed"
        );

        // A fresh compose re-syncs both.
        let _ = e.grid_snapshot(); // best-effort: test: the snapshot's cache-invalidation effect is the point; the assert below checks it
        assert_eq!(e.snapshot_cursor(), e.cursor());
    }

    #[test]
    // The row/col indices address THREE parallel structures (flat snapshot,
    // legacy Vec<Vec>, per-cell accessor) — indexing is the clear spelling.
    #[expect(clippy::needless_range_loop)]
    fn buffered_snapshot_matches_cell_reads_and_legacy_snapshot() {
        // The zero-alloc `grid_snapshot_into` must be glyph/style/color
        // identical to both the legacy allocating snapshot and per-cell
        // `cell()` reads — including wide glyphs (漢 + its spacer cell),
        // combining-char drops (conv_cell keeps only `cell.c`), and styles.
        let mut e = AlacrittyEmulator::new(4, 20, 0);
        e.advance("ab\u{0301} 漢\r\n\x1b[1;31mstyled\x1b[0m".as_bytes());

        let mut snap = GridSnapshot::default();
        assert!(
            e.grid_snapshot_into(&mut snap),
            "alacritty fills the buffer"
        );
        assert_eq!((snap.rows, snap.cols), (4, 20));
        let legacy = e.grid_snapshot().expect("legacy snapshot");
        for row in 0..snap.rows {
            for col in 0..snap.cols {
                let got = snap.get(row, col).unwrap();
                let want = &legacy[row][col];
                assert_eq!(got.ch.to_string(), want.text, "glyph at {row},{col}");
                let via_cell = e.cell(row as u16, col as u16).unwrap();
                assert_eq!(
                    (
                        got.fg,
                        got.bg,
                        got.bold,
                        got.italic,
                        got.underline,
                        got.inverse
                    ),
                    (
                        via_cell.fg,
                        via_cell.bg,
                        via_cell.bold,
                        via_cell.italic,
                        via_cell.underline,
                        via_cell.inverse
                    ),
                    "style at {row},{col}"
                );
            }
        }
        // It also latches the snapshot cursor, like the legacy path.
        e.advance(b"\r\nmore");
        assert_ne!(e.snapshot_cursor(), e.cursor());

        // Refill reuses the buffer (no growth surprises after a resize down).
        e.resize(2, 10);
        assert!(e.grid_snapshot_into(&mut snap));
        assert_eq!((snap.rows, snap.cols), (2, 10));
        assert_eq!(snap.cells.len(), 20);
    }

    #[test]
    fn one_cell_damage_copies_only_a_few_rows_on_a_large_pane() {
        let mut e = AlacrittyEmulator::new(60, 200, 0);
        let mut snap = GridSnapshot::default();
        assert!(e.grid_damage_snapshot_into(&mut snap));
        assert_eq!(
            snap.cells.len(),
            60 * 200,
            "the initial frame is full damage"
        );

        e.advance(b"x");
        assert!(e.grid_damage_snapshot_into(&mut snap));
        assert!(
            snap.damaged_rows.len() <= 2,
            "cursor movement damages at most its old and new rows"
        );
        assert!(snap.cells.len() <= 2 * 200);
        assert!(snap.cells.len() < 60 * 200);
    }

    #[test]
    fn out_of_bounds_damage_entries_are_dropped_or_clamped_before_cells_are_copied() {
        // THE-3459: an out-of-range span used to stay in `damaged_rows` while its
        // cells were skipped, so the compositor (which advances by
        // `right - left + 1` per entry) read later rows from the wrong offset.
        let mut damage = vec![
            (0, 0, 3),  // in bounds: kept as-is
            (9, 0, 3),  // row past the grid: dropped
            (1, 7, 9),  // left past the last column: dropped
            (1, 3, 2),  // inverted span: dropped
            (2, 2, 50), // right past the last column: clamped
            (3, 0, 0),  // single cell: kept
        ];
        retain_in_bounds_damage(&mut damage, 4, 6);
        assert_eq!(damage, vec![(0, 0, 3), (2, 2, 5), (3, 0, 0)]);
        // Every kept entry is a non-empty in-grid span, so the dense `cells`
        // length the snapshot produces equals the compositor's offset walk.
        let walk: usize = damage.iter().map(|&(_, l, r)| r - l + 1).sum();
        assert_eq!(walk, 4 + 4 + 1);
        assert!(damage.iter().all(|&(row, l, r)| row < 4 && l <= r && r < 6));
    }

    #[test]
    fn damage_snapshot_cells_stay_dense_against_damaged_rows() {
        let mut e = AlacrittyEmulator::new(5, 12, 0);
        let mut snap = GridSnapshot::default();
        assert!(e.grid_damage_snapshot_into(&mut snap));
        e.advance(b"ab\r\ncd");
        assert!(e.grid_damage_snapshot_into(&mut snap));
        let walk: usize = snap.damaged_rows.iter().map(|&(_, l, r)| r - l + 1).sum();
        assert_eq!(snap.cells.len(), walk);
    }

    #[test]
    fn production_damage_copy_filters_invalid_spans_and_keeps_later_cells_aligned() {
        let mut rows = vec![(9, 0, 1), (1, 8, 9), (2, 1, 2)];
        let mut cells = Vec::new();
        copy_damage_spans(&mut rows, 4, 6, &mut cells, |row, col| SnapCell {
            ch: char::from_digit((row * 10 + col) as u32, 36).unwrap(),
            fg: Default::default(),
            bg: Default::default(),
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
        });

        assert_eq!(rows, vec![(2, 1, 2)]);
        assert_eq!(
            cells.iter().map(|cell| cell.ch).collect::<Vec<_>>(),
            vec!['l', 'm']
        );
    }

    #[test]
    fn cursor_packing_round_trips_to_the_grid_edges() {
        for (row, col) in [(0u16, 0u16), (0, 65534), (65534, 0), (4095, 511)] {
            assert_eq!(unpack_cursor(pack_cursor(row, col)), (row, col));
            assert_ne!(
                pack_cursor(row, col),
                NO_SNAP_CURSOR,
                "a real position must never collide with the sentinel"
            );
        }
    }

    #[test]
    fn styled_rows_refuse_the_fast_path_so_color_survives() {
        let mut e = AlacrittyEmulator::new(24, 80, 0);
        e.advance(b"plain\r\n\x1b[31mred text\x1b[0m\r\n\x1b[1mbold\x1b[0m");
        // Unstyled rows blit fast...
        assert_eq!(
            e.row_text(0).map(|r| r.trim_end().to_string()),
            Some("plain".to_string())
        );
        assert_eq!(
            e.row_text(0).map(|r| r.chars().count()),
            Some(80),
            "fast-path rows are full width so stale cells get overwritten"
        );
        // ...but any colored/bold row must go cell-by-cell.
        assert_eq!(e.row_text(1), None, "colored row must not fast-path");
        assert_eq!(e.row_text(2), None, "bold row must not fast-path");
        let c = e.cell(1, 0).unwrap();
        assert_eq!(c.fg, CellColor::Indexed(1));
    }

    #[test]
    fn newline_advances_row() {
        let mut e = AlacrittyEmulator::new(24, 80, 0);
        e.advance(b"line1\r\nline2");
        assert_eq!(
            e.row_text(0).map(|r| r.trim_end().to_string()),
            Some("line1".to_string())
        );
        assert_eq!(
            e.row_text(1).map(|r| r.trim_end().to_string()),
            Some("line2".to_string())
        );
    }

    #[test]
    fn sgr_bold_and_color_are_captured() {
        let mut e = AlacrittyEmulator::new(24, 80, 0);
        e.advance(b"\x1b[1;31mX\x1b[0m");
        let c = e.cell(0, 0).unwrap();
        assert_eq!(c.text, "X");
        assert!(c.bold);
        assert_eq!(c.fg, CellColor::Indexed(1));
    }

    #[test]
    fn scrollback_view_reveals_history() {
        let mut e = AlacrittyEmulator::new(3, 20, 100);
        for i in 1..=6 {
            e.advance(format!("line{i}\r\n").as_bytes());
        }
        assert_eq!(e.scrollback(), 0);
        let tail: Vec<String> = (0..3)
            .map(|r| e.row_text(r).unwrap_or_default().trim_end().to_string())
            .collect();
        assert!(
            tail.iter().any(|l| l == "line5"),
            "tail shows recent: {tail:?}"
        );
        assert!(!tail.iter().any(|l| l == "line1"));

        e.scroll_up(100);
        assert!(e.scrollback() > 0, "offset advanced into history");
        let hist: Vec<String> = (0..3)
            .map(|r| e.row_text(r).unwrap_or_default().trim_end().to_string())
            .collect();
        assert!(
            hist.iter().any(|l| l == "line1"),
            "history shows line1: {hist:?}"
        );

        e.scroll_reset();
        assert_eq!(e.scrollback(), 0);
    }

    #[test]
    fn bounded_scrollback_stops_inside_one_long_wrapped_line() {
        let mut e = AlacrittyEmulator::new(2, 80, 1_000);
        e.advance("x".repeat(80 * 40).as_bytes());

        assert_eq!(
            e.scrollback_text_bounded(usize::MAX, true, 128),
            Some(Err(129))
        );
    }

    #[test]
    fn scroll_requests_beyond_i32_saturate_in_the_requested_direction() {
        // Regression: `n as isize` wrapped huge requests negative, so
        // `scroll_up(usize::MAX)` scrolled DOWN and `scroll_down(usize::MAX)`
        // scrolled UP one row.
        let mut e = AlacrittyEmulator::new(3, 20, 100);
        for i in 1..=10 {
            e.advance(format!("line{i}\r\n").as_bytes());
        }
        e.scroll_up(usize::MAX);
        assert!(
            e.scrollback() > 1,
            "scroll_up(MAX) reaches the top of history"
        );
        e.scroll_down(usize::MAX);
        assert_eq!(
            e.scrollback(),
            0,
            "scroll_down(MAX) returns to the live tail"
        );
        e.scroll_up(1);
        e.scroll_up(usize::MAX);
        assert_eq!(e.scrollback(), e.term.lock().grid().history_size());
        assert_eq!(
            e.row_text(0).unwrap_or_default().trim_end(),
            "line1",
            "a huge request from partway into history reaches its oldest row"
        );
        e.scroll_reset();
        e.scroll_up(1);
        e.scroll_down(1 << (usize::BITS - 1));
        assert_eq!(e.scrollback(), 0, "no negation overflow on the sign bit");
    }

    #[test]
    fn scrolled_view_stays_on_the_same_lines_when_output_arrives() {
        let mut e = AlacrittyEmulator::new(3, 20, 100);
        for i in 1..=8 {
            e.advance(format!("line{i}\r\n").as_bytes());
        }

        e.scroll_up(1);
        let pinned: Vec<String> = (0..3).map(|r| e.row_text(r).unwrap_or_default()).collect();
        assert!(e.scrollback() > 0, "one row enters scrollback");

        for i in 9..=12 {
            e.advance(format!("line{i}\r\n").as_bytes());
        }

        let after_output: Vec<String> = (0..3).map(|r| e.row_text(r).unwrap_or_default()).collect();
        assert_eq!(after_output, pinned, "new output must not move the view");
    }

    #[test]
    fn scrollback_text_returns_history_and_live_screen() {
        let mut e = AlacrittyEmulator::new(10, 80, 100);
        for i in 1..=30 {
            let ending = if i == 30 { "" } else { "\r\n" };
            e.advance(format!("line{i}{ending}").as_bytes());
        }

        let history = e.scrollback_text(100, false).expect("grid history");
        assert_eq!(
            history,
            (1..=20).map(|i| format!("line{i}")).collect::<Vec<_>>()
        );

        let all = e.scrollback_text(100, true).expect("grid history");
        assert_eq!(
            all,
            (1..=30).map(|i| format!("line{i}")).collect::<Vec<_>>()
        );
    }

    #[test]
    fn scrollback_text_does_not_duplicate_redraws() {
        let mut e = AlacrittyEmulator::new(10, 80, 100);
        for i in 1..=11 {
            e.advance(format!("history{i}\r\n").as_bytes());
        }
        e.advance(b"spinner\r\nstatus");
        for _ in 0..50 {
            e.advance(b"\r\x1b[1A\x1b[Jspinner\r\nstatus");
        }

        let lines = e.scrollback_text(100, true).expect("grid history");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.as_str() == "spinner")
                .count(),
            1
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.as_str() == "status")
                .count(),
            1
        );
    }

    #[test]
    fn scrollback_text_joins_soft_wrapped_rows() {
        let mut e = AlacrittyEmulator::new(3, 80, 100);
        let text = "x".repeat(300);
        e.advance(text.as_bytes());

        let lines = e.scrollback_text(100, true).expect("grid history");
        assert_eq!(lines, vec![text]);
    }

    #[test]
    fn scrollback_text_returns_wrapped_screen_lines_without_history() {
        let mut e = AlacrittyEmulator::new(3, 5, 100);
        e.advance(b"helloworld");
        assert_eq!(e.search_text(100), Some(vec!["helloworld".into()]));
        assert_eq!(e.scrollback_text(100, false), None);
    }

    #[test]
    fn locate_line_finds_a_line_in_history() {
        let mut e = AlacrittyEmulator::new(5, 40, 100);
        for i in 0..30 {
            e.advance(format!("line {i}\r\n").as_bytes());
        }

        let offset = e.locate_line("line 10", 100).expect("history line");
        e.scroll_down(usize::MAX / 2);
        e.scroll_up(offset);
        assert!(
            (0..5).any(|row| e
                .row_text(row)
                .is_some_and(|line| line.trim_end().contains("line 10"))),
            "line 10 should be visible after the exact jump"
        );
    }

    /// Rows are scanned bottom to top, so a wrapped row belongs to the row below
    /// it: joining it to the one above split every wrapped line and glued its
    /// tail to the previous line. Padding must not count against the limit.
    #[test]
    fn scrollback_text_joins_wrapped_rows_and_bounds_only_the_text() {
        let mut e = AlacrittyEmulator::new(3, 10, 100);
        let expected = ["before", "0123456789abcdefghijXYZ", "", "after"];
        e.advance(expected.join("\r\n").as_bytes());

        let text = e.scrollback_text(usize::MAX, true).expect("history");
        assert_eq!(text, expected);
        assert_eq!(e.search_text(usize::MAX).as_ref(), Some(&text));
        assert_eq!(e.scrollback_text(2, true).unwrap(), expected[2..]);

        let size = expected.join("\n").len();
        assert_eq!(
            e.scrollback_text_bounded(usize::MAX, true, size),
            Some(Ok(text))
        );
        assert_eq!(
            e.scrollback_text_bounded(usize::MAX, true, size - 1),
            Some(Err(size))
        );
    }

    #[test]
    fn locate_line_joins_a_300_col_wrapped_line() {
        let mut e = AlacrittyEmulator::new(5, 80, 100);
        let text = "x".repeat(300);
        e.advance(text.as_bytes());

        assert!(e.locate_line(&text, 0).is_some());
    }

    #[test]
    fn locate_line_span_reports_top_and_rows_of_a_wrapped_line() {
        let mut e = AlacrittyEmulator::new(5, 80, 100);
        let text = "x".repeat(300);
        e.advance(text.as_bytes());

        let (_, top, rows) = e.locate_line_span(&text, 0).expect("wrapped history line");
        assert!(rows >= 2);
        assert_eq!(top, 0, "top should be the first wrapped row");
    }

    #[test]
    fn locate_line_prefers_the_occurrence_nearest_the_hint() {
        let mut e = AlacrittyEmulator::new(5, 40, 100);
        for i in 0..30 {
            if i == 3 || i == 25 {
                e.advance(b"needle\r\n");
            } else {
                e.advance(format!("line {i}\r\n").as_bytes());
            }
        }

        let newest = e.locate_line("needle", 0).expect("newest occurrence");
        let oldest = e
            .locate_line("needle", usize::MAX)
            .expect("oldest occurrence");
        assert!(newest < oldest, "hint should select the nearer occurrence");
    }

    /// `SearchMatch::from_tail` of every line equal to `text`, oldest first,
    /// over the rendered text terminal search sources are built from
    /// (`scrollback_text(_, true)`; pins the cross-structure contract).
    fn rendered_from_tails(e: &AlacrittyEmulator, text: &str) -> Vec<usize> {
        let lines = e.scrollback_text(10_000, true).expect("grid history");
        let n = lines.len();
        (0..n)
            .filter(|&i| lines[i] == text)
            .map(|i| n - 1 - i)
            .collect()
    }

    #[test]
    fn locate_line_uses_logical_distance_when_duplicate_lines_cross_wrapped_output() {
        // Older copy, a 200-column line that wraps to 20 rows, the newer copy,
        // six more lines, then an unterminated prompt on the cursor row.
        let mut bytes = b"needle\r\n".to_vec();
        bytes.extend_from_slice(format!("{}\r\n", "w".repeat(200)).as_bytes());
        bytes.extend_from_slice(b"needle\r\n");
        for i in 0..6 {
            bytes.extend_from_slice(format!("x{i}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"$ ");
        let mut e = AlacrittyEmulator::new(5, 10, 100);
        e.advance(&bytes);

        let tails = rendered_from_tails(&e, "needle");
        assert_eq!(
            tails,
            vec![9, 7],
            "fixture: older copy 9 lines back, newer 7 (the prompt row counts)"
        );
        let newer = e.locate_line_span("needle", 7).expect("newer copy");
        let older = e.locate_line_span("needle", 9).expect("older copy");
        assert_ne!(newer.1, older.1, "fixture has two distinct matches");
        // Physical offsets are 3 (newer) and 24 (older): the old row-distance
        // rule would send hint 9 to the newer copy (|3-9| < |24-9|).
        assert_eq!(newer.1, -3);
        assert_eq!(older.1, -24);
        assert_eq!(e.locate_line_span("needle", 8).expect("tie").1, newer.1);
    }

    #[test]
    fn locate_line_ignores_blank_rows_below_the_prompt_after_clear() {
        let mut bytes = b"needle\r\n".to_vec();
        for i in 0..30 {
            bytes.extend_from_slice(format!("f{i}\r\n").as_bytes());
        }
        // `clear`: home + erase the screen, then the prompt lands on row 1 with
        // three blank rows below it.
        bytes.extend_from_slice(b"\x1b[H\x1b[2Jneedle\r\n$ ");
        let mut e = AlacrittyEmulator::new(5, 40, 100);
        e.advance(&bytes);

        let tails = rendered_from_tails(&e, "needle");
        assert_eq!(
            tails,
            vec![32, 1],
            "fixture: scrollback copy 32 back, screen copy 1 (below it the prompt)"
        );
        let screen_copy = e.locate_line_span("needle", 1).expect("screen copy");
        let old_copy = e.locate_line_span("needle", 18).expect("scrollback copy");
        assert_eq!(screen_copy.1, 0, "the on-screen copy is the newest");
        assert!(
            old_copy.1 < 0,
            "hint 18 is nearer the scrollback copy (|32-18| < |1-18|)"
        );
    }

    #[test]
    fn locate_line_is_none_on_the_alt_screen() {
        let mut e = AlacrittyEmulator::new(5, 40, 100);
        e.advance(b"history\r\n\x1b[?1049hvisible");

        assert_eq!(e.locate_line("history", 0), None);
    }

    #[test]
    fn locate_line_is_none_for_absent_text() {
        let mut e = AlacrittyEmulator::new(5, 40, 100);
        e.advance(b"present");

        assert_eq!(e.locate_line("absent", 0), None);
    }

    #[test]
    fn locate_line_large_wrapped_fixture_puts_line_on_screen() {
        let mut e = AlacrittyEmulator::new(10, 80, 1_000);
        for i in 0..200 {
            let line = if i == 50 {
                "w".repeat(300)
            } else {
                format!("line {i}")
            };
            e.advance(format!("{line}\r\n").as_bytes());
        }

        let offset = e.locate_line("line 120", 0).expect("fixture line");
        e.scroll_down(usize::MAX / 2);
        e.scroll_up(offset);
        assert!(
            (0..10).any(|row| e
                .row_text(row)
                .is_some_and(|line| line.trim_end().contains("line 120"))),
            "line 120 should land on screen despite the wrapped line 50"
        );
    }

    #[test]
    fn scrollback_text_is_unavailable_on_the_alt_screen() {
        let mut e = AlacrittyEmulator::new(10, 80, 100);
        for i in 0..20 {
            e.advance(format!("history{i}\r\n").as_bytes());
        }
        assert!(
            e.scrollback_text(100, true).is_some(),
            "primary screen has grid history"
        );
        e.advance(b"\x1b[?1049h");

        assert_eq!(e.scrollback_text(100, true), None);
    }

    #[test]
    fn cursor_visibility_follows_dectcem() {
        let mut emu = AlacrittyEmulator::new(4, 10, 100);
        assert!(emu.cursor_visible(), "shown by default");
        emu.advance(b"\x1b[?25l");
        assert!(!emu.cursor_visible());
        emu.advance(b"\x1b[?25h");
        assert!(emu.cursor_visible());
    }

    #[test]
    fn resize_changes_reported_size() {
        let mut e = AlacrittyEmulator::new(24, 80, 0);
        e.resize(40, 100);
        assert_eq!(e.size(), (40, 100));
    }

    #[test]
    fn emulator_positions_via_hvp_like_btop() {
        let mut emu = AlacrittyEmulator::new(10, 40, 0);
        emu.advance(b"\x1b[3;5fBTOP");
        assert_eq!(emu.cell(2, 4).unwrap().text, "B");
        assert_eq!(emu.cell(2, 7).unwrap().text, "P");
    }

    #[test]
    fn osc_title_is_captured_and_reset() {
        let mut e = AlacrittyEmulator::new(24, 80, 0);
        // No title until the app sets one.
        assert_eq!(e.title(), None);
        // OSC 2 (window title). Regression: EventProxy used to drop this and
        // title() was hardcoded None, so OSC-title features were dead.
        e.advance(b"\x1b]2;my session\x07");
        assert_eq!(e.title(), Some("my session".to_string()));
        // OSC 0 sets both icon + window title.
        e.advance(b"\x1b]0;another\x07");
        assert_eq!(e.title(), Some("another".to_string()));
        // A blank title reads as "none" so callers fall back to a derived name.
        e.advance(b"\x1b]2;\x07");
        assert_eq!(e.title(), None);
    }

    #[test]
    fn osc_title_is_shared_with_the_feeder() {
        // Both the loop-side `advance` and the reader-thread feeder drive the
        // same Term, so a title set through the feeder is visible via title().
        let e = AlacrittyEmulator::new(24, 80, 0);
        let mut feeder = e.feeder().expect("alacritty exposes a feeder");
        feeder.advance(b"\x1b]2;from feeder\x07");
        assert_eq!(e.title(), Some("from feeder".to_string()));
    }

    #[test]
    fn hostile_osc_titles_are_sanitized_and_bounded() {
        let mut e = AlacrittyEmulator::new(24, 80, 0);
        let hostile = format!("safe\u{202e}{}", "x".repeat(10_000));
        let wire = format!("\x1b]2;{hostile}\x07");
        e.advance(wire.as_bytes());
        let title = e.title().expect("title event should be retained");
        assert!(title.starts_with("safe"));
        assert!(!title.contains('\n'));
        assert!(!title.contains('\u{202e}'));
        assert!(title.chars().count() <= MAX_TERMINAL_TITLE_CHARS);
        assert_eq!(safe_terminal_title("line\n\u{202e}"), "line��");
    }

    #[test]
    fn osc8_uri_parameters_are_control_sequences_not_cell_content() {
        let mut e = AlacrittyEmulator::new(2, 40, 0);
        e.advance(
            b"\x1b]8;;javascript:alert(1)\x07bad1\x1b]8;;\x07\
              \x1b]8;;file:///etc/passwd\x07bad2\x1b]8;;\x07safe",
        );
        assert_eq!(e.title(), None);
        let row = e.row_text(0).expect("visible row");
        assert!(row.contains("bad1"));
        assert!(row.contains("bad2"));
        assert!(row.contains("safe"));
        assert!(!row.contains("javascript:"));
        assert!(!row.contains("file:///"));
    }

    #[test]
    fn narrowing_never_permanently_raises_the_history_cap() {
        let configured = 50;
        let ceiling = configured * HISTORY_REFLOW_FACTOR;
        let mut e = AlacrittyEmulator::new(10, 80, configured);
        let fill = |e: &mut AlacrittyEmulator, n: usize| {
            for i in 0..n {
                e.advance(format!("line {i} {}\r\n", "x".repeat(70)).as_bytes());
            }
        };
        fill(&mut e, 200);
        assert_eq!(e.history_len(), configured);
        // Squeezed to a few columns the reflow needs far more rows than the
        // cap, but the allowance is bounded by the fixed ceiling.
        e.resize(10, 3);
        assert!(e.config.scrolling_history <= ceiling);
        assert!(e.history_len() <= ceiling, "got {}", e.history_len());
        // Repeated squeeze/widen cycles never ratchet the limit upward.
        for _ in 0..3 {
            e.resize(10, 80);
            assert_eq!(e.config.scrolling_history, configured);
            assert!(e.history_len() <= configured);
            e.resize(10, 3);
            assert!(e.config.scrolling_history <= ceiling);
        }
        e.resize(10, 80);
        assert_eq!(e.config.scrolling_history, configured);
        // Output after widening is bounded by the configured limit again.
        fill(&mut e, 500);
        assert_eq!(e.history_len(), configured);
    }
}
