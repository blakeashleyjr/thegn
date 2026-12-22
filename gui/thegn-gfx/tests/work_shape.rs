//! The grid's upload budget, pinned. No GPU: the planner decides the bytes,
//! the renderer only executes them. Real text, real atlas, a 200x60 pane.
//!
//! The numbers to beat (before cell instances and the row ring): 64-byte
//! instances in fixed slots, ~3 MB per pane, and any scroll re-uploading all
//! of it (~18.5 MB per frame with six panes).

use thegn_gfx::sample::{Attrs, SampleGrid};
use thegn_gfx::upload::{PinTracker, UploadPlan, UploadTracker};
use thegn_gfx::{CosmicText, GlyphAtlas, GridRenderer, ListId, RowDamage, Scene, TextSystem};

const ROWS: u16 = 60;
const COLS: u16 = 200;
/// What one row of full text costs: 200 glyphs at 16 bytes, plus slack.
const ROW_BYTES: u64 = COLS as u64 * 16 + 512;

/// Row `r` of a screen that has scrolled `n` lines: distinct text per line.
fn line(n: usize) -> String {
    // A unique line number up front, so no two lines of a screen look alike.
    let mut s = format!("{n:06} ");
    s.extend((s.len()..COLS as usize).map(|c| char::from(b'a' + ((c * 7 + n * 5) % 26) as u8)));
    s
}

fn screen(base: usize) -> SampleGrid {
    let mut g = SampleGrid::new(ROWS, COLS);
    for r in 0..ROWS {
        g.write(r, 0, &line(r as usize + base), Attrs::default());
    }
    g
}

struct Pane {
    id: ListId,
    renderer: GridRenderer,
}

struct Rig {
    text: CosmicText,
    atlas: GlyphAtlas,
    scene: Scene,
    tracker: UploadTracker,
    plan: UploadPlan,
}

impl Rig {
    fn new() -> Self {
        Self {
            text: CosmicText::new(),
            atlas: GlyphAtlas::default(),
            scene: Scene::new(),
            tracker: UploadTracker::default(),
            plan: UploadPlan::default(),
        }
    }

    fn pane(&mut self, n: u64) -> Pane {
        let mut renderer =
            GridRenderer::new(&mut self.text, 14.0, thegn_gfx::Rgba::rgb8(255, 200, 0));
        renderer.set_origin(10.0 + n as f32 * 3.0, 20.0);
        Pane {
            id: ListId::Pane(n),
            renderer,
        }
    }

    fn update(&mut self, p: &mut Pane, g: &SampleGrid, d: RowDamage<'_>) {
        p.renderer.update(
            g,
            d,
            &mut self.text,
            &mut self.atlas,
            self.scene.list_mut(p.id),
        );
    }

    /// Plan one frame; returns `(instance bytes, uniform writes)`.
    fn frame(&mut self) -> (u64, usize) {
        self.tracker.plan(&mut self.scene, &mut self.plan);
        (self.plan.instance_bytes, self.plan.transforms.len())
    }
}

#[test]
fn a_full_pane_costs_a_fraction_of_the_old_fixed_slots_and_then_nothing() {
    let mut rig = Rig::new();
    let mut p = rig.pane(1);
    let g = screen(0);
    rig.update(&mut p, &g, RowDamage::All);
    let (bytes, _) = rig.frame();
    // 12,000 glyphs at 16 B plus runs: well under 1/10 of the old ~3 MB.
    assert!(
        bytes > 150_000 && bytes < 300_000,
        "initial upload {bytes} B"
    );
    // An unchanged scene uploads zero: not instances, not uniforms.
    rig.update(&mut p, &g, RowDamage::All);
    assert_eq!(rig.frame(), (0, 0));
    assert_eq!(rig.plan.lists_skipped, 1);
}

#[test]
fn scrolling_one_line_uploads_about_one_row_and_one_uniform() {
    let mut rig = Rig::new();
    let mut p = rig.pane(1);
    rig.update(&mut p, &screen(0), RowDamage::All);
    rig.frame();
    // With the emulator's scroll delta: only the new bottom row is damaged.
    p.renderer.scroll(1);
    rig.update(&mut p, &screen(1), RowDamage::Rows(&[ROWS - 1]));
    let (bytes, uniforms) = rig.frame();
    assert!(
        bytes > 0 && bytes <= ROW_BYTES,
        "scroll by hint uploaded {bytes} B (budget {ROW_BYTES})"
    );
    assert_eq!(uniforms, 1, "the ring offset is the one uniform write");
    // Without the delta (the diff reports every row): found from the hashes.
    rig.update(&mut p, &screen(2), RowDamage::All);
    let (bytes, uniforms) = rig.frame();
    assert!(
        bytes > 0 && bytes <= ROW_BYTES,
        "inferred scroll uploaded {bytes} B"
    );
    assert_eq!(uniforms, 1);
    // Several lines at once cost that many rows.
    rig.update(&mut p, &screen(5), RowDamage::All);
    let (bytes, _) = rig.frame();
    assert!(
        bytes <= 3 * ROW_BYTES,
        "three-line scroll uploaded {bytes} B"
    );
    assert_eq!(p.renderer.stats().scrolls, 3);
}

#[test]
fn six_panes_each_receiving_a_line_stay_under_a_hard_ceiling() {
    let mut rig = Rig::new();
    let mut panes: Vec<Pane> = (1..=6).map(|n| rig.pane(n)).collect();
    for p in &mut panes {
        rig.update(p, &screen(p_base(p)), RowDamage::All);
    }
    let (initial, _) = rig.frame();
    assert!(initial < 6 * 300_000, "six panes: {initial} B up front");
    // What the app really sends: no scroll hint, and every row whose content
    // differs from the last snapshot (after a scroll that is all of them).
    let every_row: Vec<u16> = (0..ROWS).collect();
    for p in &mut panes {
        rig.update(p, &screen(p_base(p) + 1), RowDamage::Rows(&every_row));
    }
    let (bytes, uniforms) = rig.frame();
    // The old path: ~18.5 MB. The new one: six rows and six uniforms.
    assert!(
        bytes <= 6 * ROW_BYTES,
        "six scrolling panes uploaded {bytes} B"
    );
    assert!(bytes < 25_000, "hard ceiling: {bytes} B");
    assert_eq!(uniforms, 6);
}

fn p_base(p: &Pane) -> usize {
    match p.id {
        ListId::Pane(n) => n as usize * 100,
        ListId::Zone(_) => 0,
    }
}

/// A tabline that never changes above a scrolling body, reported the way the
/// app reports it (no hint, the body's rows listed). The fixed row is put
/// back, so the cost is the new row plus the header, not the whole pane.
#[test]
fn a_scroll_under_a_fixed_header_costs_two_rows_not_a_pane() {
    let mut rig = Rig::new();
    let mut p = rig.pane(1);
    let with_header = |base: usize| {
        let mut g = screen(base);
        g.write(
            0,
            0,
            &format!("{:<width$}", "TABLINE", width = COLS as usize),
            Attrs::default(),
        );
        g
    };
    rig.update(&mut p, &with_header(0), RowDamage::All);
    rig.frame();
    let body: Vec<u16> = (1..ROWS).collect();
    rig.update(&mut p, &with_header(1), RowDamage::Rows(&body));
    let (bytes, uniforms) = rig.frame();
    assert_eq!(p.renderer.stats().scrolls, 1);
    assert!(
        bytes <= 2 * ROW_BYTES,
        "scroll under a header uploaded {bytes} B (budget {})",
        2 * ROW_BYTES
    );
    assert_eq!(uniforms, 1);
}

#[test]
fn moving_a_pane_uploads_no_instances_at_all() {
    let mut rig = Rig::new();
    let mut p = rig.pane(1);
    let g = screen(0);
    rig.update(&mut p, &g, RowDamage::All);
    rig.frame();
    p.renderer.set_origin(250.0, 40.0);
    rig.update(&mut p, &g, RowDamage::All);
    assert_eq!(rig.frame(), (0, 1), "a splitter drag is one uniform write");
}

#[test]
fn one_edited_row_uploads_one_row_and_a_cursor_jump_two_separate_ranges() {
    let mut rig = Rig::new();
    let mut p = rig.pane(1);
    let mut g = screen(0);
    rig.update(&mut p, &g, RowDamage::All);
    rig.frame();
    g.write(30, 0, &line(999), Attrs::default());
    rig.update(&mut p, &g, RowDamage::Rows(&[30]));
    let (bytes, uniforms) = rig.frame();
    assert!(bytes <= ROW_BYTES, "{bytes}");
    assert_eq!(uniforms, 0);
    // A cursor from row 10 to row 50 rewrites those two rows, not the 40 between.
    g.cursor = Some(thegn_gfx::GridCursor {
        row: 10,
        col: 3,
        shape: thegn_gfx::CursorShape::Block,
    });
    rig.update(&mut p, &g, RowDamage::Rows(&[]));
    rig.frame();
    g.cursor = Some(thegn_gfx::GridCursor {
        row: 50,
        col: 3,
        shape: thegn_gfx::CursorShape::Block,
    });
    rig.update(&mut p, &g, RowDamage::Rows(&[]));
    let (bytes, _) = rig.frame();
    assert!(bytes <= 2 * ROW_BYTES, "cursor jump uploaded {bytes} B");
    let glyph_ops: Vec<_> = rig
        .plan
        .ops
        .iter()
        .filter(|o| o.which == thegn_gfx::Channel::CellGlyphs)
        .collect();
    assert_eq!(
        glyph_ops.len(),
        2,
        "two rows far apart are two writes, not one span: {glyph_ops:?}"
    );
}

#[test]
fn rebuilding_unchanged_text_does_not_reshape_or_reupload() {
    let mut rig = Rig::new();
    let mut p = rig.pane(1);
    let g = screen(0);
    rig.update(&mut p, &g, RowDamage::All);
    rig.frame();
    let (shaped, inserted) = (p.renderer.stats().shaped, rig.atlas.stats().inserted);
    // Nothing in this rig uploads the atlas, so settle it first: what follows must add no pixels.
    let mut strips = Vec::new();
    rig.atlas
        .drain_dirty(thegn_gfx::AtlasPage::Mask, 8, &mut strips);
    assert!(!rig.atlas.has_uploads());
    let built = p.renderer.stats().rows_built;
    p.renderer.invalidate();
    rig.update(&mut p, &g, RowDamage::All);
    assert_eq!(
        p.renderer.stats().shaped,
        shaped,
        "the shape cache survives an invalidate"
    );
    assert_eq!(
        rig.atlas.stats().inserted,
        inserted,
        "no glyph is rasterised again"
    );
    assert!(!rig.atlas.has_uploads(), "no atlas pixel is uploaded again");
    // What an invalidate does cost is the instances: every row is rewritten.
    assert_eq!(p.renderer.stats().rows_built, built + u64::from(ROWS));
    assert!(
        rig.frame().0 > 150_000,
        "the rebuilt pane is a full instance upload"
    );
}

/// A shelf a retained list still draws from survives atlas pressure; one it
/// stopped using does not.
#[test]
fn retained_lists_pin_their_atlas_shelves() {
    let mut text = CosmicText::new();
    let mut atlas = GlyphAtlas::new(96);
    let style = thegn_gfx::TextStyle::new(thegn_gfx::FontFamily::Mono, 12.0);
    let kept = text.shape("H", &style, &mut atlas);
    let mut scene = Scene::new();
    kept.emit(
        scene.list_mut(ListId::Zone(0)),
        0.0,
        10.0,
        thegn_gfx::Rgba::rgb8(255, 255, 255),
    );
    let mut pins = PinTracker::default();
    pins.refresh(ListId::Zone(0), scene.list(ListId::Zone(0)).unwrap());
    let [mask, color] = pins.take_merged().expect("first scan");
    atlas.set_pins(mask, color);
    assert!(pins.take_merged().is_none(), "nothing changed since");
    // Overfill: sizes the list never draws.
    for size in 8..70 {
        atlas.advance_frame();
        text.shape(
            "abcdefghijkl",
            &thegn_gfx::TextStyle::new(thegn_gfx::FontFamily::Mono, size as f32),
            &mut atlas,
        );
    }
    assert!(atlas.stats().evicted_shelves > 0);
    assert!(
        atlas.is_live(&kept.glyphs[0].slot),
        "the pinned shelf was never evicted"
    );
    // The list is removed: the shelf is fair game again.
    pins.remove(ListId::Zone(0));
    let [mask, color] = pins.take_merged().expect("removal is a change");
    atlas.set_pins(mask, color);
    for size in 8..70 {
        atlas.advance_frame();
        text.shape(
            "abcdefghijkl",
            &thegn_gfx::TextStyle::new(thegn_gfx::FontFamily::Mono, size as f32 + 0.5),
            &mut atlas,
        );
    }
    assert!(!atlas.is_live(&kept.glyphs[0].slot));
    let _ = text.metrics(&style);
}
