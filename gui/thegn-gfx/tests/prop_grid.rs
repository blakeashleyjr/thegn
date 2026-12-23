//! Property tests of the terminal grid renderer: **incremental == from scratch**.
//!
//! A random terminal grid is edited, scrolled (with the emulator's scroll hint
//! and without), resized, re-cursored and re-focused over many steps; after
//! every step the incrementally maintained display list must describe exactly
//! what a brand-new renderer builds from the same grid with full damage. Lists
//! are compared semantically: each instance with its physical ring slot
//! resolved to a screen row, as a sorted multiset per channel (the order in
//! which a row's instances sit in a pool is not part of the contract).
//!
//! Also asserted on every step: every instance's slot and column are in range
//! and nothing is drawn outside the grid.
//!
//! A failure prints the shrunk operation list; proptest records the seed in
//! `tests/prop_grid.proptest-regressions` (commit it).

use proptest::prelude::*;
use thegn_gfx::atlas::{AtlasPage, AtlasSlot};
use thegn_gfx::scene::{CellLayer, GridGeometry};
use thegn_gfx::text::{LineMetrics, PlacedGlyph};
use thegn_gfx::{
    Cell, CellExtra, CellWidth, CursorShape, DisplayList, GlyphAtlas, GridCursor, GridRenderer,
    GridSource, Rgba, RowDamage, ShapedText, TextStyle, TextSystem, UnderlineStyle,
};

// ---- a deterministic text system -------------------------------------------------

/// One fixed glyph per cluster, placed by a hash of the cluster so different
/// clusters differ and equal clusters are equal. Never touches the atlas, so
/// two renderers sharing nothing still agree on every slot.
struct FakeText;

impl TextSystem for FakeText {
    fn shape(&mut self, text: &str, _: &TextStyle, _: &mut GlyphAtlas) -> ShapedText {
        let h = text
            .bytes()
            .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
        let slot = AtlasSlot::new(AtlasPage::Mask, h % 200, (h / 200) % 40, 4 + h % 3, 6);
        ShapedText {
            glyphs: vec![PlacedGlyph { x: 1, y: -6, slot }],
            advance: 6.0,
        }
    }

    fn metrics(&mut self, _: &TextStyle) -> LineMetrics {
        LineMetrics {
            line_height: 10.0,
            baseline: 8.0,
            cell_advance: 6.0,
        }
    }
}

// ---- the grid under test ---------------------------------------------------------

#[derive(Clone, PartialEq)]
struct C {
    text: &'static str,
    marks: &'static str,
    fg: u8,
    bg: u8,
    bold: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
    width: u8,
    ul_style: u8,
    ul_color: Option<u8>,
    strike: bool,
    dim: bool,
    hidden: bool,
}

/// Only what differs from a blank default cell, so a shrunk case is readable.
impl std::fmt::Debug for C {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}{}", self.text, self.marks.escape_unicode())?;
        write!(f, " fg{} bg{}", self.fg, self.bg)?;
        for (on, name) in [
            (self.bold, "bold"),
            (self.italic, "italic"),
            (self.underline, "ul"),
            (self.inverse, "inv"),
            (self.strike, "strike"),
            (self.dim, "dim"),
            (self.hidden, "hidden"),
        ] {
            if on {
                write!(f, " {name}")?;
            }
        }
        if self.width != 0 {
            write!(f, " width{}", self.width)?;
        }
        if self.ul_style != 0 {
            write!(f, " ulstyle{}", self.ul_style)?;
        }
        if let Some(c) = self.ul_color {
            write!(f, " ulcolor{c}")?;
        }
        Ok(())
    }
}

const TEXTS: &[&str] = &["", " ", "a", "b", "c", "x", "Z", "0", "é", "~", "漢", "w"];
const MARKS: &[&str] = &["", "", "", "", "\u{301}", "\u{20e3}"];

fn color(i: u8) -> Rgba {
    [
        Rgba::rgb8(0, 0, 0),
        Rgba::rgb8(200, 200, 200),
        Rgba::rgb8(255, 0, 0),
        Rgba::rgb8(0, 0, 255),
        Rgba::rgb8(20, 160, 60),
    ][usize::from(i % 5)]
}

fn cell() -> impl Strategy<Value = C> {
    let attrs = (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        0u8..6,
        prop::option::of(0u8..5),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    );
    (
        prop::sample::select(TEXTS),
        prop::sample::select(MARKS),
        0u8..5,
        0u8..5,
        0u8..3,
        attrs,
    )
        .prop_map(
            |(
                text,
                marks,
                fg,
                bg,
                wide,
                (bold, italic, underline, inverse, ul_style, ul_color, strike, dim, hidden),
            )| C {
                text,
                marks,
                fg,
                bg,
                bold,
                italic,
                underline,
                inverse,
                // Mostly narrow; wide is fixed up into valid pairs by `Grid::normalise`.
                width: if wide == 0 { 1 } else { 0 },
                ul_style,
                ul_color,
                strike,
                dim,
                hidden,
            },
        )
}

#[derive(Clone)]
struct Grid {
    cells: Vec<Vec<C>>,
    cursor: Option<GridCursor>,
}

impl std::fmt::Debug for Grid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "Grid {}x{} cursor {:?}",
            self.cells.len(),
            self.cells[0].len(),
            self.cursor
        )?;
        for (r, row) in self.cells.iter().enumerate() {
            let cells: Vec<String> = row.iter().map(|c| format!("[{c:?}]")).collect();
            writeln!(f, "  row {r}: {}", cells.join(""))?;
        }
        Ok(())
    }
}

impl Grid {
    /// Wide cells come as a `Wide` followed by its `Spacer`; fix the grid up
    /// to that (the contract of a real terminal's source) after any edit.
    fn normalise(&mut self) {
        for row in &mut self.cells {
            let cols = row.len();
            let mut c = 0;
            while c < cols {
                if row[c].width == 1 && c + 1 < cols {
                    row[c].width = 1;
                    row[c + 1].width = 2;
                    row[c + 1].text = "";
                    row[c + 1].marks = "";
                    c += 2;
                } else {
                    row[c].width = 0;
                    c += 1;
                }
            }
        }
    }
}

impl GridSource for Grid {
    fn rows(&self) -> u16 {
        self.cells.len() as u16
    }
    fn cols(&self) -> u16 {
        self.cells[0].len() as u16
    }
    fn cell(&self, r: u16, c: u16) -> Cell<'_> {
        let x = &self.cells[usize::from(r)][usize::from(c)];
        Cell {
            text: x.text,
            fg: color(x.fg),
            bg: color(x.bg),
            bold: x.bold,
            italic: x.italic,
            underline: x.underline,
            inverse: x.inverse,
        }
    }
    fn cursor(&self) -> Option<GridCursor> {
        self.cursor
    }
    fn default_bg(&self) -> Rgba {
        color(0)
    }
    fn cell_extra(&self, r: u16, c: u16) -> CellExtra<'_> {
        let x = &self.cells[usize::from(r)][usize::from(c)];
        CellExtra::default()
            .with_width(match x.width {
                1 => CellWidth::Wide,
                2 => CellWidth::Spacer,
                _ => CellWidth::Narrow,
            })
            .with_marks(x.marks)
            .with_underline(
                [
                    UnderlineStyle::None,
                    UnderlineStyle::Single,
                    UnderlineStyle::Double,
                    UnderlineStyle::Curly,
                    UnderlineStyle::Dotted,
                    UnderlineStyle::Dashed,
                ][usize::from(x.ul_style % 6)],
            )
            .with_underline_color(x.ul_color.map(color))
            .with_strike(x.strike)
            .with_dim(x.dim)
            .with_hidden(x.hidden)
    }
}

// ---- operations ---------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Damage {
    /// Exactly the rows the op changed.
    Exact,
    /// The changed rows plus some unchanged ones (callers may over-report).
    Extra(Vec<u16>),
    /// Everything.
    All,
}

#[derive(Clone, Debug)]
enum Op {
    /// Overwrite cells, `(row seed, col seed, cell)`.
    Edit(Vec<(u16, u16, C)>, Damage),
    /// Move the cursor (or hide it).
    Cursor(Option<(u16, u16, u8)>, Damage),
    /// Content moves up (`n > 0`) or down (`n < 0`); new rows are `fresh`.
    /// `hint`: tell the renderer (`scroll`) and list only the new rows.
    Scroll {
        n: i8,
        hint: bool,
        fresh: Vec<C>,
        edits: Vec<(u16, u16, C)>,
    },
    /// Resize the grid to `(rows, cols)` filled with `fill`.
    Resize(u16, u16, C),
    /// Pane focus (hollow cursor).
    Focus(bool),
    /// Move the pane (origin): never touches instances.
    Origin(i16, i16),
}

fn damage() -> impl Strategy<Value = Damage> {
    prop_oneof![
        4 => Just(Damage::Exact),
        2 => prop::collection::vec(0u16..40, 0..4).prop_map(Damage::Extra),
        2 => Just(Damage::All),
    ]
}

fn edits() -> impl Strategy<Value = Vec<(u16, u16, C)>> {
    prop::collection::vec((any::<u16>(), any::<u16>(), cell()), 0..5)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (edits(), damage()).prop_map(|(e, d)| Op::Edit(e, d)),
        2 => (prop::option::of((any::<u16>(), any::<u16>(), 0u8..3)), damage()).prop_map(|(c, d)| Op::Cursor(c, d)),
        5 => (prop_oneof![1i8..6, -5i8..0], any::<bool>(), prop::collection::vec(cell(), 1..12), edits())
            .prop_map(|(n, hint, fresh, edits)| Op::Scroll { n, hint, fresh, edits }),
        1 => (1u16..9, 1u16..13, cell()).prop_map(|(r, c, f)| Op::Resize(r, c, f)),
        1 => any::<bool>().prop_map(Op::Focus),
        1 => (-50i16..500, -50i16..500).prop_map(|(x, y)| Op::Origin(x, y)),
    ]
}

fn start() -> impl Strategy<Value = Grid> {
    (1u16..9, 1u16..13).prop_flat_map(|(rows, cols)| {
        prop::collection::vec(
            prop::collection::vec(cell(), usize::from(cols)),
            usize::from(rows),
        )
        .prop_map(|cells| {
            let mut g = Grid {
                cells,
                cursor: None,
            };
            g.normalise();
            g
        })
    })
}

// ---- semantic snapshot -----------------------------------------------------------------

/// What a list draws, with ring slots resolved to screen rows.
#[derive(Debug, PartialEq)]
struct Snapshot {
    clip: Option<[f32; 4]>,
    translate: [f32; 2],
    geometry: Option<([f32; 2], u32)>,
    quads: Vec<String>,
    layers: [Vec<String>; 3],
    glyphs: Vec<String>,
}

fn snapshot(list: &DisplayList) -> Result<Snapshot, String> {
    let g: GridGeometry = list.grid.ok_or("the grid list has no geometry")?;
    let rows = g.rows;
    let row_of = |slot: u16, what: &str| -> Result<u32, String> {
        if u32::from(slot) >= rows {
            return Err(format!("{what}: slot {slot} out of range (rows {rows})"));
        }
        Ok(g.screen_row(u32::from(slot)))
    };
    let mut layers: [Vec<String>; 3] = Default::default();
    for (i, layer) in [CellLayer::Back, CellLayer::Sel, CellLayer::Front]
        .into_iter()
        .enumerate()
    {
        for q in list.cell_quads(layer).iter().filter(|q| !q.is_empty()) {
            let r = row_of(q.slot(), "cell quad")?;
            layers[i].push(format!(
                "r{r} c{} span{} d{},{} s{}x{} st{} p{} #{:08x}",
                q.col(),
                q.span(),
                q.dx(),
                q.dy(),
                q.w(),
                q.h(),
                q.style(),
                q.param(),
                q.color
            ));
        }
        layers[i].sort();
    }
    let mut glyphs = Vec::new();
    for gl in list.cell_glyphs().iter().filter(|g| !g.is_empty()) {
        let r = row_of(gl.slot(), "cell glyph")?;
        glyphs.push(format!(
            "r{r} c{} b{},{} s{}x{} uv{:?} {:?} f{}",
            gl.col(),
            gl.dx(),
            gl.dy(),
            gl.w(),
            gl.h(),
            gl.uv(),
            gl.color().0,
            gl.flags()
        ));
    }
    glyphs.sort();
    let mut quads: Vec<String> = list
        .quads()
        .iter()
        .filter(|q| !q.is_empty())
        .map(|q| format!("{q:?}"))
        .collect();
    quads.sort();
    Ok(Snapshot {
        clip: list.clip.map(|c| [c.x, c.y, c.w, c.h]),
        translate: list.translate,
        geometry: Some((g.cell, g.rows)),
        quads,
        layers,
        glyphs,
    })
}

// ---- the test --------------------------------------------------------------------------

const FONT_PX: f32 = 10.0;

struct Inc {
    text: FakeText,
    atlas: GlyphAtlas,
    list: DisplayList,
    r: GridRenderer,
    focused: bool,
    origin: (f32, f32),
}

impl Inc {
    fn new() -> Self {
        let mut text = FakeText;
        let r = GridRenderer::new(&mut text, FONT_PX, color(2));
        Self {
            text,
            atlas: GlyphAtlas::new(64),
            list: DisplayList::default(),
            r,
            focused: true,
            origin: (0.0, 0.0),
        }
    }

    fn update(&mut self, g: &Grid, d: RowDamage<'_>) {
        self.r
            .update(g, d, &mut self.text, &mut self.atlas, &mut self.list);
    }

    /// What a brand-new renderer builds for `g` with the same settings.
    fn scratch(&self, g: &Grid) -> DisplayList {
        let mut text = FakeText;
        let mut atlas = GlyphAtlas::new(64);
        let mut r = GridRenderer::new(&mut text, FONT_PX, color(2));
        r.set_focused(self.focused);
        r.set_origin(self.origin.0, self.origin.1);
        let mut list = DisplayList::default();
        r.update(g, RowDamage::All, &mut text, &mut atlas, &mut list);
        list
    }
}

fn clamp_cell(g: &Grid, r: u16, c: u16) -> (usize, usize) {
    (
        usize::from(r) % g.cells.len(),
        usize::from(c) % g.cells[0].len(),
    )
}

fn damage_rows(rows: &[u16], extra: &Damage, total: usize) -> Option<Vec<u16>> {
    match extra {
        Damage::All => None,
        Damage::Exact => Some(rows.to_vec()),
        Damage::Extra(more) => {
            let mut v = rows.to_vec();
            v.extend(more.iter().map(|r| r % total as u16));
            Some(v)
        }
    }
}

fn apply_edits(g: &mut Grid, edits: &[(u16, u16, C)]) -> Vec<u16> {
    let mut rows = Vec::new();
    for (r, c, cell) in edits {
        let (r, c) = clamp_cell(g, *r, *c);
        g.cells[r][c] = cell.clone();
        rows.push(r as u16);
    }
    g.normalise();
    rows
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(160), max_shrink_iters: 4096, ..ProptestConfig::default() })]

    #[test]
    fn incremental_updates_equal_a_rebuild_from_scratch(init in start(), ops in prop::collection::vec(op(), 1..14)) {
        let mut g = init;
        let mut inc = Inc::new();
        inc.update(&g, RowDamage::All);
        let (got, want) = (snapshot(&inc.list).map_err(TestCaseError::fail)?, snapshot(&inc.scratch(&g)).map_err(TestCaseError::fail)?);
        if got != want {
            prop_assert!(false, "the first full build differs from itself:\n{}", explain(&got, &want));
        }
        for (i, op) in ops.iter().enumerate() {
            let total = g.cells.len();
            match op {
                Op::Edit(edits, d) => {
                    let rows = apply_edits(&mut g, edits);
                    match damage_rows(&rows, d, total) {
                        Some(v) => inc.update(&g, RowDamage::Rows(&v)),
                        None => inc.update(&g, RowDamage::All),
                    }
                }
                Op::Cursor(c, d) => {
                    g.cursor = c.map(|(r, col, s)| {
                        let (r, col) = clamp_cell(&g, r, col);
                        GridCursor { row: r as u16, col: col as u16, shape: [CursorShape::Block, CursorShape::Beam, CursorShape::Underline][usize::from(s % 3)] }
                    });
                    // The renderer owns the rows the cursor left and entered: nothing to report.
                    match damage_rows(&[], d, total) {
                        Some(v) => inc.update(&g, RowDamage::Rows(&v)),
                        None => inc.update(&g, RowDamage::All),
                    }
                }
                Op::Scroll { n, hint, fresh, edits } => {
                    let up = *n > 0;
                    let n = usize::from(n.unsigned_abs()).min(total);
                    let cols = g.cells[0].len();
                    let mut new_rows: Vec<u16> = Vec::new();
                    let mut cells = g.cells.clone();
                    for k in 0..n {
                        let fill = |seed: usize| -> Vec<C> { (0..cols).map(|c| fresh[(seed + c) % fresh.len()].clone()).collect() };
                        if up {
                            cells.remove(0);
                            cells.push(fill(k));
                            new_rows.push((total - n + k) as u16);
                        } else {
                            cells.pop();
                            cells.insert(0, fill(k));
                            new_rows.push((n - 1 - k) as u16);
                        }
                    }
                    g.cells = cells;
                    g.normalise();
                    let mut rows = new_rows;
                    rows.extend(apply_edits(&mut g, edits));
                    // The renderer owns the cursor's row: a scroll under a cursor that keeps its
                    // screen row needs no help from the caller.
                    if *hint && n > 0 {
                        inc.r.scroll(if up { n as i32 } else { -(n as i32) });
                        inc.update(&g, RowDamage::Rows(&rows));
                    } else {
                        inc.update(&g, RowDamage::All);
                    }
                }
                Op::Resize(r, c, fill) => {
                    g.cells = vec![vec![fill.clone(); usize::from(*c)]; usize::from(*r)];
                    g.normalise();
                    if let Some(cur) = &mut g.cursor {
                        cur.row = cur.row.min(r - 1);
                        cur.col = cur.col.min(c - 1);
                    }
                    inc.update(&g, RowDamage::All);
                }
                Op::Focus(f) => {
                    inc.focused = *f;
                    inc.r.set_focused(*f);
                    inc.update(&g, RowDamage::Rows(&[]));
                }
                Op::Origin(x, y) => {
                    inc.origin = (f32::from(*x), f32::from(*y));
                    inc.r.set_origin(inc.origin.0, inc.origin.1);
                    inc.update(&g, RowDamage::Rows(&[]));
                }
            }
            let got = snapshot(&inc.list).map_err(|e| TestCaseError::fail(format!("after op #{i} {op:?}: {e}")))?;
            let want = snapshot(&inc.scratch(&g)).map_err(TestCaseError::fail)?;
            if got != want {
                prop_assert!(false, "after op #{} {:?}\ngrid now:\n{:?}\nincremental != scratch:\n{}", i, op, g, explain(&got, &want));
            }
        }
    }
}

/// The instances only one side has, per channel: a readable diff.
fn explain(got: &Snapshot, want: &Snapshot) -> String {
    let mut out = String::new();
    let mut side = |name: &str, a: &[String], b: &[String]| {
        for x in a.iter().filter(|x| !b.contains(x)) {
            out.push_str(&format!("  {name}: only incremental has {x}\n"));
        }
        for x in b.iter().filter(|x| !a.contains(x)) {
            out.push_str(&format!("  {name}: only scratch has      {x}\n"));
        }
    };
    side("quads", &got.quads, &want.quads);
    for (i, n) in ["back", "sel", "front"].iter().enumerate() {
        side(n, &got.layers[i], &want.layers[i]);
    }
    side("glyphs", &got.glyphs, &want.glyphs);
    if (got.clip, got.translate, got.geometry) != (want.clip, want.translate, want.geometry) {
        out.push_str(&format!(
            "  list state: {:?} vs {:?}\n",
            (got.clip, got.translate, got.geometry),
            (want.clip, want.translate, want.geometry)
        ));
    }
    out
}

fn cases(default: u32) -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Content scrolls under a cursor that keeps its screen row: the cursor must
/// still be drawn. (It used to vanish: after the ring rotates, the row the
/// cursor sits on is a different, moved row whose instances carry no cursor;
/// the renderer now rebuilds the cursor's row after any rotation.)
///
/// Minimal case found by `incremental_updates_equal_a_rebuild_from_scratch`:
/// 4x1 blank grid, block cursor at row 0, `scroll(1)` listing only the new
/// bottom row.
#[test]
fn a_cursor_that_stays_on_its_row_survives_a_scroll() {
    let blank = C {
        text: "",
        marks: "",
        fg: 0,
        bg: 0,
        bold: false,
        italic: false,
        underline: false,
        inverse: false,
        width: 0,
        ul_style: 0,
        ul_color: None,
        strike: false,
        dim: false,
        hidden: false,
    };
    let mut g = Grid {
        cells: vec![vec![blank]; 4],
        cursor: Some(GridCursor {
            row: 0,
            col: 0,
            shape: CursorShape::Block,
        }),
    };
    g.normalise();
    let mut inc = Inc::new();
    inc.update(&g, RowDamage::All);
    inc.r.scroll(1);
    inc.update(&g, RowDamage::Rows(&[3]));
    let got = snapshot(&inc.list).expect("snapshot");
    let want = snapshot(&inc.scratch(&g)).expect("scratch");
    assert!(got == want, "{}", explain(&got, &want));
}

// ---- region scrolls without a hint (what the app really sends) ---------------------------

/// A cell from a three-letter alphabet, so rows repeat and a wrong shift can look right.
fn tiny(i: u8) -> C {
    let text = ["", "a", "b"][usize::from(i % 3)];
    C {
        text,
        marks: "",
        fg: 1,
        bg: 0,
        bold: false,
        italic: false,
        underline: false,
        inverse: false,
        width: 0,
        ul_style: 0,
        ul_color: None,
        strike: false,
        dim: false,
        hidden: false,
    }
}

#[derive(Clone, Debug)]
struct RegionScroll {
    /// First row of the scrolling region, and its length (clamped to the grid).
    top: u16,
    len: u16,
    /// Lines moved up (`> 0`) or down (`< 0`).
    k: i8,
    /// New rows entering the region, cycled.
    fresh: Vec<u8>,
    cursor: Option<(u16, u16)>,
}

fn region_scroll() -> impl Strategy<Value = RegionScroll> {
    (
        0u16..24,
        2u16..24,
        prop_oneof![1i8..4, -3i8..0],
        prop::collection::vec(0u8..3, 1..8),
        prop::option::of((any::<u16>(), any::<u16>())),
    )
        .prop_map(|(top, len, k, fresh, cursor)| RegionScroll {
            top,
            len,
            k,
            fresh,
            cursor,
        })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(200), max_shrink_iters: 4096, ..ProptestConfig::default() })]

    /// Rows outside a scrolled region (a tabline, a statusline, another split
    /// window) are unchanged, so the app does not list them. They must still
    /// show their own content, with repeated rows included.
    #[test]
    fn region_scrolls_without_a_hint_equal_a_rebuild_from_scratch(
        rows in 8usize..24,
        cols in 1usize..4,
        seed in prop::collection::vec(0u8..3, 1..16),
        ops in prop::collection::vec(region_scroll(), 1..6),
    ) {
        let mut g = Grid {
            cells: (0..rows).map(|r| (0..cols).map(|c| tiny(seed[(r * 7 + c) % seed.len()])).collect()).collect(),
            cursor: None,
        };
        g.normalise();
        let mut inc = Inc::new();
        inc.update(&g, RowDamage::All);
        for (i, op) in ops.iter().enumerate() {
            let top = usize::from(op.top) % rows;
            let len = (usize::from(op.len) % (rows - top)).max(2).min(rows - top);
            if len < 2 { continue; }
            let before = g.cells.clone();
            let n = usize::from(op.k.unsigned_abs()).min(len);
            let region = &mut g.cells[top..top + len];
            for step in 0..n {
                let fill: Vec<C> = (0..cols).map(|c| tiny(op.fresh[(step + c) % op.fresh.len()])).collect();
                if op.k > 0 {
                    region.rotate_left(1);
                    region[len - 1] = fill;
                } else {
                    region.rotate_right(1);
                    region[0] = fill;
                }
            }
            g.cursor = op.cursor.map(|(r, c)| {
                let (r, c) = clamp_cell(&g, r, c);
                GridCursor { row: r as u16, col: c as u16, shape: CursorShape::Block }
            });
            g.normalise();
            let changed: Vec<u16> = (0..rows).filter(|&r| before[r] != g.cells[r]).map(|r| r as u16).collect();
            inc.update(&g, RowDamage::Rows(&changed));
            let got = snapshot(&inc.list).map_err(|e| TestCaseError::fail(format!("after op #{i} {op:?}: {e}")))?;
            let want = snapshot(&inc.scratch(&g)).map_err(TestCaseError::fail)?;
            if got != want {
                prop_assert!(false, "after op #{} {:?}\ngrid now:\n{:?}\nincremental != scratch:\n{}", i, op, g, explain(&got, &want));
            }
        }
    }
}

// ---- the shape cache is bounded --------------------------------------------------------

/// One row of `a` cells, each with its own combining marks.
struct Marks {
    cells: Vec<String>,
}

impl GridSource for Marks {
    fn rows(&self) -> u16 {
        1
    }
    fn cols(&self) -> u16 {
        self.cells.len() as u16
    }
    fn cell(&self, _: u16, _: u16) -> Cell<'_> {
        Cell {
            text: "a",
            fg: color(1),
            bg: color(0),
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
        }
    }
    fn cursor(&self) -> Option<GridCursor> {
        None
    }
    fn default_bg(&self) -> Rgba {
        color(0)
    }
    fn cell_extra(&self, _: u16, c: u16) -> CellExtra<'_> {
        CellExtra::default().with_marks(&self.cells[usize::from(c)])
    }
}

/// The `i`-th distinct run of three combining marks (U+0300..=U+036F).
fn marks(i: u32) -> String {
    [i / (112 * 112), i / 112, i]
        .into_iter()
        .filter_map(|d| char::from_u32(0x300 + d % 112))
        .collect()
}

#[test]
fn distinct_mark_clusters_stay_under_the_shape_cap() {
    const CLUSTERS: u32 = 100_000;
    const COLS: u32 = 80;
    // `SHAPE_CACHE_CAP` in src/grid.rs (private to the crate).
    const CAP: usize = 8192;
    let fresh = || {
        let mut text = FakeText;
        let r = GridRenderer::new(&mut text, FONT_PX, color(2));
        (r, text, GlyphAtlas::new(64), DisplayList::default())
    };
    let (mut r, mut text, mut atlas, mut list) = fresh();
    let updates = CLUSTERS / COLS;
    for u in 0..updates {
        let src = Marks {
            cells: (u * COLS..(u + 1) * COLS).map(marks).collect(),
        };
        r.update(&src, RowDamage::All, &mut text, &mut atlas, &mut list);
        assert!(
            r.cached_shapes() <= CAP,
            "{} shapes cached after update {u}",
            r.cached_shapes()
        );
        if u % 100 == 0 || u + 1 == updates {
            let (mut r2, mut text2, mut atlas2, mut want) = fresh();
            r2.update(&src, RowDamage::All, &mut text2, &mut atlas2, &mut want);
            let got = snapshot(&list).expect("incremental list");
            let want = snapshot(&want).expect("scratch list");
            assert_eq!(got.glyphs.len(), COLS as usize);
            assert!(got == want, "update {u}:\n{}", explain(&got, &want));
        }
    }
    assert_eq!(
        r.stats().shaped,
        u64::from(CLUSTERS),
        "each distinct cluster was shaped exactly once"
    );
}
