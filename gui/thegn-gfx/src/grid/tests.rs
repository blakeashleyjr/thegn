use super::*;
use crate::atlas::{AtlasPage, AtlasSlot};
use crate::scene::{CELL_DOUBLE, Channel};
use crate::text::{LineMetrics, PlacedGlyph};

/// A text system that counts shape calls, records what it shaped, and returns
/// one fixed glyph per cluster.
#[derive(Default)]
struct FakeText {
    calls: usize,
    seen: Vec<String>,
    generation: u64,
    /// Glyph bitmap size to hand out (default 4x6).
    size: Option<(u32, u32)>,
}
impl TextSystem for FakeText {
    fn shape(&mut self, text: &str, _: &TextStyle, _: &mut GlyphAtlas) -> ShapedText {
        self.calls += 1;
        self.seen.push(text.to_string());
        // A distinct atlas position per cluster, so content changes show.
        let x = u32::from(text.as_bytes()[0]);
        let (w, h) = self.size.unwrap_or((4, 6));
        let slot = AtlasSlot::new(AtlasPage::Mask, x, 0, w, h);
        ShapedText {
            glyphs: vec![PlacedGlyph { x: 1, y: -6, slot }],
            advance: 6.0,
        }
    }
    fn metrics(&mut self, _: &TextStyle) -> LineMetrics {
        LineMetrics {
            line_height: 10.0 + self.generation as f32,
            baseline: 8.0,
            cell_advance: 6.0,
        }
    }

    fn generation(&self) -> u64 {
        self.generation
    }
}

#[test]
fn font_generation_refreshes_grid_metrics_without_a_size_change() {
    let mut text = FakeText::default();
    let mut grid = GridRenderer::new(&mut text, 10.0, RED);
    assert_eq!(grid.cell_size(), (6.0, 10.0));
    text.generation = 1;
    grid.set_font_size(&mut text, 10.0);
    assert_eq!(grid.cell_size(), (6.0, 11.0));
}

#[derive(Clone)]
struct C {
    text: &'static str,
    fg: Rgba,
    bg: Rgba,
    inverse: bool,
    underline: bool,
    extra: Extra,
}
#[derive(Clone, Default)]
struct Extra {
    width: CellWidth,
    marks: &'static str,
    underline: UnderlineStyle,
    underline_color: Option<Rgba>,
    strike: bool,
    dim: bool,
    hidden: bool,
}

struct Grid {
    cells: Vec<Vec<C>>,
    cursor: Option<GridCursor>,
}
const BG: Rgba = Rgba::rgb8(0, 0, 0);
const FG: Rgba = Rgba::rgb8(200, 200, 200);
const RED: Rgba = Rgba::rgb8(255, 0, 0);
const BLUE: Rgba = Rgba::rgb8(0, 0, 255);

impl Grid {
    fn new(rows: usize, cols: usize) -> Self {
        let c = C {
            text: "a",
            fg: FG,
            bg: BG,
            inverse: false,
            underline: false,
            extra: Extra::default(),
        };
        Self {
            cells: vec![vec![c; cols]; rows],
            cursor: None,
        }
    }
    fn at(&mut self, r: usize, c: usize) -> &mut C {
        &mut self.cells[r][c]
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
        let x = &self.cells[r as usize][c as usize];
        Cell {
            text: x.text,
            fg: x.fg,
            bg: x.bg,
            bold: false,
            italic: false,
            underline: x.underline,
            inverse: x.inverse,
        }
    }
    fn cursor(&self) -> Option<GridCursor> {
        self.cursor
    }
    fn default_bg(&self) -> Rgba {
        BG
    }
    fn cell_extra(&self, r: u16, c: u16) -> CellExtra<'_> {
        let e = &self.cells[r as usize][c as usize].extra;
        CellExtra::default()
            .with_width(e.width)
            .with_marks(e.marks)
            .with_underline(e.underline)
            .with_underline_color(e.underline_color)
            .with_strike(e.strike)
            .with_dim(e.dim)
            .with_hidden(e.hidden)
    }
}

struct Rig {
    t: FakeText,
    atlas: GlyphAtlas,
    list: DisplayList,
    r: GridRenderer,
}
impl Rig {
    fn new() -> Self {
        let mut t = FakeText::default();
        let r = GridRenderer::new(&mut t, 10.0, RED);
        Self {
            t,
            atlas: GlyphAtlas::new(64),
            list: DisplayList::default(),
            r,
        }
    }
    fn update(&mut self, g: &Grid, d: RowDamage<'_>) {
        self.r
            .update(g, d, &mut self.t, &mut self.atlas, &mut self.list);
    }
    fn quads(&self, l: CellLayer) -> Vec<CellQuad> {
        self.list
            .cell_quads(l)
            .iter()
            .copied()
            .filter(|q| !q.is_empty())
            .collect()
    }
    fn glyphs(&self) -> Vec<CellGlyph> {
        self.list
            .cell_glyphs()
            .iter()
            .copied()
            .filter(|g| !g.is_empty())
            .collect()
    }
}

#[test]
fn identical_clusters_are_shaped_once_and_never_per_frame() {
    let mut rig = Rig::new();
    let g = Grid::new(3, 5);
    rig.update(&g, RowDamage::All);
    assert_eq!(rig.t.calls, 1, "15 cells of 'a' shape once");
    let gen0 = rig.list.generation();
    rig.update(&g, RowDamage::All);
    assert_eq!(rig.t.calls, 1, "a repaint never reshapes");
    assert_eq!(
        rig.list.generation(),
        gen0,
        "unchanged content is not a list change"
    );
    assert_eq!(
        rig.r.stats().rows_skipped,
        3,
        "unchanged damaged rows are skipped by hash"
    );
}

#[test]
fn instances_are_pane_local_and_the_pane_origin_is_the_translate() {
    let mut rig = Rig::new();
    rig.r.set_origin(100.0, 50.0);
    let g = Grid::new(2, 3);
    rig.update(&g, RowDamage::All);
    assert_eq!(rig.list.translate, [100.0, 50.0]);
    assert_eq!(
        rig.list.grid,
        Some(GridGeometry {
            cell: [6.0, 10.0],
            rows: 2,
            row_offset: 0,
            baseline: 8.0
        })
    );
    assert_eq!(rig.list.clip, Some(Rect::new(100.0, 50.0, 18.0, 20.0)));
    assert_eq!(
        rig.list.quads()[0].rect,
        [0.0, 0.0, 18.0, 20.0],
        "the pane quad is local too"
    );
    // Moving the pane (a splitter drag) is not an instance change.
    let before = rig.list.generation();
    rig.r.set_origin(130.0, 70.0);
    rig.update(&g, RowDamage::Rows(&[]));
    assert_eq!(rig.list.generation(), before);
    assert_eq!(rig.list.translate, [130.0, 70.0]);
    assert_eq!(rig.list.clip, Some(Rect::new(130.0, 70.0, 18.0, 20.0)));
    assert_eq!(rig.r.stats().rows_built, 2);
}

#[test]
fn glyph_instances_carry_cell_address_bearing_and_atlas_position() {
    let mut rig = Rig::new();
    let mut g = Grid::new(2, 3);
    g.at(1, 2).text = "b";
    rig.update(&g, RowDamage::All);
    let gl = rig.glyphs();
    assert_eq!(gl.len(), 6);
    let b = gl.iter().find(|x| x.uv().0 == u16::from(b'b')).unwrap();
    // Row 1, col 2, glyph at (+1, -6) from the baseline (the list carries the
    // baseline, 8): dy stays -6. Light grey on black is light-on-dark.
    assert_eq!(
        (b.col(), b.slot(), b.dx(), b.dy(), b.w(), b.h(), b.flags()),
        (2, 1, 1, -6, 4, 6, CELL_GLYPH_LIGHT)
    );
    assert_eq!(b.color(), FG);
}

#[test]
fn row_damage_rewrites_only_that_rows_instances() {
    let mut rig = Rig::new();
    let mut g = Grid::new(4, 5);
    rig.update(&g, RowDamage::All);
    rig.list.clear_dirty();
    let built = rig.r.stats().rows_built;
    g.at(2, 1).bg = RED;
    g.at(2, 3).text = "b";
    rig.update(&g, RowDamage::Rows(&[2]));
    assert_eq!(rig.r.stats().rows_built, built + 1);
    // Five glyphs in one row, one background run: nothing else is dirty.
    let dg = rig.list.dirty_ranges(Channel::CellGlyphs);
    assert_eq!(dg.len(), 1);
    assert!(dg[0].len() <= 5 + 2, "{dg:?}");
    assert!(
        rig.list
            .dirty_ranges(Channel::CellBack)
            .iter()
            .map(|r| r.len())
            .sum::<usize>()
            <= 4
    );
}

#[test]
fn backgrounds_are_run_length_encoded_in_cells() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 6);
    for c in 1..4 {
        g.at(0, c).bg = RED;
    }
    rig.update(&g, RowDamage::All);
    let runs = rig.quads(CellLayer::Back);
    assert_eq!(runs.len(), 1);
    assert_eq!((runs[0].col(), runs[0].span(), runs[0].slot()), (1, 3, 0));
    assert_eq!(Rgba::unpack(runs[0].color), RED);
}

#[test]
fn cursor_move_dirties_old_and_new_rows_only() {
    let mut rig = Rig::new();
    let mut g = Grid::new(5, 3);
    g.cursor = Some(GridCursor {
        row: 1,
        col: 0,
        shape: CursorShape::Block,
    });
    rig.update(&g, RowDamage::All);
    let built = rig.r.stats().rows_built;
    g.cursor = Some(GridCursor {
        row: 3,
        col: 2,
        shape: CursorShape::Block,
    });
    rig.update(&g, RowDamage::Rows(&[]));
    assert_eq!(rig.r.stats().rows_built, built + 2);
}

#[test]
fn block_cursor_inverts_the_cell_and_picks_a_readable_text_colour() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 3);
    g.cursor = Some(GridCursor {
        row: 0,
        col: 1,
        shape: CursorShape::Block,
    });
    rig.update(&g, RowDamage::All);
    let bg = rig.quads(CellLayer::Back);
    assert_eq!(bg.len(), 1);
    assert_eq!(
        (bg[0].col(), bg[0].span(), Rgba::unpack(bg[0].color)),
        (1, 1, RED)
    );
    let on_cursor = rig.glyphs().into_iter().find(|g| g.col() == 1).unwrap();
    // The cell's own background (black) contrasts with the red cursor.
    assert_eq!(on_cursor.color(), BG);
    assert!(
        rig.quads(CellLayer::Front).is_empty(),
        "a block cursor adds no bar"
    );
    // An unfocused pane draws it hollow and leaves the text alone.
    rig.r.set_focused(false);
    rig.update(&g, RowDamage::Rows(&[]));
    assert!(rig.quads(CellLayer::Back).is_empty());
    let f = rig.quads(CellLayer::Front);
    assert_eq!(f.len(), 1);
    assert_eq!((f[0].style(), f[0].col(), f[0].span()), (CELL_BORDER, 1, 1));
    assert_eq!(
        rig.glyphs()
            .into_iter()
            .find(|g| g.col() == 1)
            .unwrap()
            .color(),
        FG
    );
}

#[test]
fn beam_and_underline_cursors_are_bars_in_the_decoration_layer() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 4);
    g.cursor = Some(GridCursor {
        row: 0,
        col: 2,
        shape: CursorShape::Beam,
    });
    rig.update(&g, RowDamage::All);
    let b = rig.quads(CellLayer::Front)[0];
    assert_eq!((b.col(), b.w(), b.h(), b.style()), (2, 2, 0, CELL_SOLID));
    g.cursor = Some(GridCursor {
        row: 0,
        col: 2,
        shape: CursorShape::Underline,
    });
    rig.update(&g, RowDamage::Rows(&[]));
    let u = rig.quads(CellLayer::Front);
    assert_eq!(u.len(), 1);
    assert_eq!((u[0].col(), u[0].span(), u[0].dy(), u[0].h()), (2, 1, 8, 2));
    assert!(
        rig.quads(CellLayer::Back).is_empty(),
        "bars do not invert the cell"
    );
}

#[test]
fn cursor_text_colour_falls_back_to_black_or_white_when_the_cell_does_not_contrast() {
    let dark = Rgba::rgb8(10, 10, 10);
    let light = Rgba::rgb8(240, 240, 240);
    assert_eq!(cursor_text_color(dark, dark, light), dark);
    // Cell background equal to the cursor colour: use the default instead.
    assert_eq!(cursor_text_color(light, dark, light), dark);
    // Neither contrasts: black on a light cursor, white on a dark one.
    assert_eq!(cursor_text_color(light, light, light), Rgba::rgb8(0, 0, 0));
    assert_eq!(
        cursor_text_color(dark, dark, dark),
        Rgba::rgb8(255, 255, 255)
    );
}

#[test]
fn wide_cells_draw_one_glyph_and_the_spacer_draws_none() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 4);
    g.at(0, 1).text = "漢";
    g.at(0, 1).extra.width = CellWidth::Wide;
    g.at(0, 2).text = "";
    g.at(0, 2).extra.width = CellWidth::Spacer;
    g.at(0, 1).bg = BLUE;
    g.at(0, 2).bg = BLUE;
    rig.update(&g, RowDamage::All);
    let gl = rig.glyphs();
    assert_eq!(
        gl.iter().filter(|x| x.col() == 2).count(),
        0,
        "no glyph from the spacer"
    );
    let wide = gl.iter().find(|x| x.col() == 1).unwrap();
    // advance 6 in a 12px box: centred by +3 on top of the glyph's own +1.
    assert_eq!(wide.dx(), 4);
    let bg = rig.quads(CellLayer::Back);
    assert_eq!(bg.len(), 1, "both halves share one background run");
    assert_eq!((bg[0].col(), bg[0].span()), (1, 2));
}

#[test]
fn a_block_cursor_on_a_wide_cell_covers_both_halves() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 4);
    g.at(0, 1).text = "漢";
    g.at(0, 1).extra.width = CellWidth::Wide;
    g.at(0, 2).text = "";
    g.at(0, 2).extra.width = CellWidth::Spacer;
    g.cursor = Some(GridCursor {
        row: 0,
        col: 1,
        shape: CursorShape::Block,
    });
    rig.update(&g, RowDamage::All);
    let bg = rig.quads(CellLayer::Back);
    assert_eq!((bg[0].col(), bg[0].span()), (1, 2));
}

#[test]
fn base_and_combining_marks_are_shaped_as_one_cluster() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 2);
    g.at(0, 0).text = "e";
    g.at(0, 0).extra.marks = "\u{301}";
    rig.update(&g, RowDamage::All);
    assert!(
        rig.t.seen.contains(&"e\u{301}".to_string()),
        "{:?}",
        rig.t.seen
    );
    assert!(!rig.t.seen.contains(&"\u{301}".to_string()));
    // The plain 'e' and the accented one are different cache entries.
    g.at(0, 1).text = "e";
    rig.update(&g, RowDamage::All);
    assert!(rig.t.seen.contains(&"e".to_string()));
}

#[test]
fn underline_styles_become_decoration_quads_with_their_own_colour() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 6);
    g.at(0, 0).underline = true;
    for c in 1..3 {
        g.at(0, c).extra.underline = UnderlineStyle::Curly;
        g.at(0, c).extra.underline_color = Some(BLUE);
    }
    g.at(0, 3).extra.underline = UnderlineStyle::Double;
    g.at(0, 4).extra.underline = UnderlineStyle::Dotted;
    g.at(0, 5).extra.underline = UnderlineStyle::Dashed;
    rig.update(&g, RowDamage::All);
    let f = rig.quads(CellLayer::Front);
    let by = |style| f.iter().find(|q| q.style() == style).unwrap();
    let single = by(CELL_SOLID);
    assert_eq!(
        (single.col(), single.span(), single.dy(), single.h()),
        (0, 1, 9, 1)
    );
    assert_eq!(Rgba::unpack(single.color), FG);
    let curly = by(CELL_CURLY);
    assert_eq!(
        (curly.col(), curly.span(), curly.h()),
        (1, 2, 3),
        "one quad per run of equal style"
    );
    assert_eq!(Rgba::unpack(curly.color), BLUE, "separate underline colour");
    assert_eq!(
        (
            by(CELL_DOUBLE).h(),
            by(CELL_DOTTED).h(),
            by(CELL_DASHED).h()
        ),
        (3, 1, 1)
    );
    for q in &f {
        assert!(
            u32::from(q.dy()) + u32::from(q.h()) <= 10,
            "stays inside the cell"
        );
    }
}

#[test]
fn strikeout_is_a_quad_through_the_middle_of_the_text() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 3);
    g.at(0, 1).extra.strike = true;
    rig.update(&g, RowDamage::All);
    let f = rig.quads(CellLayer::Front);
    assert_eq!(f.len(), 1);
    // baseline 8, strike_top -3 → y 5.
    assert_eq!((f[0].col(), f[0].span(), f[0].dy(), f[0].h()), (1, 1, 5, 1));
}

#[test]
fn dim_blends_toward_the_background_and_hidden_draws_nothing() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 3);
    g.at(0, 0).extra.dim = true;
    g.at(0, 1).extra.hidden = true;
    g.at(0, 1).underline = true;
    rig.update(&g, RowDamage::All);
    let gl = rig.glyphs();
    let dim = gl.iter().find(|x| x.col() == 0).unwrap();
    assert_eq!(dim.color().pack(), FG.mix(BG, DIM_MIX).pack());
    assert!(dim.color().0[0] < FG.0[0] && dim.color().0[0] > BG.0[0]);
    assert!(gl.iter().all(|x| x.col() != 1), "hidden: no glyph");
    assert!(
        rig.quads(CellLayer::Front).is_empty(),
        "hidden: no underline either"
    );
}

#[test]
fn inverse_cells_swap_colours() {
    let mut rig = Rig::new();
    let mut g = Grid::new(1, 2);
    g.at(0, 0).inverse = true;
    rig.update(&g, RowDamage::All);
    let bg = rig.quads(CellLayer::Back);
    assert_eq!((bg[0].col(), Rgba::unpack(bg[0].color)), (0, FG));
    assert_eq!(
        rig.glyphs()
            .into_iter()
            .find(|x| x.col() == 0)
            .unwrap()
            .color(),
        BG
    );
}

#[test]
fn highlights_are_their_own_layer_and_never_touch_the_glyphs() {
    let mut rig = Rig::new();
    let g = Grid::new(4, 8);
    rig.update(&g, RowDamage::All);
    rig.list.clear_dirty();
    let sel = HighlightStyle {
        bg: Rgba::rgba8(80, 120, 255, 120),
        fg: None,
    };
    rig.r.set_highlights(
        HighlightKind::Selection,
        &selection_ranges((1, 2), (2, 4), 8, false),
        Some(sel),
    );
    rig.update(&g, RowDamage::Rows(&[]));
    let q = rig.quads(CellLayer::Sel);
    assert_eq!(q.len(), 2);
    assert_eq!(
        (q[0].col(), q[0].span(), q[1].col(), q[1].span()),
        (2, 6, 0, 5)
    );
    assert_eq!(q[0].color, sel.bg.pack());
    assert!(
        rig.list.dirty_ranges(Channel::CellGlyphs).is_empty(),
        "no glyph re-upload"
    );
    assert!(rig.list.dirty_ranges(Channel::CellBack).is_empty());
    assert_eq!(rig.r.stats().rows_built, 4, "no row was rebuilt");
    // Moving the selection rewrites only the highlight layer.
    rig.list.clear_dirty();
    rig.r.set_highlights(
        HighlightKind::Selection,
        &selection_ranges((0, 0), (0, 3), 8, false),
        Some(sel),
    );
    rig.update(&g, RowDamage::Rows(&[]));
    assert_eq!(rig.quads(CellLayer::Sel).len(), 1);
    assert!(rig.list.dirty_ranges(Channel::CellGlyphs).is_empty());
    // Clearing empties it.
    rig.r.clear_highlights();
    rig.update(&g, RowDamage::Rows(&[]));
    assert!(rig.quads(CellLayer::Sel).is_empty());
}

#[test]
fn a_highlight_with_a_text_colour_rebuilds_only_its_rows() {
    let mut rig = Rig::new();
    let g = Grid::new(4, 4);
    rig.update(&g, RowDamage::All);
    let built = rig.r.stats().rows_built;
    let hl = HighlightStyle {
        bg: BLUE,
        fg: Some(Rgba::rgb8(255, 255, 0)),
    };
    rig.r.set_highlights(
        HighlightKind::Search,
        &[CellRange {
            row: 2,
            start: 1,
            end: 3,
        }],
        Some(hl),
    );
    rig.update(&g, RowDamage::Rows(&[]));
    assert_eq!(rig.r.stats().rows_built, built + 1);
    let yellow = Rgba::rgb8(255, 255, 0);
    let gl = rig.glyphs();
    assert_eq!(
        gl.iter()
            .filter(|x| x.slot() == 2 && x.color() == yellow)
            .count(),
        2
    );
    assert_eq!(gl.iter().filter(|x| x.color() == yellow).count(), 2);
    // Removing the highlight restores the text colour on that row.
    rig.r.clear_highlights();
    rig.update(&g, RowDamage::Rows(&[]));
    assert!(rig.glyphs().iter().all(|x| x.color() == FG));
}

#[test]
fn selection_ranges_linear_and_block() {
    // Linear: first row from the start column, middle rows whole, last row to the end column.
    let r = selection_ranges((1, 3), (3, 1), 10, false);
    assert_eq!(
        r,
        vec![
            CellRange {
                row: 1,
                start: 3,
                end: 10
            },
            CellRange {
                row: 2,
                start: 0,
                end: 10
            },
            CellRange {
                row: 3,
                start: 0,
                end: 2
            },
        ]
    );
    // Reversed endpoints select the same cells.
    assert_eq!(selection_ranges((3, 1), (1, 3), 10, false), r);
    // One row.
    assert_eq!(
        selection_ranges((2, 5), (2, 2), 10, false),
        vec![CellRange {
            row: 2,
            start: 2,
            end: 6
        }]
    );
    // Block: the same columns on every row, whichever corner you drag from.
    let b = selection_ranges((1, 6), (3, 2), 10, true);
    assert_eq!(
        b,
        (1..=3)
            .map(|row| CellRange {
                row,
                start: 2,
                end: 7
            })
            .collect::<Vec<_>>()
    );
    // Clamped to the grid.
    assert_eq!(
        selection_ranges((0, 8), (0, 20), 10, false),
        vec![CellRange {
            row: 0,
            start: 8,
            end: 10
        }]
    );
}

/// A grid whose row `r` shows the digit `(r + base) % 10`, so a shift is detectable.
fn scrolling_grid(rows: usize, cols: usize, base: usize) -> Grid {
    const D: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    let mut g = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            // Vary by column too so rows are distinct, not just by the digit.
            g.at(r, c).text = D[(r + base + c * 3) % 10];
            g.at(r, c).fg = Rgba::rgb8(((r + base) % 7) as u8 * 30, 120, 120);
        }
    }
    g
}

#[test]
fn a_scroll_hint_rotates_the_ring_and_rewrites_only_the_new_rows() {
    let mut rig = Rig::new();
    let (rows, cols) = (20, 12);
    let g0 = scrolling_grid(rows, cols, 0);
    rig.update(&g0, RowDamage::All);
    rig.list.clear_dirty();
    let built = rig.r.stats().rows_built;
    // Content moves up one line; the new bottom line is row 19.
    let g1 = scrolling_grid(rows, cols, 1);
    rig.r.scroll(1);
    rig.update(&g1, RowDamage::Rows(&[19]));
    assert_eq!(
        rig.r.stats().rows_built,
        built + 1,
        "only the exposed row is rebuilt"
    );
    assert_eq!(rig.r.stats().scrolls, 1);
    let geo = rig.list.grid.unwrap();
    assert_eq!(geo.row_offset, 1);
    // The new row went into the slot that held the old top row.
    let dg = rig.list.dirty_ranges(Channel::CellGlyphs);
    assert_eq!(
        dg.iter().map(|r| r.len()).sum::<usize>(),
        cols,
        "one row of glyphs"
    );
    let slot0: Vec<_> = rig.glyphs().into_iter().filter(|g| g.slot() == 0).collect();
    assert_eq!(slot0.len(), cols);
    assert_eq!(geo.screen_row(0), 19, "slot 0 now shows at the bottom");
    // The screen shows what the source says: slot → screen row → digit.
    for g in rig.glyphs() {
        let row = geo.screen_row(u32::from(g.slot())) as usize;
        let want = (row + 1 + g.col() as usize * 3) % 10;
        assert_eq!(
            g.uv().0,
            u16::from(b'0' + want as u8),
            "row {row} col {}",
            g.col()
        );
    }
}

#[test]
fn a_scroll_is_found_from_the_hashes_when_nobody_says_so() {
    let mut rig = Rig::new();
    let (rows, cols) = (24, 16);
    rig.update(&scrolling_grid(rows, cols, 0), RowDamage::All);
    rig.list.clear_dirty();
    let built = rig.r.stats().rows_built;
    // Every row differs after a shift, so the diff reports all of them.
    rig.update(&scrolling_grid(rows, cols, 3), RowDamage::All);
    assert_eq!(rig.r.stats().scrolls, 1);
    assert_eq!(
        rig.r.stats().rows_built,
        built + 3,
        "three new rows, not 24"
    );
    assert_eq!(rig.list.grid.unwrap().row_offset, 3);
    // Scrolling the other way is found too.
    rig.update(&scrolling_grid(rows, cols, 1), RowDamage::All);
    assert_eq!(rig.r.stats().scrolls, 2);
    assert_eq!(rig.r.stats().rows_built, built + 3 + 2);
    assert_eq!(rig.list.grid.unwrap().row_offset, 1);
}

#[test]
fn unrelated_changes_are_not_mistaken_for_a_scroll() {
    let mut rig = Rig::new();
    let (rows, cols) = (24, 16);
    rig.update(&scrolling_grid(rows, cols, 0), RowDamage::All);
    let mut g = scrolling_grid(rows, cols, 0);
    for r in 0..rows {
        g.at(r, 0).text = "z";
    }
    let built = rig.r.stats().rows_built;
    rig.update(&g, RowDamage::All);
    assert_eq!(rig.r.stats().scrolls, 0);
    assert_eq!(rig.r.stats().rows_built, built + rows as u64);
}

#[test]
fn the_cursor_row_is_rebuilt_where_it_lands_after_a_scroll() {
    let mut rig = Rig::new();
    let (rows, cols) = (20, 8);
    let mut g0 = scrolling_grid(rows, cols, 0);
    g0.cursor = Some(GridCursor {
        row: 19,
        col: 0,
        shape: CursorShape::Block,
    });
    rig.update(&g0, RowDamage::All);
    let mut g1 = scrolling_grid(rows, cols, 1);
    g1.cursor = Some(GridCursor {
        row: 19,
        col: 0,
        shape: CursorShape::Block,
    });
    rig.r.scroll(1);
    rig.update(&g1, RowDamage::Rows(&[19]));
    // Exactly one block cursor background exists, on the new bottom row.
    let bg = rig.quads(CellLayer::Back);
    let cursor_runs: Vec<_> = bg.iter().filter(|q| Rgba::unpack(q.color) == RED).collect();
    assert_eq!(cursor_runs.len(), 1, "{bg:?}");
    assert_eq!(
        rig.list
            .grid
            .unwrap()
            .screen_row(u32::from(cursor_runs[0].slot())),
        19
    );
}

#[test]
fn a_pool_stays_dense_through_many_scrolls() {
    let mut rig = Rig::new();
    let (rows, cols) = (30, 20);
    rig.update(&scrolling_grid(rows, cols, 0), RowDamage::All);
    let live = rig.glyphs().len();
    for step in 1..=200usize {
        rig.r.scroll(1);
        rig.update(
            &scrolling_grid(rows, cols, step),
            RowDamage::Rows(&[rows as u16 - 1]),
        );
    }
    let len = rig.list.cell_glyphs().len();
    assert!(
        len <= live + live / 2 + POOL_SLACK + 2 * rows,
        "{len} slots for {live} live glyphs"
    );
    assert_eq!(rig.glyphs().len(), live, "every row still has its glyphs");
}

#[test]
fn rows_that_grow_are_reappended_and_the_pool_compacts() {
    let mut rig = Rig::new();
    let (rows, cols) = (10, 40);
    let fill = |g: &mut Grid, round: usize| {
        for r in 0..rows {
            let n = (round * 3 + r) % cols + 1;
            for c in 0..cols {
                g.at(r, c).text = if c < n { "x" } else { " " };
            }
        }
    };
    let mut g = Grid::new(rows, cols);
    fill(&mut g, 0);
    rig.update(&g, RowDamage::All);
    for round in 1..40 {
        fill(&mut g, round);
        rig.update(&g, RowDamage::All);
    }
    assert!(
        rig.r.stats().compactions > 0,
        "re-appended runs leave dead space that gets compacted"
    );
    let want: usize = (0..rows).map(|r| (39 * 3 + r) % cols + 1).sum();
    assert_eq!(rig.glyphs().len(), want);
    let len = rig.list.cell_glyphs().len();
    assert!(
        len <= want + want / 2 + POOL_SLACK + 4 * rows,
        "{len} slots for {want} glyphs"
    );
}

#[test]
fn procedural_glyphs_are_cell_sized_raw_masks_cached_per_cell_size() {
    let mut rig = Rig::new();
    rig.atlas = GlyphAtlas::new(128);
    let mut g = Grid::new(1, 4);
    g.at(0, 0).text = "─";
    g.at(0, 1).text = "─";
    g.at(0, 2).text = "┌";
    rig.update(&g, RowDamage::All);
    assert_eq!(
        rig.t.calls, 1,
        "box characters never reach the font ('a' only)"
    );
    let gl = rig.glyphs();
    let line: Vec<_> = gl.iter().filter(|x| x.col() < 2).collect();
    assert_eq!(
        (line[0].w(), line[0].h(), line[0].dx(), line[0].dy()),
        (6, 10, 0, 0),
        "exactly one cell"
    );
    assert_eq!(line[0].flags() & CELL_GLYPH_RAW, CELL_GLYPH_RAW);
    assert_eq!(line[0].uv(), line[1].uv(), "the same mask is shared");
    assert_ne!(gl.iter().find(|x| x.col() == 2).unwrap().uv(), line[0].uv());
    // A full rebuild reuses the cached masks instead of rasterising again.
    let inserted = rig.atlas.stats().inserted;
    rig.r.invalidate();
    rig.update(&g, RowDamage::All);
    assert_eq!(rig.atlas.stats().inserted, inserted);
}

#[test]
fn glyphs_that_do_not_fit_the_packed_format_are_counted_not_corrupted() {
    let mut rig = Rig::new();
    rig.t.size = Some((300, 6));
    let g = Grid::new(1, 2);
    rig.update(&g, RowDamage::All);
    assert!(rig.glyphs().is_empty());
    assert_eq!(rig.r.stats().oversize_glyphs, 2);
}

#[test]
fn a_font_change_flushes_the_shape_cache_and_rebuilds() {
    struct Gen(FakeText, u64);
    impl TextSystem for Gen {
        fn shape(&mut self, t: &str, s: &TextStyle, a: &mut GlyphAtlas) -> ShapedText {
            self.0.shape(t, s, a)
        }
        fn metrics(&mut self, s: &TextStyle) -> LineMetrics {
            self.0.metrics(s)
        }
        fn generation(&self) -> u64 {
            self.1
        }
    }
    let mut t = Gen(FakeText::default(), 0);
    let mut r = GridRenderer::new(&mut t, 10.0, RED);
    let (mut atlas, mut list) = (GlyphAtlas::new(64), DisplayList::default());
    let g = Grid::new(2, 3);
    r.update(&g, RowDamage::All, &mut t, &mut atlas, &mut list);
    assert_eq!(t.0.calls, 1);
    t.1 = 1; // a font was registered: earlier shapes may be notdef boxes
    r.update(&g, RowDamage::All, &mut t, &mut atlas, &mut list);
    assert_eq!(t.0.calls, 2, "reshaped after the font set changed");
}

#[test]
fn shape_cache_promotes_old_hits_and_drops_the_oldest_generation() {
    const HALF: usize = SHAPE_CACHE_CAP / 2;
    let style = (0u8, 10.0f32.to_bits());
    let mut cache = ShapeCache::default();
    // Whether looking up cluster `i` had to shape it.
    let mut missed = |i: usize| {
        let missed = cache
            .get_or_insert_with(style, &format!("c{i}"), 0, ShapedText::default)
            .1;
        assert!(cache.len() <= SHAPE_CACHE_CAP, "{} entries", cache.len());
        let real: usize = [&cache.young, &cache.old]
            .into_iter()
            .flat_map(|m| m.values())
            .map(HashMap::len)
            .sum();
        assert_eq!(cache.len(), real, "the counters are exact");
        missed
    };
    // One more than a generation holds: clusters 0..HALF become the old one.
    for i in 0..=HALF {
        assert!(missed(i));
    }
    assert!(!missed(0), "a hit in the old generation is a hit");
    // Fill the young generation past its half: the old one is dropped.
    for i in HALF + 1..2 * HALF {
        assert!(missed(i));
    }
    assert!(!missed(0), "the promoted cluster outlived its generation");
    assert!(missed(1), "an unused cluster went with the old generation");
}

#[test]
fn a_dead_slot_is_dropped_from_both_shape_cache_generations() {
    let style = (0u8, 10.0f32.to_bits());
    let mut cache = ShapeCache::default();
    // `advance` stands in for liveness: every other cluster is dead.
    for i in 0..=SHAPE_CACHE_CAP / 2 {
        cache.get_or_insert_with(style, &format!("c{i}"), 0, || ShapedText {
            glyphs: Vec::new(),
            advance: (i % 2) as f32,
        });
    }
    assert!(cache.n_old > 0 && cache.n_young > 0, "both are in use");
    cache.retain(|c| c.shaped.advance != 0.0);
    assert_eq!(cache.len(), SHAPE_CACHE_CAP / 4);
    // The young generation only held the (dead) last cluster.
    assert!(cache.young.is_empty(), "no empty inner map is left behind");
}

#[test]
fn a_zoom_step_drops_the_old_size_shapes() {
    let mut rig = Rig::new();
    let mut g = Grid::new(2, 3);
    g.at(0, 1).text = "b";
    rig.update(&g, RowDamage::All);
    assert_eq!((rig.r.cached_shapes(), rig.t.calls), (2, 2));
    rig.r.set_font_size(&mut rig.t, 10.0);
    assert_eq!(rig.r.cached_shapes(), 2, "the same size keeps its shapes");
    rig.r.set_font_size(&mut rig.t, 12.0);
    assert_eq!(rig.r.cached_shapes(), 0, "the old size map is gone");
    rig.update(&g, RowDamage::All);
    assert_eq!((rig.r.cached_shapes(), rig.t.calls), (2, 4), "reshaped");
}

#[test]
fn cells_report_nothing_extra_by_default() {
    struct Plain;
    impl GridSource for Plain {
        fn rows(&self) -> u16 {
            1
        }
        fn cols(&self) -> u16 {
            1
        }
        fn cell(&self, _: u16, _: u16) -> Cell<'_> {
            Cell {
                text: "a",
                fg: FG,
                bg: BG,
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
            BG
        }
    }
    let e = Plain.cell_extra(0, 0);
    assert_eq!(e, CellExtra::default());
    assert_eq!(
        (e.width, e.marks, e.underline, e.strike, e.dim, e.hidden),
        (
            CellWidth::Narrow,
            "",
            UnderlineStyle::None,
            false,
            false,
            false
        )
    );
}

// ---- scroll inference must not corrupt rows it did not move -----------------------------------

/// What the list draws, with ring slots resolved to screen rows: glyphs as
/// `(row, col, atlas x, dy, flags)` and background / decoration runs.
type Screen = (
    Vec<(u32, u16, u16, i8, u8)>,
    Vec<(u32, u16, u16, u32)>,
    Vec<(u32, u16, u16, u8)>,
);

fn screen(rig: &Rig) -> Screen {
    let geo = rig.list.grid.expect("geometry");
    let mut glyphs: Vec<_> = rig
        .glyphs()
        .iter()
        .map(|g| {
            (
                geo.screen_row(u32::from(g.slot())),
                g.col(),
                g.uv().0,
                g.dy(),
                g.flags(),
            )
        })
        .collect();
    let mut back: Vec<_> = rig
        .quads(CellLayer::Back)
        .iter()
        .map(|q| {
            (
                geo.screen_row(u32::from(q.slot())),
                q.col(),
                q.span(),
                q.color,
            )
        })
        .collect();
    let mut front: Vec<_> = rig
        .quads(CellLayer::Front)
        .iter()
        .map(|q| {
            (
                geo.screen_row(u32::from(q.slot())),
                q.col(),
                q.span(),
                q.style(),
            )
        })
        .collect();
    glyphs.sort_unstable();
    back.sort_unstable();
    front.sort_unstable();
    (glyphs, back, front)
}

/// The incrementally maintained list shows exactly what a fresh renderer draws for `g`.
fn assert_matches_scratch(rig: &Rig, g: &Grid, what: &str) {
    let mut fresh = Rig::new();
    fresh.update(g, RowDamage::All);
    assert!(
        screen(rig) == screen(&fresh),
        "{what}: the incremental list differs from a from-scratch build"
    );
}

/// Row `r` of `rows` lines of text where column `c` shows `digit(r + base, c)`.
fn region_grid(
    rows: usize,
    cols: usize,
    base: usize,
    fixed_top: usize,
    fixed_bottom: usize,
) -> Grid {
    let mut g = scrolling_grid(rows, cols, 0);
    for r in 0..rows {
        let fixed = r < fixed_top || r >= rows - fixed_bottom;
        for c in 0..cols {
            g.at(r, c).text = if fixed {
                ["H", "F", "G", "I"][(r + c) % 4]
            } else {
                ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"][(r + base + c * 3) % 10]
            };
            g.at(r, c).fg = if fixed {
                BLUE
            } else {
                Rgba::rgb8(((r + base) % 7) as u8 * 30, 120, 120)
            };
        }
    }
    g
}

#[test]
fn a_fixed_header_survives_a_region_scroll() {
    let mut rig = Rig::new();
    let (rows, cols) = (20, 12);
    rig.update(&region_grid(rows, cols, 0, 1, 0), RowDamage::All);
    let built = rig.r.stats().rows_built;
    // Rows 1.. scroll by one; row 0 (a tabline) did not change, so it is not listed.
    let g1 = region_grid(rows, cols, 1, 1, 0);
    let changed: Vec<u16> = (1..rows as u16).collect();
    rig.update(&g1, RowDamage::Rows(&changed));
    assert_eq!(
        rig.r.stats().scrolls,
        1,
        "the scroll is still found from the hashes"
    );
    assert_eq!(
        rig.r.stats().rows_built,
        built + 2,
        "the new bottom row and the header put back, nothing else"
    );
    assert_matches_scratch(&rig, &g1, "header");
    let top: Vec<_> = screen(&rig).0.into_iter().filter(|g| g.0 == 0).collect();
    assert_eq!(top.len(), cols);
    assert!(
        top.iter().all(|g| b"HFGI".contains(&(g.2 as u8))),
        "row 0 still shows the header, not buffer text"
    );
}

#[test]
fn two_fixed_footer_rows_survive_a_one_line_scroll() {
    let mut rig = Rig::new();
    let (rows, cols) = (24, 10);
    rig.update(&region_grid(rows, cols, 0, 0, 2), RowDamage::All);
    for step in 1..=3 {
        let g = region_grid(rows, cols, step, 0, 2);
        let changed: Vec<u16> = (0..rows as u16 - 2).collect();
        rig.update(&g, RowDamage::Rows(&changed));
        assert_matches_scratch(&rig, &g, &format!("footer step {step}"));
    }
    assert!(rig.r.stats().scrolls >= 1);
}

#[test]
fn a_scrolling_split_window_does_not_drag_its_neighbour_along() {
    let mut rig = Rig::new();
    let (rows, cols) = (20, 10);
    // Rows 0..10 are one window (a fixed status line at 9), rows 10..20 another that scrolls.
    let build = |base: usize| {
        let mut g = region_grid(rows, cols, base, 0, 0);
        for r in 0..10 {
            for c in 0..cols {
                g.at(r, c).text = ["w", "x", "y", "z"][(r * 3 + c) % 4];
                g.at(r, c).fg = RED;
            }
        }
        g
    };
    rig.update(&build(0), RowDamage::All);
    let g1 = build(1);
    let changed: Vec<u16> = (10..rows as u16).collect();
    rig.update(&g1, RowDamage::Rows(&changed));
    assert_matches_scratch(&rig, &g1, "split");
    assert_eq!(
        rig.r.stats().scrolls,
        0,
        "rotating would break ten rows to save nine: rejected"
    );
}

/// Rows from a two-letter alphabet repeat, so more than one shift explains a
/// scroll and the renderer may pick a wrong one that still looks right on the
/// rows it was told about. The rows it was not told about must stay right.
#[test]
fn repeated_identical_rows_never_corrupt_the_fixed_rows() {
    let mut rig = Rig::new();
    let (rows, cols) = (20, 6);
    let periodic = |phase: usize| {
        let mut g = region_grid(rows, cols, 0, 1, 1);
        for r in 1..rows - 1 {
            for c in 0..cols {
                g.at(r, c).text = if (r + phase).is_multiple_of(2) {
                    "a"
                } else {
                    "b"
                };
                g.at(r, c).fg = FG;
            }
        }
        g
    };
    rig.update(&periodic(0), RowDamage::All);
    for phase in 1..=5 {
        let g = periodic(phase);
        let changed: Vec<u16> = (1..rows as u16 - 1).collect();
        rig.update(&g, RowDamage::Rows(&changed));
        assert_matches_scratch(&rig, &g, &format!("periodic phase {phase}"));
    }
}

#[test]
fn a_cursor_row_is_rebuilt_after_a_scroll_even_when_the_caller_did_not_list_it() {
    let mut rig = Rig::new();
    let (rows, cols) = (8, 4);
    let mut g0 = scrolling_grid(rows, cols, 0);
    g0.cursor = Some(GridCursor {
        row: 0,
        col: 1,
        shape: CursorShape::Block,
    });
    rig.update(&g0, RowDamage::All);
    let mut g1 = scrolling_grid(rows, cols, 1);
    g1.cursor = g0.cursor;
    rig.r.scroll(1);
    rig.update(&g1, RowDamage::Rows(&[rows as u16 - 1]));
    let geo = rig.list.grid.unwrap();
    let cur: Vec<_> = rig
        .quads(CellLayer::Back)
        .into_iter()
        .filter(|q| Rgba::unpack(q.color) == RED)
        .collect();
    assert_eq!(cur.len(), 1, "the cursor is still drawn");
    assert_eq!(
        geo.screen_row(u32::from(cur[0].slot())),
        0,
        "on the row it never left"
    );
}

// ---- API footguns ------------------------------------------------------------------------------

#[test]
fn updating_does_not_clobber_a_translate_the_caller_animates() {
    let mut rig = Rig::new();
    rig.r.set_origin(10.0, 20.0);
    let g = Grid::new(2, 3);
    rig.update(&g, RowDamage::All);
    assert_eq!(rig.list.translate, [10.0, 20.0]);
    rig.list.translate = [10.0, 55.5];
    rig.update(&g, RowDamage::Rows(&[0]));
    assert_eq!(
        rig.list.translate,
        [10.0, 55.5],
        "a slide in progress survives the next update"
    );
    // The supported way: an offset composed with the origin, clip included.
    rig.r.set_offset(0.0, 7.5);
    rig.update(&g, RowDamage::Rows(&[]));
    assert_eq!(rig.list.translate, [10.0, 27.5]);
    assert_eq!(rig.list.clip, Some(Rect::new(10.0, 27.5, 18.0, 20.0)));
    rig.r.set_offset(0.0, 0.0);
    rig.update(&g, RowDamage::Rows(&[]));
    assert_eq!(rig.list.translate, [10.0, 20.0]);
}

#[test]
fn a_list_removed_from_the_scene_and_recreated_is_rebuilt_without_a_panic() {
    let mut rig = Rig::new();
    let mut g = Grid::new(4, 5);
    rig.update(&g, RowDamage::All);
    // The pane was hidden: its list is gone and a new, empty one appears. No `invalidate()`.
    rig.list = DisplayList::default();
    g.at(1, 1).text = "b";
    rig.update(&g, RowDamage::Rows(&[1]));
    assert_eq!(
        rig.glyphs().len(),
        20,
        "every row was rewritten into the fresh list"
    );
    assert_matches_scratch(&rig, &g, "recreated list");
    // A list someone else wrote to is also rebuilt.
    rig.list.push_glyph(Default::default());
    g.at(0, 0).text = "c";
    rig.update(&g, RowDamage::Rows(&[0]));
    assert_matches_scratch(&rig, &g, "touched list");
}

// ---- the atlas under pressure ------------------------------------------------------------------

/// Hands out one 14x4 glyph per cluster, packed into the real atlas, so a
/// tiny page forces eviction in the middle of an update.
struct AtlasText {
    calls: usize,
}
impl TextSystem for AtlasText {
    fn shape(&mut self, text: &str, _: &TextStyle, atlas: &mut GlyphAtlas) -> ShapedText {
        self.calls += 1;
        let b = text.as_bytes()[0];
        let slot = atlas
            .insert(AtlasPage::Mask, 14, 4, &[b; 56])
            .expect("an evictable shelf");
        ShapedText {
            glyphs: vec![PlacedGlyph { x: 0, y: -4, slot }],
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

fn texel(atlas: &GlyphAtlas, x: u32, y: u32) -> u8 {
    let (bytes, stride) = atlas.page_bytes(AtlasPage::Mask);
    bytes[(y * stride + x) as usize]
}

/// R4 F2: a cached shape that no list showed last frame is hit AFTER an
/// earlier cell of the same update evicted its shelf. It used to emit the old
/// coordinates, now holding another glyph, and keep them.
#[test]
fn a_cached_shape_whose_shelf_was_evicted_mid_update_is_reshaped_not_reused() {
    let mut t = AtlasText { calls: 0 };
    let mut atlas = GlyphAtlas::new(16); // three one-glyph shelves
    let mut r = GridRenderer::new(&mut t, 10.0, RED);
    let mut list = DisplayList::default();
    let mut one_row = Grid::new(1, 3);
    for (c, ch) in ["a", "b", "c"].into_iter().enumerate() {
        one_row.at(0, c).text = ch;
    }
    r.update(&one_row, RowDamage::All, &mut t, &mut atlas, &mut list);
    assert_eq!(t.calls, 3);
    atlas.advance_frame();
    // Row 0 brings a new glyph (evicting the shelf of 'a'); row 1 then hits the cached 'a'.
    let mut two_rows = Grid::new(2, 1);
    two_rows.at(0, 0).text = "d";
    two_rows.at(1, 0).text = "a";
    r.update(&two_rows, RowDamage::All, &mut t, &mut atlas, &mut list);
    assert_eq!(
        t.calls, 5,
        "'d' is new and 'a' was reshaped after its shelf died"
    );
    let geo = list.grid.unwrap();
    let mut seen = 0;
    for g in list.cell_glyphs().iter().filter(|g| !g.is_empty()) {
        let (x, y) = g.uv();
        let want = if geo.screen_row(u32::from(g.slot())) == 0 {
            b'd'
        } else {
            b'a'
        };
        assert_eq!(
            texel(&atlas, u32::from(x), u32::from(y)),
            want,
            "row {} points at the wrong texels",
            geo.screen_row(u32::from(g.slot()))
        );
        seen += 1;
    }
    assert_eq!(seen, 2);
}

// ---- large fonts ------------------------------------------------------------------------------------

/// Metrics that scale with the size, and the two glyphs that overflowed when
/// bearings were packed from the cell top: an underscore below the baseline
/// and a tall `l` above it.
struct BigText;
impl TextSystem for BigText {
    fn shape(&mut self, text: &str, style: &TextStyle, _: &mut GlyphAtlas) -> ShapedText {
        let s = style.size_px;
        let (y, h) = if text == "_" {
            (0.1 * s, 0.05 * s)
        } else {
            (-0.76 * s, 0.76 * s)
        };
        let slot = AtlasSlot::new(AtlasPage::Mask, 0, 0, (0.3 * s) as u32, h as u32);
        ShapedText {
            glyphs: vec![PlacedGlyph {
                x: (0.1 * s) as i32,
                y: y as i32,
                slot,
            }],
            advance: 0.6 * s,
        }
    }
    fn metrics(&mut self, style: &TextStyle) -> LineMetrics {
        LineMetrics {
            line_height: 1.2 * style.size_px,
            baseline: style.size_px,
            cell_advance: 0.6 * style.size_px,
        }
    }
}

#[test]
fn glyphs_survive_at_a_160_px_font_because_bearings_are_baseline_relative() {
    let mut t = BigText;
    let mut r = GridRenderer::new(&mut t, 160.0, RED);
    let (mut atlas, mut list) = (GlyphAtlas::new(64), DisplayList::default());
    let mut g = Grid::new(1, 2);
    g.at(0, 0).text = "_";
    g.at(0, 1).text = "l";
    r.update(&g, RowDamage::All, &mut t, &mut atlas, &mut list);
    assert_eq!(r.stats().oversize_glyphs, 0, "nothing dropped");
    let geo = list.grid.unwrap();
    assert_eq!((geo.cell, geo.baseline), ([96.0, 192.0], 160.0));
    let gl: Vec<_> = list
        .cell_glyphs()
        .iter()
        .filter(|g| !g.is_empty())
        .collect();
    assert_eq!(gl.len(), 2);
    let under = gl.iter().find(|g| g.col() == 0).unwrap();
    let ell = gl.iter().find(|g| g.col() == 1).unwrap();
    assert_eq!(
        (under.dy(), ell.dy()),
        (16, -121),
        "from the baseline: below and above it"
    );
}

#[test]
fn decoration_quads_saturate_instead_of_wrapping_on_a_tall_cell() {
    let mut t = BigText;
    let mut r = GridRenderer::new(&mut t, 240.0, RED); // cell height 288 > 255
    let (mut atlas, mut list) = (GlyphAtlas::new(64), DisplayList::default());
    let mut g = Grid::new(1, 2);
    g.cursor = Some(GridCursor {
        row: 0,
        col: 0,
        shape: CursorShape::Underline,
    });
    r.update(&g, RowDamage::All, &mut t, &mut atlas, &mut list);
    let bar = list
        .cell_quads(CellLayer::Front)
        .iter()
        .copied()
        .find(|q| !q.is_empty())
        .expect("cursor bar");
    assert_eq!(
        bar.dy(),
        255,
        "an underline cursor at ch=288 clamps rather than wrapping"
    );
}
