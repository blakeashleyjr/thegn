//! An owned in-memory [`GridSource`] for demos, goldens and benchmarks —
//! a stand-in until the real `thegn-term` snapshot is adapted.

use crate::grid::{
    Cell, CellExtra, CellWidth, CursorShape, GridCursor, GridSource, UnderlineStyle,
};
use crate::scene::Rgba;

/// Default foreground of the sample palette.
pub const FG: Rgba = Rgba::rgb8(0xd8, 0xde, 0xe9);
/// Default background of the sample palette.
pub const BG: Rgba = Rgba::rgb8(0x1b, 0x1f, 0x27);
/// Accent colours used by [`SampleGrid::demo`].
pub const ACCENTS: [Rgba; 4] = [
    Rgba::rgb8(0xbf, 0x61, 0x6a),
    Rgba::rgb8(0xa3, 0xbe, 0x8c),
    Rgba::rgb8(0xeb, 0xcb, 0x8b),
    Rgba::rgb8(0x81, 0xa1, 0xc1),
];

#[derive(Clone, Debug, PartialEq)]
struct OwnedCell {
    text: String,
    fg: Rgba,
    bg: Rgba,
    bold: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
    marks: String,
    width: CellWidth,
    underline_style: UnderlineStyle,
    underline_color: Option<Rgba>,
    strike: bool,
    dim: bool,
    hidden: bool,
}

impl Default for OwnedCell {
    fn default() -> Self {
        Self {
            text: String::new(),
            fg: FG,
            bg: BG,
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
            marks: String::new(),
            width: CellWidth::Narrow,
            underline_style: UnderlineStyle::None,
            underline_color: None,
            strike: false,
            dim: false,
            hidden: false,
        }
    }
}

/// Text attributes for [`SampleGrid::write`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Attrs {
    /// Foreground override.
    pub fg: Option<Rgba>,
    /// Background override.
    pub bg: Option<Rgba>,
    /// Bold.
    pub bold: bool,
    /// Italic.
    pub italic: bool,
    /// Underline.
    pub underline: bool,
    /// Inverse.
    pub inverse: bool,
    /// Underline style (overrides `underline`).
    pub underline_style: UnderlineStyle,
    /// Underline colour.
    pub underline_color: Option<Rgba>,
    /// Strikeout.
    pub strike: bool,
    /// Dim.
    pub dim: bool,
    /// Hidden.
    pub hidden: bool,
}

/// A grid of owned cells.
#[derive(Clone, Debug)]
pub struct SampleGrid {
    rows: u16,
    cols: u16,
    cells: Vec<OwnedCell>,
    /// The cursor, if visible.
    pub cursor: Option<GridCursor>,
}

impl SampleGrid {
    /// A blank `rows × cols` grid.
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            rows,
            cols,
            cells: vec![OwnedCell::default(); rows as usize * cols as usize],
            cursor: None,
        }
    }

    /// Resize, keeping the top-left content.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let mut next = Self::new(rows, cols);
        for r in 0..rows.min(self.rows) {
            for c in 0..cols.min(self.cols) {
                next.cells[r as usize * cols as usize + c as usize] =
                    self.cells[r as usize * self.cols as usize + c as usize].clone();
            }
        }
        next.cursor = self.cursor.filter(|k| k.row < rows && k.col < cols);
        *self = next;
    }

    /// Write `s` (one cluster per `char`) at `(row, col)`, clipped to the row.
    pub fn write(&mut self, row: u16, col: u16, s: &str, a: Attrs) {
        if row >= self.rows {
            return;
        }
        for (i, ch) in s.chars().enumerate() {
            let c = col as usize + i;
            if c >= self.cols as usize {
                break;
            }
            let cell = &mut self.cells[row as usize * self.cols as usize + c];
            cell.text.clear();
            cell.text.push(ch);
            cell.fg = a.fg.unwrap_or(FG);
            cell.bg = a.bg.unwrap_or(BG);
            cell.bold = a.bold;
            cell.italic = a.italic;
            cell.underline = a.underline;
            cell.inverse = a.inverse;
            cell.marks.clear();
            cell.width = CellWidth::Narrow;
            cell.underline_style = a.underline_style;
            cell.underline_color = a.underline_color;
            cell.strike = a.strike;
            cell.dim = a.dim;
            cell.hidden = a.hidden;
        }
    }

    /// Write one double-width character at `(row, col)`: a wide cell and
    /// its spacer.
    pub fn write_wide(&mut self, row: u16, col: u16, ch: char, a: Attrs) {
        if col + 1 >= self.cols || row >= self.rows {
            return;
        }
        let mut buf = [0u8; 4];
        self.write(row, col, ch.encode_utf8(&mut buf), a);
        self.write(row, col + 1, "", a);
        let w = self.cols as usize;
        self.cells[row as usize * w + col as usize].width = CellWidth::Wide;
        self.cells[row as usize * w + col as usize + 1].width = CellWidth::Spacer;
    }

    /// Write `base` followed by combining `marks` into one cell.
    pub fn write_cluster(&mut self, row: u16, col: u16, base: char, marks: &str, a: Attrs) {
        let mut buf = [0u8; 4];
        self.write(row, col, base.encode_utf8(&mut buf), a);
        if row < self.rows && col < self.cols {
            self.cells[row as usize * self.cols as usize + col as usize].marks = marks.to_string();
        }
    }

    /// Clear one row to blanks.
    pub fn clear_row(&mut self, row: u16) {
        if row < self.rows {
            let start = row as usize * self.cols as usize;
            for c in &mut self.cells[start..start + self.cols as usize] {
                *c = OwnedCell::default();
            }
        }
    }

    /// A fixed demo screen: a prompt, coloured `ls` output, a status row
    /// with a background run, bold/italic/underline/inverse samples, and
    /// a block cursor.
    pub fn demo(rows: u16, cols: u16) -> Self {
        let mut g = Self::new(rows, cols);
        let plain = Attrs::default();
        let fg = |c| Attrs {
            fg: Some(c),
            ..Attrs::default()
        };
        g.write(
            0,
            0,
            "~/thegn $ ls",
            Attrs {
                bold: true,
                ..fg(ACCENTS[1])
            },
        );
        g.write(1, 0, "crates/  docs/  gui/  justfile", fg(ACCENTS[3]));
        g.write(
            2,
            0,
            "bold",
            Attrs {
                bold: true,
                ..plain
            },
        );
        g.write(
            2,
            5,
            "italic",
            Attrs {
                italic: true,
                ..plain
            },
        );
        g.write(
            2,
            12,
            "under",
            Attrs {
                underline: true,
                ..plain
            },
        );
        g.write(
            2,
            18,
            "inverse",
            Attrs {
                inverse: true,
                ..plain
            },
        );
        g.write(
            3,
            0,
            " main  +2 ~1 ",
            Attrs {
                bg: Some(ACCENTS[2]),
                fg: Some(BG),
                ..plain
            },
        );
        g.write(4, 0, "box: ┌─┐ │ └─┘  ünïcödé", plain);
        if rows > 6 {
            let curly = Attrs {
                underline_style: UnderlineStyle::Curly,
                underline_color: Some(ACCENTS[0]),
                ..plain
            };
            g.write(5, 0, "curly", curly);
            g.write(
                5,
                6,
                "double",
                Attrs {
                    underline_style: UnderlineStyle::Double,
                    ..plain
                },
            );
            g.write(
                5,
                13,
                "strike",
                Attrs {
                    strike: true,
                    ..plain
                },
            );
            g.write(5, 20, "dim", Attrs { dim: true, ..plain });
            g.write_wide(5, 24, '漢', plain);
            g.write_cluster(5, 27, 'e', "\u{301}", plain);
        }
        for r in 6..rows {
            let line = format!("{r:>3} the quick brown fox jumps over the lazy dog 0123456789");
            g.write(r, 0, &line, fg(ACCENTS[(r % 4) as usize]));
        }
        g.cursor = Some(GridCursor {
            row: 0,
            col: 13.min(cols.saturating_sub(1)),
            shape: CursorShape::Block,
        });
        g
    }
}

impl GridSource for SampleGrid {
    fn rows(&self) -> u16 {
        self.rows
    }
    fn cols(&self) -> u16 {
        self.cols
    }
    fn cell(&self, row: u16, col: u16) -> Cell<'_> {
        let c = &self.cells[row as usize * self.cols as usize + col as usize];
        Cell {
            text: &c.text,
            fg: c.fg,
            bg: c.bg,
            bold: c.bold,
            italic: c.italic,
            underline: c.underline,
            inverse: c.inverse,
        }
    }
    fn cursor(&self) -> Option<GridCursor> {
        self.cursor
    }
    fn default_bg(&self) -> Rgba {
        BG
    }
    fn cell_extra(&self, row: u16, col: u16) -> CellExtra<'_> {
        let c = &self.cells[row as usize * self.cols as usize + col as usize];
        CellExtra::default()
            .with_width(c.width)
            .with_marks(&c.marks)
            .with_underline(c.underline_style)
            .with_underline_color(c.underline_color)
            .with_strike(c.strike)
            .with_dim(c.dim)
            .with_hidden(c.hidden)
    }
}

use crate::atlas::GlyphAtlas;
use crate::grid::{GridRenderer, RowDamage};
use crate::scene::{ListId, QuadInstance, Rect, Scene};
use crate::text::{FontFamily, TextStyle, TextSystem};

/// The sidebar zone's list id in [`DemoScene`].
pub const ZONE_SIDEBAR: ListId = ListId::Zone(0);
/// The tab bar zone's list id.
pub const ZONE_TABBAR: ListId = ListId::Zone(1);
/// The status bar zone's list id.
pub const ZONE_STATUSBAR: ListId = ListId::Zone(2);
/// The demo pane's list id.
pub const PANE: ListId = ListId::Pane(1);

const SIDEBAR_BG: Rgba = Rgba::rgb8(0x15, 0x18, 0x1e);
const BAR_BG: Rgba = Rgba::rgb8(0x22, 0x27, 0x30);
const SELECT: Rgba = Rgba::rgb8(0x2e, 0x34, 0x40);
const MUTED: Rgba = Rgba::rgb8(0x8a, 0x93, 0xa5);

/// A chrome-like demo: sidebar, tab bar and status bar zones (rounded rects
/// and proportional labels) around one terminal pane. Layout is in logical
/// pixels × `scale`.
#[derive(Debug)]
pub struct DemoScene {
    /// The pane content.
    pub grid: SampleGrid,
    /// The pane renderer.
    pub grid_renderer: GridRenderer,
    scale: f32,
}

impl DemoScene {
    /// Pane font size in logical pixels.
    pub const MONO_PX: f32 = 14.0;
    /// UI font size in logical pixels.
    pub const UI_PX: f32 = 13.0;

    /// A demo at `scale` (physical / logical pixels).
    pub fn new(text: &mut dyn TextSystem, scale: f32) -> Self {
        Self {
            grid: SampleGrid::demo(24, 80),
            grid_renderer: GridRenderer::new(text, Self::MONO_PX * scale, ACCENTS[2]),
            scale,
        }
    }

    /// Change the scale factor (fonts are re-sized; call [`Self::layout`] next).
    pub fn set_scale(&mut self, text: &mut dyn TextSystem, scale: f32) {
        self.scale = scale;
        self.grid_renderer
            .set_font_size(text, Self::MONO_PX * scale);
    }

    /// The pane rect for a `w × h` physical viewport.
    pub fn pane_rect(&self, (w, h): (u32, u32)) -> Rect {
        let s = self.scale;
        let (x, y) = ((180.0 + 8.0) * s, (32.0 + 8.0) * s);
        Rect::new(
            x,
            y,
            (w as f32 - x - 8.0 * s).max(0.0),
            (h as f32 - y - (24.0 + 8.0) * s).max(0.0),
        )
    }

    /// Full rebuild for a `w × h` physical viewport: every zone list and the
    /// whole pane (the `Full` plan).
    pub fn layout(
        &mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        scene: &mut Scene,
        (w, h): (u32, u32),
    ) {
        let s = self.scale;
        let (wf, hf) = (w as f32, h as f32);
        let ui = TextStyle::new(FontFamily::Sans, Self::UI_PX * s);
        let ui_bold = TextStyle { bold: true, ..ui };
        let m = text.metrics(&ui);

        let side = scene.list_mut(ZONE_SIDEBAR);
        side.clear();
        side.clip = Some(Rect::new(0.0, 0.0, 180.0 * s, hf));
        side.push_quad(QuadInstance::solid(
            Rect::new(0.0, 0.0, 180.0 * s, hf),
            SIDEBAR_BG,
        ));
        side.push_quad(QuadInstance::new(
            Rect::new(8.0 * s, 44.0 * s, 164.0 * s, 26.0 * s),
            SELECT,
            ACCENTS[3],
            1.0 * s,
            6.0 * s,
        ));
        let label = |y: f32| y * s + (26.0 * s - m.line_height) / 2.0 + m.baseline;
        text.shape("thegn", &ui_bold, atlas).emit(
            scene.list_mut(ZONE_SIDEBAR),
            16.0 * s,
            label(10.0),
            FG,
        );
        text.shape("tg/merry-stream", &ui, atlas).emit(
            scene.list_mut(ZONE_SIDEBAR),
            20.0 * s,
            label(44.0),
            FG,
        );
        text.shape("main", &ui, atlas).emit(
            scene.list_mut(ZONE_SIDEBAR),
            20.0 * s,
            label(74.0),
            MUTED,
        );

        let tabs = scene.list_mut(ZONE_TABBAR);
        tabs.clear();
        tabs.clip = Some(Rect::new(
            180.0 * s,
            0.0,
            (wf - 180.0 * s).max(0.0),
            32.0 * s,
        ));
        tabs.push_quad(QuadInstance::solid(
            Rect::new(180.0 * s, 0.0, wf, 32.0 * s),
            BAR_BG,
        ));
        let mut x = 188.0 * s;
        for (i, name) in ["merry-stream", "main", "docs"].into_iter().enumerate() {
            let shaped = text.shape(name, &ui, atlas);
            let tw = shaped.advance + 24.0 * s;
            let fill = if i == 0 { SELECT } else { BAR_BG };
            let border = if i == 0 { ACCENTS[3] } else { SELECT };
            scene.list_mut(ZONE_TABBAR).push_quad(QuadInstance::new(
                Rect::new(x, 4.0 * s, tw, 24.0 * s),
                fill,
                border,
                s,
                5.0 * s,
            ));
            let base = 4.0 * s + (24.0 * s - m.line_height) / 2.0 + m.baseline;
            shaped.emit(
                scene.list_mut(ZONE_TABBAR),
                x + 12.0 * s,
                base,
                if i == 0 { FG } else { MUTED },
            );
            x += tw + 6.0 * s;
        }

        let bar = scene.list_mut(ZONE_STATUSBAR);
        bar.clear();
        bar.z = 2;
        bar.clip = Some(Rect::new(
            180.0 * s,
            hf - 24.0 * s,
            (wf - 180.0 * s).max(0.0),
            24.0 * s,
        ));
        bar.push_quad(QuadInstance::solid(
            Rect::new(180.0 * s, hf - 24.0 * s, wf, 24.0 * s),
            BAR_BG,
        ));
        let base = hf - 24.0 * s + (24.0 * s - m.line_height) / 2.0 + m.baseline;
        text.shape("NORMAL  ·  0 idle wakes  ·  redraw on damage", &ui, atlas)
            .emit(scene.list_mut(ZONE_STATUSBAR), 188.0 * s, base, MUTED);

        let pane = self.pane_rect((w, h));
        let (cols, rows) = self.grid_renderer.fit(pane.w, pane.h);
        if (rows, cols) != (self.grid.rows(), self.grid.cols()) {
            self.grid.resize(rows, cols);
        }
        self.grid_renderer.set_origin(pane.x, pane.y);
        scene.list_mut(PANE).z = 1;
        self.update_pane(text, atlas, scene, RowDamage::All);
    }

    /// Pane-only update (the `Incremental` plan): rebuild just the damaged rows.
    pub fn update_pane(
        &mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        scene: &mut Scene,
        rows: RowDamage<'_>,
    ) {
        self.grid_renderer
            .update(&self.grid, rows, text, atlas, scene.list_mut(PANE));
    }
}

/// A ready-made scene plus the text system and atlas that produced it, for
/// screenshots and golden images.
#[derive(Debug)]
pub struct Showcase {
    /// The text system (bundled default face; native system fonts are loaded).
    pub text: crate::text::CosmicText,
    /// The atlas the scene's glyphs live in.
    pub atlas: GlyphAtlas,
    /// The display lists.
    pub scene: Scene,
    /// Viewport size in physical pixels.
    pub size: (u32, u32),
    /// Clear colour.
    pub clear: Rgba,
}

/// The chrome-and-pane demo at `scale`.
pub fn demo_showcase(scale: f32) -> Showcase {
    let mut text = crate::text::CosmicText::new();
    let mut atlas = GlyphAtlas::default();
    let mut scene = Scene::new();
    let mut demo = DemoScene::new(&mut text, scale);
    let size = ((560.0 * scale) as u32, (260.0 * scale) as u32);
    demo.layout(&mut text, &mut atlas, &mut scene, size);
    Showcase {
        text,
        atlas,
        scene,
        size,
        clear: BG,
    }
}

/// Every terminal feature in one pane: box drawing in all weights, blocks,
/// shades, braille, sextants, Powerline, underline styles, strikeout, dim,
/// inverse, wide and combining cells, a selection and a hollow cursor.
pub fn terminal_showcase(scale: f32) -> Showcase {
    use crate::grid::{CellRange, HighlightKind, HighlightStyle};
    let mut text = crate::text::CosmicText::new();
    let mut atlas = GlyphAtlas::default();
    let mut scene = Scene::new();
    let mut r = GridRenderer::new(&mut text, 14.0 * scale, ACCENTS[2]);
    let plain = Attrs::default();
    let acc = |i: usize| Attrs {
        fg: Some(ACCENTS[i]),
        ..plain
    };
    let mut g = SampleGrid::new(10, 46);
    g.write(0, 0, "┌──────┬──────┐ ╭────╮ ╔═══╦═══╗", acc(3));
    g.write(1, 0, "│ cell │ cell │ │round│ ║ a ║ b ║", acc(3));
    g.write(2, 0, "├──────┼──────┤ ╰────╯ ╠═══╬═══╣", acc(3));
    g.write(3, 0, "└──────┴──────┘ ┏━┳━┓ ┃ ╌╌ ┄┄ ╚═══╩═══╝", acc(3));
    g.write(
        4,
        0,
        "▀▄█▌▐ ░▒▓ ▁▂▃▄▅▆▇█ ▘▝▖▗▚▞ ⣿⠿⡇⢸ \u{1FB00}\u{1FB13}\u{1FB3B} ╱╲╳",
        plain,
    );
    g.write(
        5,
        0,
        "\u{E0B0}\u{E0B1}\u{E0B2}\u{E0B3} \u{E0A0} main \u{E0A2}\u{E0B4}\u{E0B6}",
        acc(1),
    );
    let u = |style| Attrs {
        underline_style: style,
        underline_color: Some(ACCENTS[0]),
        ..plain
    };
    g.write(6, 0, "curly", u(crate::grid::UnderlineStyle::Curly));
    g.write(6, 6, "double", u(crate::grid::UnderlineStyle::Double));
    g.write(6, 13, "dotted", u(crate::grid::UnderlineStyle::Dotted));
    g.write(6, 20, "dashed", u(crate::grid::UnderlineStyle::Dashed));
    g.write(
        6,
        27,
        "under",
        Attrs {
            underline: true,
            ..plain
        },
    );
    g.write(
        7,
        0,
        "strike",
        Attrs {
            strike: true,
            ..plain
        },
    );
    g.write(7, 7, "dim", Attrs { dim: true, ..plain });
    g.write(
        7,
        11,
        "inverse",
        Attrs {
            inverse: true,
            ..plain
        },
    );
    g.write(
        7,
        19,
        "bold",
        Attrs {
            bold: true,
            ..plain
        },
    );
    g.write(
        7,
        24,
        "italic",
        Attrs {
            italic: true,
            ..plain
        },
    );
    g.write(
        7,
        31,
        "hidden",
        Attrs {
            hidden: true,
            ..plain
        },
    );
    g.write_wide(8, 0, '\u{FF21}', plain);
    g.write_cluster(8, 3, 'e', "\u{301}", plain);
    g.write(8, 5, "wide + combining", plain);
    g.cursor = Some(GridCursor {
        row: 9,
        col: 4,
        shape: CursorShape::Block,
    });
    r.set_focused(false);
    r.set_highlights(
        HighlightKind::Selection,
        &crate::grid::selection_ranges((1, 2), (2, 9), 46, false),
        Some(HighlightStyle {
            bg: Rgba::rgba8(0x81, 0xa1, 0xc1, 110),
            fg: None,
        }),
    );
    r.set_highlights(
        HighlightKind::Search,
        &[CellRange {
            row: 4,
            start: 6,
            end: 9,
        }],
        Some(HighlightStyle {
            bg: Rgba::rgba8(0xeb, 0xcb, 0x8b, 200),
            fg: Some(BG),
        }),
    );
    let (cw, ch) = r.cell_size();
    let pad = (8.0 * scale).round();
    r.set_origin(pad, pad);
    r.update(
        &g,
        RowDamage::All,
        &mut text,
        &mut atlas,
        scene.list_mut(PANE),
    );
    let size = (
        (g.cols() as f32 * cw + 2.0 * pad) as u32,
        (g.rows() as f32 * ch + 2.0 * pad) as u32,
    );
    Showcase {
        text,
        atlas,
        scene,
        size,
        clear: BG,
    }
}

/// Layered rendering: page content, a dim layer, a modal with a soft shadow
/// inside a rounded clip, and a translucent toast — all in one pass.
pub fn layers_showcase(scale: f32) -> Showcase {
    let mut text = crate::text::CosmicText::new();
    let mut atlas = GlyphAtlas::default();
    let mut scene = Scene::new();
    let s = scale;
    let size = ((420.0 * s) as u32, (260.0 * s) as u32);
    let vp = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
    let ui = TextStyle::new(FontFamily::Sans, 13.0 * s);
    let m = text.metrics(&ui);

    let page = scene.list_mut(ListId::Zone(0));
    for i in 0..8 {
        let y = (12.0 + i as f32 * 30.0) * s;
        page.push_quad(QuadInstance::new(
            Rect::new(12.0 * s, y, 396.0 * s, 24.0 * s),
            if i % 2 == 0 { SELECT } else { BAR_BG },
            ACCENTS[i % 4],
            s,
            4.0 * s,
        ));
        text.shape(&format!("underlay row {i}"), &ui, &mut atlas)
            .emit(
                page,
                22.0 * s,
                y + (24.0 * s - m.line_height) / 2.0 + m.baseline,
                FG,
            );
    }
    scene.dim_layer(ListId::Zone(1), 10, vp, Rgba::rgba8(0, 0, 0, 150));

    let card = Rect::new(80.0 * s, 56.0 * s, 260.0 * s, 130.0 * s);
    let modal = scene.list_mut(ListId::Zone(2));
    modal.z = 11;
    modal.clip = Some(card.inflate(30.0 * s));
    modal.push_quad(QuadInstance::shadow(
        card,
        [0.0, 8.0 * s],
        10.0 * s,
        12.0 * s,
        Rgba::rgba8(0, 0, 0, 200),
    ));
    modal.push_quad(QuadInstance::new(card, SIDEBAR_BG, ACCENTS[3], s, 12.0 * s));
    text.shape(
        "Command palette",
        &TextStyle { bold: true, ..ui },
        &mut atlas,
    )
    .emit(modal, card.x + 16.0 * s, card.y + 28.0 * s, FG);
    text.shape("Esc closes — one pass, no blur", &ui, &mut atlas)
        .emit(modal, card.x + 16.0 * s, card.y + 56.0 * s, MUTED);

    let toast = Rect::new(232.0 * s, 206.0 * s, 170.0 * s, 36.0 * s);
    let t = scene.list_mut(ListId::Zone(3));
    t.z = 12;
    t.opacity = 0.8;
    t.clip = Some(toast);
    t.clip_radius = 10.0 * s;
    t.push_quad(QuadInstance::solid(toast, ACCENTS[1]));
    text.shape("Saved", &ui, &mut atlas)
        .emit(t, toast.x + 14.0 * s, toast.y + 22.0 * s, BG);
    Showcase {
        text,
        atlas,
        scene,
        size,
        clear: BG,
    }
}
