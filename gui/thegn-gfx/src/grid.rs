//! The terminal grid renderer.
//!
//! Input is [`GridSource`], a deliberately small neutral trait local to this
//! crate (`thegn-gui`'s `TermGrid` implements it over a `thegn-term`
//! snapshot). Output is **cell instances** (16 bytes each, see
//! [`crate::scene`]) in one pane [`DisplayList`].
//!
//! Design rules (see `gui/README.md`):
//!
//! - **No per-frame shaping.** Each distinct (cluster, bold/italic, size) is
//!   shaped once and kept in a cache; a frame only copies cached glyphs.
//! - **Pane-local, ring-addressed.** An instance stores `(column, row slot)`;
//!   the pane origin is the list's translate and the ring rotation is a
//!   uniform. Moving the pane (a splitter drag) or scrolling it N lines is a
//!   uniform write plus, for a scroll, the N rows that are new.
//! - **Row damage, content-hashed.** Each logical row keeps a 64-bit content
//!   hash (cells, attributes, cursor, highlight overrides). Only rows whose
//!   hash changed are rebuilt; a vertical shift of the whole screen is
//!   detected from the hashes (or told by [`GridRenderer::scroll`]) and
//!   becomes a ring rotation.
//! - **Occupied instances only.** Each channel is an append-with-slack pool:
//!   a row owns a run of instances, rewritten in place when it still fits,
//!   re-appended when it grew, and the pool is compacted when more than half
//!   of it is dead. The renderer draws exactly the pool, never fixed slots.
//! - **Procedural glyphs.** Box drawing, blocks, braille, sextants and
//!   Powerline symbols are rasterised to exact cell-sized masks
//!   ([`crate::boxdraw`]), cached per `(codepoint, cell w, cell h)`.
//! - **Attributes as quads.** Underline styles, strikeout and cursor bars are
//!   decoration quads placed from the font's metrics; selection and search
//!   highlights are their own quad layer so changing them never touches the
//!   glyphs.

use std::collections::HashMap;

use crate::atlas::{AtlasPage, AtlasSlot, GlyphAtlas};
use crate::boxdraw;
use crate::scene::{
    CELL_BORDER, CELL_CURLY, CELL_DASHED, CELL_DOTTED, CELL_DOUBLE, CELL_GLYPH_COLOR,
    CELL_GLYPH_LIGHT, CELL_GLYPH_RAW, CELL_SOLID, CellGlyph, CellLayer, CellQuad, DisplayList,
    GridGeometry, QuadInstance, Rect, Rgba,
};
use crate::text::{DecorationMetrics, FontFamily, LineMetrics, ShapedText, TextStyle, TextSystem};

/// One cell as the renderer sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cell<'a> {
    /// The grapheme cluster; empty or `" "` draws no glyph.
    pub text: &'a str,
    /// Foreground colour.
    pub fg: Rgba,
    /// Background colour.
    pub bg: Rgba,
    /// Bold face.
    pub bold: bool,
    /// Italic face.
    pub italic: bool,
    /// Underlined (a single underline unless [`CellExtra::underline`] says otherwise).
    pub underline: bool,
    /// Swap fg and bg.
    pub inverse: bool,
}

/// Cursor shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorShape {
    /// Full cell, drawn by inverting that cell (a hollow box when the pane
    /// is unfocused, see [`GridRenderer::set_focused`]).
    Block,
    /// A thin bar at the cell's left edge.
    Beam,
    /// A thin bar at the cell's bottom.
    Underline,
}

/// Cursor position and shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridCursor {
    /// Row, 0-based.
    pub row: u16,
    /// Column, 0-based.
    pub col: u16,
    /// Shape.
    pub shape: CursorShape,
}

/// Width class of a cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CellWidth {
    /// One column.
    #[default]
    Narrow,
    /// The left half of a double-width character; its glyph spans this cell
    /// and the next.
    Wide,
    /// The right half of a double-width character: draws no glyph of its own.
    Spacer,
}

/// Underline style (SGR 4:n).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnderlineStyle {
    /// No underline (unless [`Cell::underline`] asks for a single one).
    #[default]
    None,
    /// One line.
    Single,
    /// Two lines.
    Double,
    /// A wavy line.
    Curly,
    /// Dots.
    Dotted,
    /// Dashes.
    Dashed,
}

/// Per-cell data beyond [`Cell`]. Every field defaults to "nothing special",
/// so a source that has none of it implements nothing; build values with the
/// `with_*` methods (the struct is `#[non_exhaustive]` so it can grow).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CellExtra<'a> {
    /// Width class.
    pub width: CellWidth,
    /// Combining marks / zero-width joiners following the base character;
    /// shaped together with [`Cell::text`] as one cluster.
    pub marks: &'a str,
    /// Underline style; [`UnderlineStyle::None`] defers to [`Cell::underline`].
    pub underline: UnderlineStyle,
    /// Underline colour; `None` uses the foreground.
    pub underline_color: Option<Rgba>,
    /// Strikeout.
    pub strike: bool,
    /// Dim (faint): the foreground is blended toward the background.
    pub dim: bool,
    /// Hidden (conceal): nothing is drawn for the glyph or its decorations.
    pub hidden: bool,
}

impl<'a> CellExtra<'a> {
    /// Set the width class.
    pub const fn with_width(mut self, width: CellWidth) -> Self {
        self.width = width;
        self
    }
    /// Set the combining marks.
    pub const fn with_marks(mut self, marks: &'a str) -> Self {
        self.marks = marks;
        self
    }
    /// Set the underline style.
    pub const fn with_underline(mut self, underline: UnderlineStyle) -> Self {
        self.underline = underline;
        self
    }
    /// Set the underline colour.
    pub const fn with_underline_color(mut self, c: Option<Rgba>) -> Self {
        self.underline_color = c;
        self
    }
    /// Set strikeout.
    pub const fn with_strike(mut self, strike: bool) -> Self {
        self.strike = strike;
        self
    }
    /// Set dim.
    pub const fn with_dim(mut self, dim: bool) -> Self {
        self.dim = dim;
        self
    }
    /// Set hidden.
    pub const fn with_hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }
}

/// The renderer's view of a terminal grid.
pub trait GridSource {
    /// Row count.
    fn rows(&self) -> u16;
    /// Column count.
    fn cols(&self) -> u16;
    /// The cell at `(row, col)`; only called for in-range coordinates.
    fn cell(&self, row: u16, col: u16) -> Cell<'_>;
    /// The visible cursor, or `None` when hidden.
    fn cursor(&self) -> Option<GridCursor>;
    /// The pane's default background (drawn once as the pane quad).
    fn default_bg(&self) -> Rgba;
    /// Width class, combining marks and the extra attributes of a cell.
    /// The default reports nothing special.
    fn cell_extra(&self, _row: u16, _col: u16) -> CellExtra<'_> {
        CellExtra::default()
    }
}

/// Which rows changed since the last update.
#[derive(Clone, Copy, Debug)]
pub enum RowDamage<'a> {
    /// Everything (first frame, resize, font change). Rows whose content
    /// did not actually change are still skipped, by hash.
    All,
    /// Only these rows (out-of-range rows are ignored).
    Rows(&'a [u16]),
}

/// Counters for tests and the perf rollup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GridStats {
    /// Calls into [`TextSystem::shape`] (cache misses) over the lifetime.
    pub shaped: u64,
    /// Rows rebuilt over the lifetime.
    pub rows_built: u64,
    /// Damaged rows found unchanged by hash and skipped.
    pub rows_skipped: u64,
    /// Ring rotations (scrolls that did not rewrite the moved rows).
    pub scrolls: u64,
    /// Pool compactions.
    pub compactions: u64,
    /// Glyphs dropped because a bearing or size did not fit its packed field.
    pub oversize_glyphs: u64,
}

/// A selection / search highlight: cells `start..end` of one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellRange {
    /// Row, 0-based.
    pub row: u16,
    /// First column.
    pub start: u16,
    /// One past the last column.
    pub end: u16,
}

/// How one highlight layer paints.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HighlightStyle {
    /// Background colour (may be translucent).
    pub bg: Rgba,
    /// Replacement text colour inside the range ("inverse text"); `None`
    /// keeps the cell's own. Setting it rebuilds the covered rows' glyphs.
    pub fg: Option<Rgba>,
}

/// The highlight layers, painted in this order (later wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HighlightKind {
    /// Every search match.
    Search,
    /// The current search match.
    SearchCurrent,
    /// The mouse / keyboard selection.
    Selection,
}

impl HighlightKind {
    const ALL: [Self; 3] = [Self::Search, Self::SearchCurrent, Self::Selection];
    const fn index(self) -> usize {
        match self {
            Self::Search => 0,
            Self::SearchCurrent => 1,
            Self::Selection => 2,
        }
    }
}

/// The per-row segments of a selection from `(row, col)` `a` to `b`
/// (inclusive of both cells, in reading order or reversed). A **linear**
/// selection runs to the end of each row and from the start of the next; a
/// **block** selection is the same column span on every row.
pub fn selection_ranges(a: (u16, u16), b: (u16, u16), cols: u16, block: bool) -> Vec<CellRange> {
    let (lo, hi) = if (a.0, a.1) <= (b.0, b.1) {
        (a, b)
    } else {
        (b, a)
    };
    if block {
        let (c0, c1) = (a.1.min(b.1), a.1.max(b.1));
        return (lo.0..=hi.0)
            .map(|row| CellRange {
                row,
                start: c0,
                end: (c1 + 1).min(cols),
            })
            .collect();
    }
    (lo.0..=hi.0)
        .map(|row| CellRange {
            row,
            start: if row == lo.0 { lo.1 } else { 0 },
            end: if row == hi.0 {
                (hi.1 + 1).min(cols)
            } else {
                cols
            },
        })
        .filter(|r| r.start < r.end)
        .collect()
}

/// How far dim text is blended toward its background.
pub const DIM_MIX: f32 = 0.5;

/// The text colour on a block cursor: the cell's own background when it
/// contrasts with the cursor, else black or white by the cursor's luminance.
pub fn cursor_text_color(cell_bg: Rgba, default_bg: Rgba, cursor: Rgba) -> Rgba {
    let contrast = |a: Rgba, b: Rgba| {
        let (la, lb) = (a.luminance() + 0.05, b.luminance() + 0.05);
        la.max(lb) / la.min(lb)
    };
    let own = if cell_bg.is_transparent() || cell_bg == cursor {
        default_bg
    } else {
        cell_bg
    };
    if contrast(own, cursor) >= 3.0 {
        own
    } else if cursor.luminance() > 0.4 {
        Rgba::rgb8(0, 0, 0)
    } else {
        Rgba::rgb8(255, 255, 255)
    }
}

// ---- content hashing --------------------------------------------------------

const FX: u64 = 0x517c_c1b7_2722_0a95;

#[derive(Clone, Copy)]
struct Fx(u64);

impl Fx {
    fn word(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(FX);
    }
    fn bytes(&mut self, s: &[u8]) {
        let mut chunks = s.chunks_exact(8);
        for c in &mut chunks {
            self.word(u64::from_le_bytes(c.try_into().unwrap_or([0; 8])));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rest.len()].copy_from_slice(rest);
            self.word(u64::from_le_bytes(buf) ^ ((rest.len() as u64) << 56));
        }
        self.word(s.len() as u64);
    }
}

// ---- instance pools ---------------------------------------------------------

/// A row's run in one channel: `len` live instances in a region of `cap`.
#[derive(Clone, Copy, Debug, Default)]
struct Run {
    start: u32,
    len: u32,
    cap: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct SlotRuns {
    back: Run,
    front: Run,
    glyphs: Run,
}

/// Dead instances tolerated beyond half the live ones before compacting.
const POOL_SLACK: usize = 256;

/// Accessors for one instance channel of a list.
struct Ops<T: 'static> {
    slice: fn(&DisplayList) -> &[T],
    write: fn(&mut DisplayList, usize, &[T]),
    append: fn(&mut DisplayList, &[T]) -> usize,
    replace: fn(&mut DisplayList, &[T]),
}

const BACK: Ops<CellQuad> = Ops {
    slice: |l| l.cell_quads(CellLayer::Back),
    write: |l, s, v| l.write_cell_quads(CellLayer::Back, s, v),
    append: |l, v| l.append_cell_quads(CellLayer::Back, v),
    replace: |l, v| l.replace_cell_quads(CellLayer::Back, v),
};
const FRONT: Ops<CellQuad> = Ops {
    slice: |l| l.cell_quads(CellLayer::Front),
    write: |l, s, v| l.write_cell_quads(CellLayer::Front, s, v),
    append: |l, v| l.append_cell_quads(CellLayer::Front, v),
    replace: |l, v| l.replace_cell_quads(CellLayer::Front, v),
};
const GLYPHS: Ops<CellGlyph> = Ops {
    slice: |l| l.cell_glyphs(),
    write: |l, s, v| l.write_cell_glyphs(s, v),
    append: |l, v| l.append_cell_glyphs(v),
    replace: |l, v| l.replace_cell_glyphs(v),
};

/// Rewrite one row's run with `new`: in place when it fits (zeroing any
/// tail the row no longer uses), else abandon it and append a fresh run with
/// 25% slack. Writes of identical data are no-ops in the list.
fn write_run<T: Copy + Default + PartialEq>(
    list: &mut DisplayList,
    ops: &Ops<T>,
    run: &mut Run,
    new: &[T],
    scratch: &mut Vec<T>,
) {
    if new.len() <= run.cap as usize {
        let end = new.len().max(run.len as usize);
        scratch.clear();
        scratch.extend_from_slice(new);
        scratch.resize(end, T::default());
        if end > 0 {
            (ops.write)(list, run.start as usize, scratch);
        }
        run.len = new.len() as u32;
        return;
    }
    if run.len > 0 {
        scratch.clear();
        scratch.resize(run.len as usize, T::default());
        (ops.write)(list, run.start as usize, scratch);
    }
    let cap = new.len() + new.len() / 4 + 2;
    scratch.clear();
    scratch.extend_from_slice(new);
    scratch.resize(cap, T::default());
    let start = (ops.append)(list, scratch);
    *run = Run {
        start: start as u32,
        len: new.len() as u32,
        cap: cap as u32,
    };
}

/// Pack every live run to the front of the channel, dropping dead space.
fn compact<T: Copy + Default + PartialEq>(
    list: &mut DisplayList,
    ops: &Ops<T>,
    runs: &mut [&mut Run],
) {
    let old = (ops.slice)(list).to_vec();
    let mut packed: Vec<T> = Vec::with_capacity(old.len() / 2);
    for r in runs.iter_mut() {
        let start = packed.len();
        packed.extend_from_slice(&old[r.start as usize..(r.start + r.len) as usize]);
        // Keep a little slack so a slightly longer rewrite stays in place.
        packed.extend(std::iter::repeat_n(T::default(), 2));
        **r = Run {
            start: start as u32,
            len: r.len,
            cap: r.len + 2,
        };
    }
    (ops.replace)(list, &packed);
}

// ---- the renderer -----------------------------------------------------------

#[derive(Debug)]
struct CachedShape {
    shaped: ShapedText,
    touched: u64,
}

/// Most shaped clusters one renderer keeps; two generations of half each.
const SHAPE_CACHE_CAP: usize = 8192;

/// (style bits, size bits) → cluster → shaped glyphs.
type ShapeMap = HashMap<(u8, u32), HashMap<Box<str>, CachedShape>>;

/// A bounded shape cache in two generations: when `young` holds half of
/// `SHAPE_CACHE_CAP` it becomes `old` and the previous `old` is dropped; a
/// hit in `old` moves back to `young`. Dropping an entry never affects what is
/// on screen (instances copy the slot, the atlas pins it): the cluster is only
/// shaped again on its next use.
#[derive(Debug, Default)]
struct ShapeCache {
    young: ShapeMap,
    old: ShapeMap,
    n_young: usize,
    n_old: usize,
}

impl ShapeCache {
    fn len(&self) -> usize {
        self.n_young + self.n_old
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    /// Drop every shape that is not at font size `size_bits`.
    fn keep_size(&mut self, size_bits: u32) {
        self.young.retain(|k, _| k.1 == size_bits);
        self.old.retain(|k, _| k.1 == size_bits);
        self.recount();
    }

    /// Drop every shape `keep` refuses, in both generations.
    fn retain(&mut self, keep: impl Fn(&CachedShape) -> bool) {
        for map in [&mut self.young, &mut self.old] {
            map.retain(|_, by_text| {
                by_text.retain(|_, c| keep(c));
                !by_text.is_empty()
            });
        }
        self.recount();
    }

    fn recount(&mut self) {
        self.n_young = self.young.values().map(HashMap::len).sum();
        self.n_old = self.old.values().map(HashMap::len).sum();
    }

    /// The entry for `cluster`, made with `shape` on a miss; `true` when it
    /// was shaped by this call.
    fn get_or_insert_with(
        &mut self,
        style: (u8, u32),
        cluster: &str,
        frame: u64,
        shape: impl FnOnce() -> ShapedText,
    ) -> (&mut CachedShape, bool) {
        let mut missed = false;
        let in_young = self
            .young
            .get(&style)
            .is_some_and(|m| m.contains_key(cluster));
        if !in_young {
            let promoted = self
                .old
                .get_mut(&style)
                .and_then(|m| m.remove_entry(cluster));
            let (key, value) = if let Some(kv) = promoted {
                self.n_old -= 1;
                kv
            } else {
                missed = true;
                let shaped = shape();
                (
                    cluster.into(),
                    CachedShape {
                        shaped,
                        touched: frame,
                    },
                )
            };
            if self.n_young >= SHAPE_CACHE_CAP / 2 {
                self.old = std::mem::take(&mut self.young);
                self.n_old = self.n_young;
                self.n_young = 0;
            }
            self.n_young += 1;
            self.young.entry(style).or_default().insert(key, value);
        }
        let entry = self
            .young
            .get_mut(&style)
            .and_then(|m| m.get_mut(cluster))
            .expect("the cluster was found in or just added to `young`");
        (entry, missed)
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedProc {
    slot: AtlasSlot,
    touched: u64,
}

const STYLE_BOLD: u8 = 1;
const STYLE_ITALIC: u8 = 2;

/// Renders a [`GridSource`] into one pane [`DisplayList`].
#[derive(Debug)]
pub struct GridRenderer {
    font_size_px: f32,
    metrics: LineMetrics,
    deco: DecorationMetrics,
    origin: (f32, f32),
    /// An animation offset added to the origin (see [`GridRenderer::set_offset`]).
    offset: (f32, f32),
    /// `origin`/`offset` moved since the list's translate and clip were written.
    origin_dirty: bool,
    /// The list's generation as this renderer left it; a different value at
    /// the next update means the list was removed, recreated or written by
    /// someone else, so every row is rebuilt.
    list_generation: u64,
    cursor_color: Rgba,
    cursor_text: Option<Rgba>,
    focused: bool,
    focus_dirty: bool,
    rows: u16,
    cols: u16,
    default_bg: Rgba,
    last_cursor: Option<GridCursor>,
    needs_full: bool,
    /// Ring rotation: logical row `r` lives in slot `(r + ring) % rows`.
    ring: u32,
    row_hash: Vec<u64>,
    row_blank: Vec<bool>,
    slots: Vec<SlotRuns>,
    pending_scroll: i32,
    /// (style bits, size bits) → cluster → shaped glyphs, two generations,
    /// bounded.
    cache: ShapeCache,
    proc_cache: HashMap<(char, u32, u32), CachedProc>,
    seen_epoch: u64,
    seen_generation: u64,
    highlights: [(Vec<CellRange>, Option<HighlightStyle>); 3],
    /// Rows carrying a highlight that overrides the text colour.
    hl_rows: Vec<u16>,
    stats: GridStats,
    cluster: String,
    row_back: Vec<CellQuad>,
    row_front: Vec<CellQuad>,
    row_glyphs: Vec<CellGlyph>,
    scratch_q: Vec<CellQuad>,
    scratch_g: Vec<CellGlyph>,
    dirty_rows: Vec<u16>,
    new_hash: Vec<(u64, bool)>,
    rebuild: Vec<bool>,
    /// Row hashes and blank flags as they were before an inferred shift.
    pre_hash: Vec<u64>,
    pre_blank: Vec<bool>,
    /// Which rows the caller listed (or the renderer added) this update.
    is_dirty: Vec<bool>,
}

impl GridRenderer {
    /// A renderer for `font_size_px` (physical pixels) mono text.
    pub fn new(text: &mut dyn TextSystem, font_size_px: f32, cursor_color: Rgba) -> Self {
        let style = TextStyle::new(FontFamily::TerminalMono, font_size_px);
        Self {
            font_size_px,
            metrics: text.metrics(&style),
            deco: text.decoration_metrics(&style),
            origin: (0.0, 0.0),
            offset: (0.0, 0.0),
            origin_dirty: true,
            list_generation: 0,
            cursor_color,
            cursor_text: None,
            focused: true,
            focus_dirty: false,
            rows: 0,
            cols: 0,
            default_bg: Rgba::TRANSPARENT,
            last_cursor: None,
            needs_full: true,
            ring: 0,
            row_hash: Vec::new(),
            row_blank: Vec::new(),
            slots: Vec::new(),
            pending_scroll: 0,
            cache: ShapeCache::default(),
            proc_cache: HashMap::new(),
            seen_epoch: 0,
            seen_generation: text.generation(),
            highlights: Default::default(),
            hl_rows: Vec::new(),
            stats: GridStats::default(),
            cluster: String::new(),
            row_back: Vec::new(),
            row_front: Vec::new(),
            row_glyphs: Vec::new(),
            scratch_q: Vec::new(),
            scratch_g: Vec::new(),
            dirty_rows: Vec::new(),
            new_hash: Vec::new(),
            rebuild: Vec::new(),
            pre_hash: Vec::new(),
            pre_blank: Vec::new(),
            is_dirty: Vec::new(),
        }
    }

    /// Change the font size or refresh after a font-family change. The next
    /// [`Self::update`] rebuilds every row; cached shapes for other sizes are
    /// dropped (a zoom reshapes once).
    pub fn set_font_size(&mut self, text: &mut dyn TextSystem, font_size_px: f32) {
        let font_changed = text.generation() != self.seen_generation;
        if font_size_px != self.font_size_px || font_changed {
            self.font_size_px = font_size_px;
            let style = TextStyle::new(FontFamily::TerminalMono, font_size_px);
            self.metrics = text.metrics(&style);
            self.deco = text.decoration_metrics(&style);
            if font_changed {
                self.seen_generation = text.generation();
                self.cache.clear();
                self.proc_cache.clear();
            } else {
                self.cache.keep_size(font_size_px.to_bits());
            }
            self.needs_full = true;
        }
    }

    /// Forget what the target list holds: the next [`Self::update`] rewrites
    /// every row. Calling it is no longer required when the list was removed
    /// from the scene: [`Self::update`] notices a list whose generation is not
    /// the one it left (a recreated list never repeats one). It remains the
    /// way to force a rebuild for other reasons (a theme change).
    pub fn invalidate(&mut self) {
        self.needs_full = true;
        self.last_cursor = None;
    }

    /// The font size in physical pixels.
    pub fn font_size(&self) -> f32 {
        self.font_size_px
    }

    /// Move the pane's top-left corner (physical pixels). Costs a uniform
    /// write: instances are pane-local.
    pub fn set_origin(&mut self, x: f32, y: f32) {
        let o = (x.round(), y.round());
        if o != self.origin {
            self.origin = o;
            self.origin_dirty = true;
        }
    }

    /// An extra offset (physical pixels, may be fractional) added to the pane
    /// origin: the hook for slide and fade-in animations. It composes with
    /// [`Self::set_origin`] into the list's `translate` (and clip) and costs
    /// one uniform write; instances are untouched. Unlike a caller writing
    /// `list.translate` directly, it survives later updates.
    pub fn set_offset(&mut self, dx: f32, dy: f32) {
        if (dx, dy) != self.offset {
            self.offset = (dx, dy);
            self.origin_dirty = true;
        }
    }

    /// Whether the pane has input focus. An unfocused pane draws a block
    /// cursor as a hollow box.
    pub fn set_focused(&mut self, focused: bool) {
        if focused != self.focused {
            self.focused = focused;
            self.focus_dirty = true;
        }
    }

    /// The block cursor's fill and (optionally) text colour. `None` text
    /// derives one with [`cursor_text_color`].
    pub fn set_cursor_colors(&mut self, cursor: Rgba, text: Option<Rgba>) {
        if (cursor, text) != (self.cursor_color, self.cursor_text) {
            self.cursor_color = cursor;
            self.cursor_text = text;
            self.needs_full = true;
        }
    }

    /// Tell the renderer the viewport content moved `lines` rows **up** (new
    /// lines entered at the bottom; negative: moved down) since the last
    /// update. With it, a scroll rewrites only the rows listed as damaged
    /// (the new ones) and rotates the ring; without it, [`Self::update`]
    /// finds a shift by comparing row hashes.
    pub fn scroll(&mut self, lines: i32) {
        self.pending_scroll += lines;
    }

    /// Replace the highlight ranges of `kind` (`None` style clears them).
    /// Painting is a separate quad layer: changing it never re-uploads
    /// glyphs, except rows covered by a style with a text colour.
    pub fn set_highlights(
        &mut self,
        kind: HighlightKind,
        ranges: &[CellRange],
        style: Option<HighlightStyle>,
    ) {
        let slot = &mut self.highlights[kind.index()];
        if slot.0 == ranges && slot.1 == style {
            return;
        }
        let fg_rows = |ranges: &[CellRange], style: Option<HighlightStyle>| -> Vec<u16> {
            if style.is_some_and(|s| s.fg.is_some()) {
                ranges.iter().map(|r| r.row).collect()
            } else {
                Vec::new()
            }
        };
        let before = fg_rows(&slot.0, slot.1);
        slot.0.clear();
        slot.0.extend_from_slice(ranges);
        slot.1 = style;
        self.hl_rows.extend(before);
        self.hl_rows.extend(fg_rows(ranges, style));
    }

    /// Remove every highlight.
    pub fn clear_highlights(&mut self) {
        for k in HighlightKind::ALL {
            self.set_highlights(k, &[], None);
        }
    }

    /// Cell size `(w, h)` in physical pixels, rounded to whole pixels so
    /// every cell, background run and glyph origin is pixel-snapped (no
    /// seams between runs, crisp stems).
    pub fn cell_size(&self) -> (f32, f32) {
        (
            self.metrics.cell_advance.round().max(1.0),
            self.metrics.line_height.round().max(1.0),
        )
    }

    /// How many `(cols, rows)` fit in `w × h` physical pixels.
    pub fn fit(&self, w: f32, h: f32) -> (u16, u16) {
        let (cw, ch) = self.cell_size();
        (
            (w / cw).floor().max(1.0) as u16,
            (h / ch).floor().max(1.0) as u16,
        )
    }

    /// Counters.
    pub fn stats(&self) -> GridStats {
        self.stats
    }

    /// Shaped clusters this renderer holds in its cache; bounded by an
    /// internal cap.
    pub fn cached_shapes(&self) -> usize {
        self.cache.len()
    }

    fn slot_of(&self, row: u16) -> u16 {
        ((u32::from(row) + self.ring) % u32::from(self.rows.max(1))) as u16
    }

    /// Drop cached shapes whose atlas slot was evicted, and everything when
    /// the font set changed. Glyphs a retained list still shows are pinned in
    /// the atlas, so no instance in the list can be stale; only these caches.
    fn sync_caches(&mut self, text: &dyn TextSystem, atlas: &GlyphAtlas) {
        if text.generation() != self.seen_generation {
            self.seen_generation = text.generation();
            self.cache.clear();
            self.proc_cache.clear();
            self.needs_full = true;
        }
        self.sync_epoch(atlas);
    }

    /// Drop cached slots on evicted shelves if the atlas evicted anything
    /// since the last look. Called at the start of an update **and before
    /// every cache hit**: an eviction can happen in the middle of an update
    /// (a later row's new glyph evicts a shelf an earlier lookup is about to
    /// hit), and a hit on a dead slot would put another glyph's texels on
    /// screen and keep them there. The common case is one integer compare.
    fn sync_epoch(&mut self, atlas: &GlyphAtlas) {
        if atlas.epoch() != self.seen_epoch {
            self.seen_epoch = atlas.epoch();
            self.cache
                .retain(|c| c.shaped.glyphs.iter().all(|g| atlas.is_live(&g.slot)));
            self.proc_cache.retain(|_, c| atlas.is_live(&c.slot));
        }
    }

    /// Bring `list` up to date with `src`.
    ///
    /// Reads only the rows that may have changed: those in `damage`, the rows
    /// the cursor left and entered, and rows whose highlight overrides moved.
    /// Rows whose content hash is unchanged are skipped.
    ///
    /// The renderer owns the list's cell channels, its grid geometry, and its
    /// `translate`/`clip` **only when the origin or offset changed**; a caller
    /// may animate `translate` itself between updates (or use
    /// [`Self::set_offset`]). A list that is not the one the previous update
    /// left (removed from the scene and recreated, or written to by someone
    /// else) is detected by its generation and rebuilt whole.
    pub fn update(
        &mut self,
        src: &dyn GridSource,
        damage: RowDamage<'_>,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        list: &mut DisplayList,
    ) {
        if list.generation() != self.list_generation {
            self.needs_full = true;
        }
        self.update_rows(src, damage, text, atlas, list);
        self.list_generation = list.generation();
    }

    fn update_rows(
        &mut self,
        src: &dyn GridSource,
        damage: RowDamage<'_>,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        list: &mut DisplayList,
    ) {
        let (rows, cols) = (src.rows(), src.cols());
        self.sync_caches(text, atlas);
        let default_bg = src.default_bg();
        let full = self.needs_full
            || rows != self.rows
            || cols != self.cols
            || default_bg != self.default_bg;
        let (cw, ch) = self.cell_size();
        if full {
            self.rows = rows;
            self.cols = cols;
            self.default_bg = default_bg;
            self.needs_full = false;
            self.ring = 0;
            self.pending_scroll = 0;
            self.row_hash.clear();
            self.row_hash.resize(rows as usize, 0);
            self.row_blank.clear();
            self.row_blank.resize(rows as usize, false);
            self.slots.clear();
            self.slots.resize(rows as usize, SlotRuns::default());
            list.clear_cells();
            self.origin_dirty = true;
            let pane = Rect::new(0.0, 0.0, cw * f32::from(cols), ch * f32::from(rows));
            list.reserve_slots(1, 0);
            list.write_quads(0, &[QuadInstance::solid(pane, default_bg)]);
        }
        let baseline = self.metrics.baseline.round().max(0.0);
        if self.origin_dirty {
            self.origin_dirty = false;
            let (x, y) = (self.origin.0 + self.offset.0, self.origin.1 + self.offset.1);
            list.clip = Some(Rect::new(x, y, cw * f32::from(cols), ch * f32::from(rows)));
            list.translate = [x, y];
        }
        if rows == 0 || cols == 0 {
            list.grid = Some(GridGeometry {
                cell: [cw, ch],
                rows: 0,
                row_offset: 0,
                baseline,
            });
            return;
        }
        let cursor = src.cursor();

        // Rows that must be looked at.
        let mut dirty = std::mem::take(&mut self.dirty_rows);
        dirty.clear();
        match damage {
            _ if full => dirty.extend(0..rows),
            RowDamage::All => dirty.extend(0..rows),
            RowDamage::Rows(r) => dirty.extend(r.iter().copied().filter(|&r| r < rows)),
        }
        let old_cursor = self.last_cursor;
        if cursor != self.last_cursor || self.focus_dirty {
            dirty.extend(self.last_cursor.map(|c| c.row).filter(|&r| r < rows));
            dirty.extend(cursor.map(|c| c.row).filter(|&r| r < rows));
            self.last_cursor = cursor;
            self.focus_dirty = false;
        }
        dirty.extend(self.hl_rows.drain(..).filter(|&r| r < rows));
        dirty.sort_unstable();
        dirty.dedup();

        self.rebuild.clear();
        self.rebuild.resize(rows as usize, false);
        self.hash_dirty_rows(src, &dirty, cursor);
        self.is_dirty.clear();
        self.is_dirty.resize(rows as usize, false);
        for &r in &dirty {
            self.is_dirty[r as usize] = true;
        }
        let (mut shift, hinted) = if full {
            (0, false)
        } else {
            self.detect_shift(&dirty, rows)
        };
        if shift != 0 && !hinted && !self.shift_pays(shift, rows) {
            shift = 0;
        }
        if shift != 0 {
            self.pre_hash.clone_from(&self.row_hash);
            self.pre_blank.clone_from(&self.row_blank);
            self.apply_shift(shift, rows);
            // The row that carried the old cursor moved: its instances hold
            // the cursor's styling, so it must be rebuilt where it landed.
            if let Some(c) = old_cursor {
                let r = i32::from(c.row) - shift;
                if (0..i32::from(rows)).contains(&r) {
                    self.row_hash[r as usize] = 0;
                }
            }
            // The row the cursor is on now was never drawn with it unless it
            // was rebuilt, whatever it held before the rotation.
            if let Some(c) = cursor.filter(|c| c.row < rows) {
                self.row_hash[c.row as usize] = 0;
            }
            if !hinted {
                // An inferred shift moved EVERY row's instances, but only the
                // listed rows are known to have changed. A row that was not
                // listed is unchanged, so its true content is what it hashed
                // to before the rotation: if the rotation put another row's
                // hash there (a fixed header or footer, a split window),
                // restore the true hash and rebuild it.
                for r in 0..rows as usize {
                    if !self.is_dirty[r] && self.row_hash[r] != self.pre_hash[r] {
                        self.row_hash[r] = self.pre_hash[r];
                        self.row_blank[r] = self.pre_blank[r];
                        self.rebuild[r] = true;
                    }
                }
            }
        }
        // Every dirty row is checked against the (shifted) old hash.
        for &r in &dirty {
            let (h, blank) = self.new_hash[r as usize];
            if h != self.row_hash[r as usize] {
                self.rebuild[r as usize] = true;
            } else {
                self.stats.rows_skipped += 1;
            }
            self.row_hash[r as usize] = h;
            self.row_blank[r as usize] = blank;
        }
        // Rows that came from outside the old screen have no content yet.
        for r in 0..rows as usize {
            if self.row_hash[r] == 0 {
                self.rebuild[r] = true;
            }
        }
        list.grid = Some(GridGeometry {
            cell: [cw, ch],
            rows: u32::from(rows),
            row_offset: self.ring,
            baseline,
        });
        for r in 0..rows {
            if self.rebuild[r as usize] {
                if self.row_hash[r as usize] == 0 {
                    // Not hashed above (an exposed row the caller did not list).
                    let (h, b) = self.hash_row(src, r, cursor);
                    self.row_hash[r as usize] = h;
                    self.row_blank[r as usize] = b;
                }
                self.build_row(src, r, cursor, text, atlas, list);
            }
        }
        self.dirty_rows = dirty;
        self.maybe_compact(list);
        self.paint_highlights(list);
    }

    /// Hash `dirty` rows into `new_hash` (index = row).
    fn hash_dirty_rows(&mut self, src: &dyn GridSource, dirty: &[u16], cursor: Option<GridCursor>) {
        self.new_hash.clear();
        self.new_hash.resize(self.rows as usize, (0, false));
        for &r in dirty {
            self.new_hash[r as usize] = self.hash_row(src, r, cursor);
        }
    }

    /// The vertical shift (content moved up by `k > 0`) to apply, from the
    /// caller's hint or inferred from the hashes; 0 for none. The flag says
    /// whether it was hinted: a hint is a contract (rows not listed moved
    /// with the content), an inferred shift is verified against the rows that
    /// were not listed.
    fn detect_shift(&mut self, dirty: &[u16], rows: u16) -> (i32, bool) {
        let hint = std::mem::take(&mut self.pending_scroll);
        if hint != 0 {
            return (hint.clamp(-i32::from(rows), i32::from(rows)), true);
        }
        if rows < 8 || dirty.len() < (rows as usize / 2).max(8) {
            return (0, false);
        }
        // Vote on k with new[r] == old[r + k], over non-blank dirty rows.
        let mut by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
        for (q, &h) in self.row_hash.iter().enumerate() {
            if h != 0 && !self.row_blank[q] {
                by_hash.entry(h).or_default().push(q);
            }
        }
        let mut votes: HashMap<i32, usize> = HashMap::new();
        let mut voters = 0;
        for &r in dirty {
            let (h, blank) = self.new_hash[r as usize];
            if blank {
                continue;
            }
            voters += 1;
            if let Some(olds) = by_hash.get(&h) {
                for &q in olds.iter().take(4) {
                    let k = q as i32 - i32::from(r);
                    if k != 0 {
                        *votes.entry(k).or_default() += 1;
                    }
                }
            }
        }
        let k = match votes
            .into_iter()
            .max_by_key(|&(k, v)| (v, std::cmp::Reverse(k.abs())))
        {
            Some((k, v)) if v >= 3 && v * 2 >= voters => k,
            _ => 0,
        };
        (k, false)
    }

    /// Whether rotating by `k` rebuilds fewer rows than it saves. A region
    /// scroll rotates the whole ring, so every unlisted row outside the region
    /// must be rebuilt where the rotation put the wrong content; when that
    /// costs as much as the listed rows it saves, the shift is not worth it.
    fn shift_pays(&self, k: i32, rows: u16) -> bool {
        let n = i32::from(rows);
        let (mut saved, mut broken) = (0usize, 0usize);
        for r in 0..n {
            let q = r + k;
            let moved = if (0..n).contains(&q) {
                Some(self.row_hash[q as usize])
            } else {
                None
            };
            if self.is_dirty[r as usize] {
                let h = self.new_hash[r as usize].0;
                if moved == Some(h) && h != self.row_hash[r as usize] {
                    saved += 1;
                }
            } else if moved != Some(self.row_hash[r as usize]) {
                broken += 1;
            }
        }
        saved > broken
    }

    /// Rotate the ring by `k` rows and slide the old hashes to match (the
    /// caller has saved the pre-shift hashes in `pre_hash`/`pre_blank`).
    fn apply_shift(&mut self, k: i32, rows: u16) {
        let n = i32::from(rows);
        let k = k.clamp(-n, n);
        self.ring = (self.ring as i32 + k).rem_euclid(n) as u32;
        // `pre_hash`/`pre_blank` hold the hashes from before the rotation.
        for r in 0..n {
            let q = r + k;
            let ok = (0..n).contains(&q);
            self.row_hash[r as usize] = if ok { self.pre_hash[q as usize] } else { 0 };
            self.row_blank[r as usize] = ok && self.pre_blank[q as usize];
        }
        self.stats.scrolls += 1;
    }

    fn hl_fg(&self, row: u16, col: u16) -> Option<Rgba> {
        let mut out = None;
        for (ranges, style) in &self.highlights {
            let Some(fg) = style.and_then(|s| s.fg) else {
                continue;
            };
            if ranges
                .iter()
                .any(|r| r.row == row && (r.start..r.end).contains(&col))
            {
                out = Some(fg);
            }
        }
        out
    }

    fn row_has_hl_fg(&self, row: u16) -> bool {
        self.highlights.iter().any(|(ranges, style)| {
            style.is_some_and(|s| s.fg.is_some()) && ranges.iter().any(|r| r.row == row)
        })
    }

    /// Hash of everything that decides row `row`'s instances. Never 0.
    fn hash_row(&self, src: &dyn GridSource, row: u16, cursor: Option<GridCursor>) -> (u64, bool) {
        let mut h = Fx(0);
        let mut blank = true;
        let hl = self.row_has_hl_fg(row);
        let dbg = src.default_bg();
        for col in 0..self.cols {
            let c = src.cell(row, col);
            let e = src.cell_extra(row, col);
            h.bytes(c.text.as_bytes());
            if !e.marks.is_empty() {
                h.bytes(e.marks.as_bytes());
            }
            h.word(u64::from(c.fg.pack()) | u64::from(c.bg.pack()) << 32);
            let attrs = u64::from(c.bold)
                | u64::from(c.italic) << 1
                | u64::from(c.underline) << 2
                | u64::from(c.inverse) << 3
                | (e.width as u64) << 4
                | (e.underline as u64) << 6
                | u64::from(e.strike) << 9
                | u64::from(e.dim) << 10
                | u64::from(e.hidden) << 11;
            h.word(attrs);
            if let Some(u) = e.underline_color {
                h.word(u64::from(u.pack()) | 1 << 40);
            }
            if hl && let Some(f) = self.hl_fg(row, col) {
                h.word(u64::from(f.pack()) | 1 << 41);
            }
            blank &= (c.text.is_empty() || c.text == " ")
                && c.bg == dbg
                && !c.underline
                && e.underline == UnderlineStyle::None
                && !e.strike
                && !c.inverse;
        }
        if let Some(k) = cursor.filter(|k| k.row == row) {
            h.word(
                u64::from(k.col) | (k.shape as u64) << 16 | u64::from(self.focused) << 20 | 1 << 50,
            );
            blank = false;
        }
        (h.0 | 1, blank)
    }

    fn maybe_compact(&mut self, list: &mut DisplayList) {
        let over = |len: usize, live: usize| len > live + live / 2 + POOL_SLACK;
        let mut compacted = false;
        let live: usize = self.slots.iter().map(|s| s.back.len as usize).sum();
        if over(list.cell_quads(CellLayer::Back).len(), live) {
            let mut runs: Vec<&mut Run> = self.slots.iter_mut().map(|s| &mut s.back).collect();
            compact(list, &BACK, &mut runs);
            compacted = true;
        }
        let live: usize = self.slots.iter().map(|s| s.front.len as usize).sum();
        if over(list.cell_quads(CellLayer::Front).len(), live) {
            let mut runs: Vec<&mut Run> = self.slots.iter_mut().map(|s| &mut s.front).collect();
            compact(list, &FRONT, &mut runs);
            compacted = true;
        }
        let live: usize = self.slots.iter().map(|s| s.glyphs.len as usize).sum();
        if over(list.cell_glyphs().len(), live) {
            let mut runs: Vec<&mut Run> = self.slots.iter_mut().map(|s| &mut s.glyphs).collect();
            compact(list, &GLYPHS, &mut runs);
            compacted = true;
        }
        if compacted {
            self.stats.compactions += 1;
        }
    }

    /// Rewrite the highlight layer (screen cells → physical slots).
    fn paint_highlights(&mut self, list: &mut DisplayList) {
        // The ring may have moved the slots even when the ranges did not.
        let mut quads = std::mem::take(&mut self.scratch_q);
        quads.clear();
        for kind in HighlightKind::ALL {
            let (ranges, style) = &self.highlights[kind.index()];
            let Some(style) = style else { continue };
            for r in ranges
                .iter()
                .filter(|r| r.row < self.rows && r.start < r.end.min(self.cols))
            {
                let end = r.end.min(self.cols);
                quads.push(CellQuad::run(
                    r.start,
                    self.slot_of(r.row),
                    end - r.start,
                    style.bg,
                ));
            }
        }
        list.replace_cell_quads(CellLayer::Sel, &quads);
        self.scratch_q = quads;
    }

    /// The procedural mask slot for `c` at this cell size, rasterised once.
    fn procedural(
        &mut self,
        c: char,
        cw: u32,
        ch: u32,
        atlas: &mut GlyphAtlas,
    ) -> Option<AtlasSlot> {
        self.sync_epoch(atlas);
        let frame = atlas.frame();
        if let Some(p) = self.proc_cache.get_mut(&(c, cw, ch)) {
            if p.touched != frame {
                atlas.touch(&p.slot);
                p.touched = frame;
            }
            return Some(p.slot);
        }
        let mask = boxdraw::rasterize(c, cw, ch)?;
        // A refused insert is not cached: the font's glyph is used meanwhile.
        let slot = atlas.insert(AtlasPage::Mask, mask.w, mask.h, &mask.data)?;
        self.proc_cache.insert(
            (c, cw, ch),
            CachedProc {
                slot,
                touched: frame,
            },
        );
        Some(slot)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_row(
        &mut self,
        src: &dyn GridSource,
        row: u16,
        cursor: Option<GridCursor>,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        list: &mut DisplayList,
    ) {
        self.stats.rows_built += 1;
        let (cols, slot) = (self.cols, self.slot_of(row));
        let (cwf, chf) = self.cell_size();
        let (cw, ch) = (cwf as u32, chf as u32);
        let baseline = self.metrics.baseline.round() as i32;
        let default_bg = src.default_bg();
        let size_bits = self.font_size_px.to_bits();
        let stroke = self.deco.thickness.round().max(1.0) as u32;
        let hl = self.row_has_hl_fg(row);
        let frame = atlas.frame();

        self.row_back.clear();
        self.row_front.clear();
        self.row_glyphs.clear();
        // Open runs: start column and colour (and style, for underlines).
        let mut bg_run: Option<(u16, Rgba)> = None;
        let mut ul_run: Option<(u16, UnderlineStyle, Rgba)> = None;
        let mut st_run: Option<(u16, Rgba)> = None;
        let cursor_here = cursor.filter(|k| k.row == row);
        // Columns a block cursor inverts (two on a wide character).
        let mut cursor_cols = (u16::MAX, u16::MAX);
        if let Some(k) = cursor_here {
            let wide = k.col + 1 < cols && src.cell_extra(row, k.col).width == CellWidth::Wide;
            cursor_cols = (k.col, if wide { k.col + 1 } else { k.col });
        }

        for col in 0..=cols {
            // `col == cols` is a sentinel that closes the open runs.
            let (cell, extra) = if col < cols {
                (Some(src.cell(row, col)), src.cell_extra(row, col))
            } else {
                (None, CellExtra::default())
            };
            let (mut fg, mut bg) = cell.map_or((default_bg, default_bg), |c| {
                if c.inverse {
                    (c.bg, c.fg)
                } else {
                    (c.fg, c.bg)
                }
            });
            if extra.dim {
                fg = fg.mix(bg, DIM_MIX);
            }
            if hl && let Some(f) = self.hl_fg(row, col) {
                fg = f;
            }
            let on_block = cursor_here.is_some_and(|k| k.shape == CursorShape::Block)
                && self.focused
                && (cursor_cols.0..=cursor_cols.1).contains(&col);
            if on_block {
                fg = self
                    .cursor_text
                    .unwrap_or_else(|| cursor_text_color(bg, default_bg, self.cursor_color));
                bg = self.cursor_color;
            }
            let hidden = extra.hidden;
            // What this cell's text is drawn on (for the contrast curve).
            let on = if bg.is_transparent() { default_bg } else { bg };
            // Backgrounds: runs of equal non-default colour.
            let want_bg = (cell.is_some() && bg != default_bg).then_some(bg);
            if bg_run.map(|r| r.1) != want_bg {
                if let Some((start, color)) = bg_run.take() {
                    self.row_back
                        .push(CellQuad::run(start, slot, col - start, color));
                }
                bg_run = want_bg.map(|c| (col, c));
            }
            // Underline runs of equal style and colour.
            let ul_style = match (extra.underline, cell.is_some_and(|c| c.underline)) {
                (UnderlineStyle::None, true) => UnderlineStyle::Single,
                (s, _) => s,
            };
            let ul_color = extra.underline_color.unwrap_or(fg);
            let want_ul = (cell.is_some() && !hidden && ul_style != UnderlineStyle::None)
                .then_some((ul_style, ul_color));
            if ul_run.map(|r| (r.1, r.2)) != want_ul {
                if let Some((start, style, color)) = ul_run.take() {
                    self.push_underline(
                        start,
                        col - start,
                        slot,
                        style,
                        color,
                        baseline,
                        stroke,
                        ch,
                    );
                }
                ul_run = want_ul.map(|(s, c)| (col, s, c));
            }
            let want_st = (cell.is_some() && !hidden && extra.strike).then_some(fg);
            if st_run.map(|r| r.1) != want_st {
                if let Some((start, color)) = st_run.take() {
                    let y = ((baseline as f32 + self.deco.strike_top).round() as i32)
                        .clamp(0, ch as i32 - stroke as i32)
                        .min(255) as u8;
                    self.row_front.push(CellQuad::new(
                        start,
                        slot,
                        col - start,
                        0,
                        y,
                        0,
                        stroke.min(255) as u8,
                        CELL_SOLID,
                        0,
                        color,
                    ));
                }
                st_run = want_st.map(|c| (col, c));
            }
            let Some(cell) = cell else { break };
            if let Some(k) = cursor_here.filter(|k| k.col == col) {
                self.push_cursor(
                    k.shape,
                    col,
                    slot,
                    cursor_cols.1 - cursor_cols.0 + 1,
                    stroke,
                    cw,
                    ch,
                );
            }
            if hidden
                || extra.width == CellWidth::Spacer
                || (cell.text.is_empty() && extra.marks.is_empty())
                || (cell.text == " " && extra.marks.is_empty())
            {
                continue;
            }
            // Procedural glyphs: a lone box-drawing / block / braille / … char.
            let mut chars = cell.text.chars();
            if let (Some(c), None, true) = (chars.next(), chars.next(), extra.marks.is_empty())
                && boxdraw::is_procedural(c)
                && let Some(s) = self.procedural(c, cw, ch, atlas)
            {
                push_glyph(
                    &mut self.row_glyphs,
                    &mut self.stats,
                    col,
                    slot,
                    0,
                    0,
                    &s,
                    fg,
                    CELL_GLYPH_RAW,
                );
                continue;
            }
            // Re-check liveness before any hit: an earlier cell of this very
            // update may have evicted the shelf a cached shape points at.
            self.sync_epoch(atlas);
            let bits = (u8::from(cell.bold) * STYLE_BOLD) | (u8::from(cell.italic) * STYLE_ITALIC);
            let key: &str = if extra.marks.is_empty() {
                cell.text
            } else {
                self.cluster.clear();
                self.cluster.push_str(cell.text);
                self.cluster.push_str(extra.marks);
                &self.cluster
            };
            let size_px = self.font_size_px;
            let (entry, missed) =
                self.cache
                    .get_or_insert_with((bits, size_bits), key, frame, || {
                        let style = TextStyle {
                            family: FontFamily::TerminalMono,
                            size_px,
                            bold: cell.bold,
                            italic: cell.italic,
                        };
                        text.shape(key, &style, atlas)
                    });
            if missed {
                self.stats.shaped += 1;
            }
            if entry.touched != frame {
                for g in &entry.shaped.glyphs {
                    atlas.touch(&g.slot);
                }
                entry.touched = frame;
            }
            // A wide glyph is centred in its two cells when its advance differs.
            let centre = if extra.width == CellWidth::Wide {
                ((2.0 * cwf - entry.shaped.advance) / 2.0).round() as i32
            } else {
                0
            };
            // Light text on a darker ground gets the thinning contrast curve.
            let light = if fg.luminance() > on.luminance() {
                CELL_GLYPH_LIGHT
            } else {
                0
            };
            for g in &entry.shaped.glyphs {
                let flags = light
                    | if g.slot.page == AtlasPage::Color {
                        CELL_GLYPH_COLOR
                    } else {
                        0
                    };
                push_glyph(
                    &mut self.row_glyphs,
                    &mut self.stats,
                    col,
                    slot,
                    g.x + centre,
                    g.y,
                    &g.slot,
                    fg,
                    flags,
                );
            }
        }
        let (s, mut scratch_q, mut scratch_g) = (
            slot as usize,
            std::mem::take(&mut self.scratch_q),
            std::mem::take(&mut self.scratch_g),
        );
        let runs = &mut self.slots[s];
        write_run(list, &BACK, &mut runs.back, &self.row_back, &mut scratch_q);
        write_run(
            list,
            &FRONT,
            &mut runs.front,
            &self.row_front,
            &mut scratch_q,
        );
        write_run(
            list,
            &GLYPHS,
            &mut runs.glyphs,
            &self.row_glyphs,
            &mut scratch_g,
        );
        self.scratch_q = scratch_q;
        self.scratch_g = scratch_g;
    }

    #[allow(clippy::too_many_arguments)]
    fn push_underline(
        &mut self,
        start: u16,
        span: u16,
        slot: u16,
        style: UnderlineStyle,
        color: Rgba,
        baseline: i32,
        stroke: u32,
        ch: u32,
    ) {
        let (h, code) = match style {
            UnderlineStyle::None => return,
            UnderlineStyle::Single => (stroke, CELL_SOLID),
            UnderlineStyle::Double => (3 * stroke, CELL_DOUBLE),
            UnderlineStyle::Curly => (3 * stroke, CELL_CURLY),
            UnderlineStyle::Dotted => (stroke, CELL_DOTTED),
            UnderlineStyle::Dashed => (stroke, CELL_DASHED),
        };
        let h = h.min(ch);
        let y =
            ((baseline as f32 + self.deco.underline_top).round() as i32).clamp(0, (ch - h) as i32);
        self.row_front.push(CellQuad::new(
            start,
            slot,
            span,
            0,
            y.min(255) as u8,
            0,
            h.min(255) as u8,
            code,
            0,
            color,
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn push_cursor(
        &mut self,
        shape: CursorShape,
        col: u16,
        slot: u16,
        span: u16,
        stroke: u32,
        cw: u32,
        ch: u32,
    ) {
        let bar = stroke.clamp(2, 255);
        let q = match (shape, self.focused) {
            // Focused block: drawn by inverting the cell, nothing to add.
            (CursorShape::Block, true) => return,
            (CursorShape::Block, false) => CellQuad::new(
                col,
                slot,
                span,
                0,
                0,
                0,
                0,
                CELL_BORDER,
                stroke.clamp(1, 255) as u8,
                self.cursor_color,
            ),
            (CursorShape::Beam, _) => CellQuad::new(
                col,
                slot,
                1,
                0,
                0,
                bar.min(cw).min(255) as u8,
                0,
                CELL_SOLID,
                0,
                self.cursor_color,
            ),
            (CursorShape::Underline, _) => CellQuad::new(
                col,
                slot,
                span,
                0,
                (ch - bar.min(ch)).min(255) as u8,
                0,
                bar.min(ch).min(255) as u8,
                CELL_SOLID,
                0,
                self.cursor_color,
            ),
        };
        self.row_front.push(q);
    }
}

/// Append a cell glyph unless a bearing or size overflows its packed field.
#[allow(clippy::too_many_arguments)]
fn push_glyph(
    out: &mut Vec<CellGlyph>,
    stats: &mut GridStats,
    col: u16,
    slot: u16,
    dx: i32,
    dy: i32,
    s: &AtlasSlot,
    fg: Rgba,
    flags: u8,
) {
    let fits = i8::try_from(dx).is_ok()
        && i8::try_from(dy).is_ok()
        && u8::try_from(s.w).is_ok()
        && u8::try_from(s.h).is_ok()
        && u16::try_from(s.x).is_ok()
        && u16::try_from(s.y).is_ok();
    if !fits {
        stats.oversize_glyphs += 1;
        log::debug!(
            "grid glyph {}x{} at ({dx},{dy}) does not fit the packed cell format",
            s.w,
            s.h
        );
        return;
    }
    out.push(CellGlyph::new(
        col, slot, dx as i8, dy as i8, s.w as u8, s.h as u8, s.x as u16, s.y as u16, fg, flags,
    ));
}

#[cfg(test)]
mod tests;
