//! App state → retained display lists. GPU-free (it writes a `Scene`), so
//! its work shape is unit-tested.
//!
//! - One list per chrome zone and one per visible pane. Each chrome zone is a
//!   [`Zone`](crate::ui::zone::Zone) in its own module, painted through the
//!   [`Painter`](crate::ui::painter::Painter) from design tokens.
//! - A zone is **memoised on a hash of its inputs**: an unchanged zone is not
//!   rebuilt, so even a `Full` frame touches (and uploads) nothing for it.
//! - The painter registers hit regions as it paints; the app's pointer
//!   queries read that map ([`crate::hit`]).
//! - UI text is shaped once per (string, style) and cached; the terminal
//!   grid has its own per-cluster cache (`GridRenderer`). A warm frame shapes
//!   nothing and allocates no cache key.
//! - The sidebar list scrolls by its transform (`DisplayList::translate`),
//!   not by re-uploading instances, and only builds the rows near the viewport.
//! - `incremental` touches only what the plan names: pane output rewrites
//!   that pane's dirty rows and nothing else.

use std::collections::HashMap;

use thegn_gfx::{
    GlyphAtlas, GridRenderer, LineMetrics, ListId, Rect, Scene, ShapedText, TextStyle, TextSystem,
};
use thegn_ui_core::PaneId;

use crate::app::{App, Focus};
use crate::hit::Hit;
use crate::layout::{Layout, PaneGeom, intersect};
use crate::term_grid::TermGrid;
use crate::theme::Theme;
use crate::ui::hash::InputHasher;
use crate::ui::hit_map::{HitMap, SharedHitMap};
use crate::ui::layer::{Layer, LayerKind, LayerStack};
use crate::ui::painter::Interaction;
use crate::ui::tokens::{self, Tokens, z};
use crate::ui::zone::{BuildCx, Engine, PaneDrawn};

mod accessory;
mod bindings;
mod calendar;
mod center;
mod checks;
mod dialog;
mod diff;
mod empty;
mod handles;
pub(crate) mod masthead;
mod monitor;
mod media;
mod palette;
mod panel;
mod pins;
mod pipeline;
mod pr;
mod queues;
mod readout;
mod search;
mod search_global;
mod shares;
mod sidebar;
mod statusbar;
mod surface;
mod tabs;
mod theme_builder;
mod toasts;
mod tooltip;
mod tui_banner;
mod usage;

/// Terminal font size (logical px).
pub const MONO_PX: f32 = tokens::TERMINAL_PX;
/// Fit-to-pane never shrinks a grid below this font size (physical px); it
/// clips instead.
pub const FIT_FLOOR_PX: f32 = tokens::FIT_FLOOR_PX;

/// Display-list ids of the chrome zones.
pub mod ids {
    use thegn_gfx::ListId;
    /// Masthead.
    pub const MASTHEAD: ListId = ListId::Zone(10);
    /// Sidebar frame and header.
    pub const SIDEBAR: ListId = ListId::Zone(11);
    /// The sidebar's scrolling rows.
    pub const SIDEBAR_ROWS: ListId = ListId::Zone(12);
    /// Tab bar.
    pub const TABBAR: ListId = ListId::Zone(13);
    /// Center background, pane headers, split lines.
    pub const CENTER: ListId = ListId::Zone(14);
    /// Focus ring over the panes.
    pub const CENTER_TOP: ListId = ListId::Zone(15);
    /// Client-local pin strip.
    pub const PIN_STRIP: ListId = ListId::Zone(63);
    /// Right panel.
    pub const PANEL: ListId = ListId::Zone(16);
    /// Status bar.
    pub const STATUS: ListId = ListId::Zone(17);
    /// Resize handles: split borders and the side panels' edges.
    pub const HANDLES: ListId = ListId::Zone(18);
    /// The sidebar's scrollbar thumb.
    pub const SIDEBAR_BAR: ListId = ListId::Zone(19);
    /// Palette scrim.
    pub const SCRIM: ListId = ListId::Zone(20);
    /// Palette box.
    pub const PALETTE: ListId = ListId::Zone(21);
    /// Tooltips.
    pub const TOOLTIP: ListId = ListId::Zone(22);
    /// The palette's zone number (its layer).
    pub const PALETTE_ZONE: u32 = 21;
    /// The tooltip's zone number (its layer).
    pub const TOOLTIP_ZONE: u32 = 22;
    /// A dialog's scrim.
    pub const DIALOG_SCRIM: ListId = ListId::Zone(40);
    /// A dialog.
    pub const DIALOG: ListId = ListId::Zone(41);
    /// The sidebar's context menu.
    pub const MENU: ListId = ListId::Zone(42);
    /// The dialog's zone number (its layer).
    pub const DIALOG_ZONE: u32 = 41;
    /// The context menu's zone number (its layer).
    pub const MENU_ZONE: u32 = 42;
    /// The chrome surfaces' box (help, settings, key bindings, inbox).
    pub const SURFACE: ListId = ListId::Zone(60);
    /// The toast stack.
    pub const TOASTS: ListId = ListId::Zone(61);
    /// Touch keyboard accessory row.
    pub const TOUCH_ACCESSORY: ListId = ListId::Zone(62);
    /// The surface box's zone number (its layer).
    pub const SURFACE_ZONE: u32 = 60;
    /// The toast stack's zone number (its layer).
    pub const TOASTS_ZONE: u32 = 61;
    /// The chrome surfaces' lists. Not part of [`ALL`]: they exist only while
    /// an overlay is open or a toast is showing.
    pub const SURFACES: [ListId; 2] = [SURFACE, TOASTS];
    /// The sidebar's overlays (dialogs and the row menu). Not part of [`ALL`]:
    /// they exist only while one is open.
    pub const SIDEBAR_OVERLAYS: [ListId; 3] = [DIALOG_SCRIM, DIALOG, MENU];
    /// Every chrome zone.
    pub const ALL: [ListId; 15] = [
        MASTHEAD,
        SIDEBAR,
        SIDEBAR_ROWS,
        SIDEBAR_BAR,
        TABBAR,
        CENTER,
        CENTER_TOP,
        PIN_STRIP,
        PANEL,
        STATUS,
        HANDLES,
        SCRIM,
        PALETTE,
        TOOLTIP,
        TOUCH_ACCESSORY,
    ];
}

/// The pane list id for a pane.
pub fn pane_list(id: PaneId) -> ListId {
    ListId::Pane(u64::from(id))
}

/// The first zone number of the per-pane fill lists (far above the chrome
/// zones' numbers). Zone lists sort before pane lists of the same `z`, so a
/// pane's fill is always under its grid.
const PANE_FILL_BASE: u32 = 1 << 20;

/// The list that fills a pane's whole content rect with the terminal
/// background while a smooth-scroll glide is showing (see `update_pane`).
pub fn pane_fill_list(id: PaneId) -> ListId {
    ListId::Zone(PANE_FILL_BASE + id)
}

/// What the shell knows that the app does not (for the status bar).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatusFacts {
    /// Display refresh rate.
    pub refresh_hz: f64,
    /// Present mode in use.
    pub present: String,
    /// Latency mode.
    pub latency: String,
    /// CPU frame time p50 (ms).
    pub cpu_p50_ms: f64,
    /// CPU frame time p99 (ms).
    pub cpu_p99_ms: f64,
    /// Presented frames the percentiles above were taken over (cold frames
    /// excluded). Fewer than `surfaces::monitor::MIN_COST_SAMPLES` and they
    /// are not a statistic: the readouts show a dash.
    pub cpu_samples: u32,
    /// Frames presented so far.
    pub presented: u64,
    /// Redraw callbacks skipped (no damage).
    pub skipped: u64,
    /// The renderer backend (Vulkan, Metal, Gl, BrowserWebGpu, …).
    pub backend: String,
    /// Frames that rasterised new glyphs (atlas warm-up), kept out of p50/p99.
    pub cold_frames: u64,
    /// The slowest of those (ms).
    pub cold_max_ms: f64,
    /// The last presented frame's draw calls.
    pub last_draws: u32,
    /// The last presented frame's upload bytes.
    pub last_bytes: u64,
}

/// `n` bytes as B / KB / MB.
pub fn human_bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// Work counters (tests, perf logs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewStats {
    /// Zone lists rebuilt into scratch.
    pub zones_built: u64,
    /// Zone lists whose instances changed (and will upload).
    pub zones_changed: u64,
    /// Zones skipped because their inputs hashed the same.
    pub zones_skipped: u64,
    /// Pane grid updates.
    pub pane_updates: u64,
    /// UI text cache misses (shaping calls).
    pub shaped: u64,
}

/// A hash of what the hit map depends on besides the layout: when it
/// differs from the stamp a map was painted under, the map is stale.
pub fn hit_stamp(app: &App, l: &Layout) -> u64 {
    let mut h = InputHasher::new();
    h.put(&l.stamp()).put(&app.rows.len()).put(&app.tabs.len());
    h.put(&app.touch_accessory_visible())
        .put(&app.touch_control);
    h.put(&app.palette.as_ref().map(|p| (p.items.len(), p.top)));
    h.put(&app.overlay_stamp());
    h.put(&app.surfaces.stamp());
    h.finish()
}

/// Hash the pointer state a zone shows: only the hits `owns` says are drawn
/// by this zone, so hovering elsewhere does not rebuild it.
pub(crate) fn ix_hash(h: &mut InputHasher, cx: &BuildCx<'_>, owns: impl Fn(Hit) -> bool) {
    let pick = |x: Hit| if owns(x) { x } else { Hit::None };
    h.put(&pick(cx.ix.hover))
        .put(&pick(cx.ix.pressed))
        .put(&pick(cx.ix.focus));
}

/// A text system that measures and draws nothing: widths are a fixed
/// fraction of the size. Used to paint the chrome into a throwaway hit map,
/// where only geometry matters.
struct NullText;

impl TextSystem for NullText {
    fn shape(&mut self, text: &str, style: &TextStyle, _atlas: &mut GlyphAtlas) -> ShapedText {
        ShapedText {
            advance: text.chars().count() as f32 * style.size_px * 0.55,
            ..ShapedText::default()
        }
    }

    fn metrics(&mut self, style: &TextStyle) -> LineMetrics {
        LineMetrics {
            line_height: (style.size_px * 1.25).ceil(),
            baseline: (style.size_px * 1.0).ceil(),
            cell_advance: (style.size_px * 0.6).ceil(),
        }
    }
}

struct PaneView {
    grid: TermGrid,
    renderer: GridRenderer,
    /// The content rect the fill list currently covers, while a glide shows.
    fill: Option<Rect>,
}

/// The zones, in paint order.
#[derive(Default)]
struct Zones {
    masthead: masthead::Masthead,
    sidebar: sidebar::SidebarFrame,
    rows: sidebar::SidebarRows,
    sidebar_bar: sidebar::SidebarBar,
    tabbar: tabs::TabBar,
    center: center::Center,
    center_top: center::CenterTop,
    pin_strip: pins::PinStrip,
    pane_overlay: search::PaneOverlay,
    panel: panel::Panel,
    status: statusbar::StatusBar,
    handles: handles::Handles,
    scrim: palette::Scrim,
    palette: palette::PaletteBox,
    tooltip: tooltip::Tooltip,
    tui_banner: tui_banner::TuiBanner,
    touch_accessory: accessory::TouchAccessory,
    dialog_scrim: dialog::DialogScrim,
    dialog: dialog::DialogBox,
    menu: dialog::MenuBox,
    surface: surface::SurfaceBox,
    toasts: toasts::Toasts,
}

/// Which zones a frame updates.
#[derive(Clone, Copy)]
struct Set {
    masthead: bool,
    status: bool,
    sidebar: bool,
    rest: bool,
}

impl Set {
    const ALL: Set = Set {
        masthead: true,
        status: true,
        sidebar: true,
        rest: true,
    };
}

/// Builds and maintains the scene for an [`App`].
pub struct View {
    scale: f32,
    font_logical: f32,
    panes: HashMap<PaneId, PaneView>,
    engine: Engine,
    zones: Zones,
    layers: LayerStack,
    theme: Theme,
    tokens: Tokens,
    token_epoch: u64,
    visible: Vec<PaneId>,
    /// Work counters.
    pub stats: ViewStats,
}

impl View {
    /// A view at `scale`.
    pub fn new(scale: f32, theme: &Theme) -> Self {
        Self {
            scale,
            font_logical: MONO_PX,
            panes: HashMap::new(),
            engine: Engine::new(SharedHitMap::new()),
            zones: Zones::default(),
            layers: LayerStack::new(),
            theme: theme.clone(),
            tokens: Tokens::new(scale, theme),
            token_epoch: 0,
            visible: Vec::new(),
            stats: ViewStats::default(),
        }
    }

    /// The design tokens in force.
    pub fn tokens(&self) -> &Tokens {
        &self.tokens
    }

    /// Collapse every animation to its end state (the user asked for less
    /// motion). Rebuilds the next frame.
    pub fn set_reduced_motion(&mut self, reduced: bool) {
        if self.tokens.reduced_motion != reduced {
            self.tokens.reduced_motion = reduced;
            self.token_epoch += 1;
        }
    }

    /// Record the spoken name of every control while painting (a screen
    /// reader is connected). Rebuilds every zone on the next frame.
    pub fn set_a11y_names(&mut self, on: bool) {
        self.engine.set_names(on);
    }

    /// Build a memo hit anyway and assert it matches (tests).
    pub fn set_verify_memo(&mut self, on: bool) {
        self.engine.verify = on;
    }

    /// Record every zone's text runs (goldens).
    pub fn set_trace(&mut self, on: bool) {
        self.engine.set_trace(on);
    }

    /// The text runs of the last build of `list` (when tracing).
    pub fn trace(&self, list: ListId) -> &[crate::ui::painter::TextRun] {
        self.engine.trace(list)
    }

    /// Enable paint-input capture for the next successful frame.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_recording_capture(&mut self, on: bool) {
        self.engine.set_trace(on);
    }

    /// A bounded text projection of the pane snapshots and paint inputs used
    /// to build the current scene. Called only after a successful present.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn recording_frame(
        &self,
        app: &App,
        scene: &Scene,
        width: usize,
        height: usize,
    ) -> String {
        let mut canvas = vec![vec![" ".to_string(); width]; height];
        let layout = app.layout();
        for geom in layout.panes.iter().chain(&layout.pin_panes) {
            let Some(pane) = app.panes.get(&geom.id) else {
                continue;
            };
            let (cell_w, cell_h) = pane.drawn_cell.get().unwrap_or(app.cell);
            let (cell_w, cell_h) = (cell_w.max(1.0), cell_h.max(1.0));
            let glide = (pane.scroll_frac * cell_h).round();
            if let Some(view) = self.panes.get(&geom.id) {
                let clip = scene
                    .list(pane_list(geom.id))
                    .and_then(|list| list.clip)
                    .unwrap_or(geom.content);
                // The pane's origin is where the grid renderer was told to draw
                // it (`update_pane`): the content origin plus the scroll glide.
                // The list's `translate` carries that origin too, so adding it
                // on top of the content origin (as this once did) counted the
                // pane's offset twice: a pane further right than it is wide
                // lost every glyph to its own clip.
                let (origin_x, origin_y) = (geom.content.x, geom.content.y + glide);
                // Project in output-cell space: the pane's origin cell, then
                // each glyph at its grid index from it. A fitted pane draws
                // smaller cells than the cast's, so mapping each glyph's
                // drawn position onto output cells would make neighbours
                // collide; this keeps the leading text contiguous and clips
                // the rest to the pane. An unfitted pane (drawn cell ==
                // output cell) lands on the cells it covers on screen.
                let (out_w, out_h) = (app.cell.0.max(1.0), app.cell.1.max(1.0));
                let Some((col0, _)) = recording_glyph_span(origin_x, out_w, 1, width) else {
                    continue;
                };
                // The first output row wholly below the pane's origin: a pane
                // header's band is shorter than an output row, so flooring put
                // the pane's first row in the header's row, and the chrome
                // painted after it overwrote that text.
                let row0 = (origin_y / out_h).ceil().max(0.0) as usize;
                let clip_cols = ((clip.x + clip.w) / out_w).floor().max(0.0) as usize;
                let clip_rows = ((clip.y + clip.h) / out_h).floor().max(0.0) as usize;
                for (dy, cells) in view.grid.recording_rows().into_iter().enumerate() {
                    let y_px = origin_y + dy as f32 * cell_h;
                    if y_px >= clip.y + clip.h {
                        break;
                    }
                    if y_px < clip.y || y_px + cell_h > clip.y + clip.h {
                        continue;
                    }
                    let row_index = row0 + dy;
                    if row_index >= clip_rows {
                        break;
                    }
                    let Some(row) = canvas.get_mut(row_index) else {
                        continue;
                    };
                    let mut source_x = 0usize;
                    for glyph in cells {
                        if glyph.is_empty() {
                            // A wide glyph already occupies its continuation
                            // cell in terminal playback.
                            continue;
                        }
                        let glyph_width =
                            unicode_width::UnicodeWidthStr::width(glyph.as_str()).max(1);
                        let x_px = origin_x + source_x as f32 * cell_w;
                        let right_px = x_px + glyph_width as f32 * cell_w;
                        let col = col0 + source_x;
                        source_x += glyph_width;
                        if x_px >= clip.x + clip.w {
                            break;
                        }
                        if x_px < clip.x || right_px > clip.x + clip.w {
                            continue;
                        }
                        let end_col = col + glyph_width;
                        if end_col > clip_cols {
                            // Past the pane's right edge in output cells.
                            break;
                        }
                        if end_col > row.len() || end_col <= col {
                            continue;
                        }
                        clear_recording_span(row, col, end_col);
                        row[col] = glyph;
                        for slot in row.iter_mut().skip(col + 1).take(end_col - col - 1) {
                            *slot = String::new();
                        }
                    }
                }
            }
        }

        // The retained scene's text runs are the strings actually painted by
        // chrome and overlays. Apply each list's current clip and stacking
        // order so hidden text beneath a modal does not leak into the cast.
        let mut painted = self.engine.traces().collect::<Vec<_>>();
        painted.sort_by_key(|(id, _)| scene.list(*id).map_or(i32::MIN, |list| list.z));
        let cell_w = app.cell.0.max(1.0);
        let cell_h = app.cell.1.max(1.0);
        for (id, runs) in painted {
            let Some(list) = scene.list(id) else { continue };
            if list.opacity <= 0.0 {
                continue;
            }
            let overlay_box = match id {
                ListId::Zone(ids::SURFACE_ZONE) => app.surface_geom().map(|g| g.panel),
                ListId::Zone(ids::PALETTE_ZONE) => app.palette_geom().map(|g| g.panel),
                ListId::Zone(ids::DIALOG_ZONE) => app
                    .dialog
                    .as_ref()
                    .map(|d| d.geom(layout.window, app.scale).panel),
                ListId::Zone(ids::MENU_ZONE) => app
                    .menu
                    .as_ref()
                    .map(|m| m.geom(layout.window, app.scale).panel),
                _ => None,
            };
            if let Some(rect) = overlay_box {
                let rect = rect.translated(list.translate[0], list.translate[1]);
                let rect = list.clip.map_or(rect, |clip| intersect(rect, clip));
                clear_recording_rect(&mut canvas, rect, cell_w, cell_h);
            }
            for run in runs {
                let x_px = run.x + list.translate[0];
                let y_px = run.y + (run.band_h / 2.0) + list.translate[1];
                let row = (y_px / cell_h).floor().max(0.0) as usize;
                // TextRun::text is the fitted string actually shaped by the
                // painter; applying terminal-cell metrics here would fit it a
                // second time using a different font.
                let text = run.text.clone();
                let (col, text) = if let Some(clip) = list.clip {
                    if y_px < clip.y
                        || x_px >= clip.x + clip.w
                        || y_px >= clip.y + clip.h
                    {
                        continue;
                    }
                    let Some(projected) = clip_recording_run(&text, x_px, clip, cell_w) else {
                        continue;
                    };
                    projected
                } else {
                    ((x_px / cell_w).floor().max(0.0) as usize, text)
                };
                put_recording_text(&mut canvas, row, col, &text);
            }
        }
        canvas
            .into_iter()
            .map(|line| line.into_iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    /// The hit map the zones were painted into.
    pub fn hit_map(&self) -> SharedHitMap {
        self.engine.hits.clone()
    }

    /// The chrome painted into a throwaway map (no glyphs, no panes): what
    /// the pointer would hit if the view had drawn `app` now.
    pub fn dry_hit_map(app: &App) -> HitMap {
        let mut view = View::new(app.scale, &app.theme);
        let (mut text, mut atlas, mut scene) = (NullText, GlyphAtlas::default(), Scene::new());
        let l = app.layout();
        view.run_set(
            app,
            &l,
            &StatusFacts::default(),
            Set::ALL,
            &mut text,
            &mut atlas,
            &mut scene,
        );
        view.finish(app, &l);
        view.engine.hits.lock().clone()
    }

    fn mono_px(&self) -> f32 {
        (self.font_logical * self.scale).round()
    }

    fn rebuild_tokens(&mut self) {
        let reduced = self.tokens.reduced_motion;
        let density = self.tokens.density;
        self.tokens = Tokens {
            reduced_motion: reduced,
            density,
            ..Tokens::new(self.scale, &self.theme)
        };
        self.token_epoch += 1;
    }

    /// Change the scale factor (fonts re-size; a full rebuild follows).
    pub fn set_scale(&mut self, text: &mut dyn TextSystem, scale: f32) {
        self.scale = scale;
        self.rebuild_tokens();
        let px = self.mono_px();
        for pv in self.panes.values_mut() {
            pv.renderer.set_font_size(text, px);
        }
    }

    /// Change the terminal font size (logical px); panes re-fit on the next
    /// frame (observers with fit-to-pane recompute their own size).
    pub fn set_font_px(&mut self, text: &mut dyn TextSystem, logical: f32) {
        self.font_logical = logical;
        let px = self.mono_px();
        for pv in self.panes.values_mut() {
            pv.renderer.set_font_size(text, px);
        }
    }

    fn cell_at(&mut self, text: &mut dyn TextSystem, px: f32) -> (f32, f32) {
        let m = self
            .engine
            .cache
            .metrics(text, &TextStyle::new(thegn_gfx::FontFamily::TerminalMono, px));
        (
            m.cell_advance.round().max(1.0),
            m.line_height.round().max(1.0),
        )
    }

    /// The largest font size (physical px, ≤ `base`, ≥ [`FIT_FLOOR_PX`])
    /// whose `cols` columns fit the width of `area`. **Width only**: an
    /// observer's PTY has a fixed row count, and shrinking until every row fits
    /// made a tall grid unreadable (100x30 became 39%); rows that do not fit
    /// the height are clipped, as is everything when even the floor does not fit.
    fn fit_px(
        &mut self,
        text: &mut dyn TextSystem,
        base: f32,
        _rows: f32,
        cols: f32,
        area: Rect,
    ) -> f32 {
        if self.cell_at(text, base).0 * cols <= area.w {
            return base;
        }
        let (cw, _) = self.cell_at(text, base);
        let mut px = (base * area.w / (cols * cw))
            .floor()
            .clamp(FIT_FLOOR_PX, base);
        while px > FIT_FLOOR_PX && self.cell_at(text, px).0 * cols > area.w {
            px -= 1.0;
        }
        px
    }

    /// The terminal cell size, physical px (what `App::fit` needs).
    pub fn cell_size(&mut self, text: &mut dyn TextSystem) -> (f32, f32) {
        let px = self.mono_px();
        self.cell_at(text, px)
    }

    /// A pane's current font size (physical px), once drawn.
    pub fn pane_font_px(&self, id: PaneId) -> Option<f32> {
        self.panes.get(&id).map(|pv| pv.renderer.font_size())
    }

    /// Follow the app's hit map: the view writes into the one the app reads.
    fn link(&mut self, app: &App) {
        let theirs = app.hit_map();
        if self.engine.hits != theirs {
            self.engine.hits = theirs;
        }
    }

    fn interaction(app: &App) -> Interaction {
        let focus = if app.palette.is_some() {
            Hit::None
        } else if let Some(crate::surfaces::Overlay::SetupWizard(state)) = app.overlay() {
            Hit::Surface(crate::surfaces::SurfaceHit::Action(state.focused_action()))
        } else if app.overlay().is_some() {
            Hit::None
        } else if let Some(h) = app.overlay_focus() {
            h
        } else {
            match app.focus {
                Focus::Sidebar => app
                    .selected
                    .as_ref()
                    .and_then(|k| app.rows.iter().position(|r| &r.key == k))
                    .map_or(Hit::None, Hit::SidebarRow),
                Focus::Center => app.input_target_id().map_or(Hit::None, Hit::Pane),
                Focus::Panel => app.panel_focus_hit().map_or(Hit::Panel, Hit::Surface),
            }
        };
        Interaction {
            hover: app.hover,
            pressed: app.pressed,
            focus,
        }
    }

    /// Update the chosen zones.
    #[allow(clippy::too_many_arguments)]
    fn run_set(
        &mut self,
        app: &App,
        l: &Layout,
        facts: &StatusFacts,
        set: Set,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        scene: &mut Scene,
    ) {
        let drawn: HashMap<PaneId, PaneDrawn> = self
            .panes
            .iter()
            .map(|(id, pv)| {
                (
                    *id,
                    PaneDrawn {
                        px: pv.renderer.font_size(),
                        cell: pv.renderer.cell_size(),
                    },
                )
            })
            .collect();
        let ix = Self::interaction(app);
        let base_px = self.mono_px();
        self.engine.begin(text, atlas, self.token_epoch);
        let tooltip = app.tooltip().and_then(|h| {
            let map = self.engine.hits.lock();
            map.iter()
                .find(|(_, r, _)| r.hit == h)
                .map(|(_, _, rect)| (h, rect))
        });
        let cx = BuildCx {
            app,
            layout: l,
            facts,
            tokens: &self.tokens,
            ix: &ix,
            panes: &drawn,
            base_px,
            tooltip,
        };
        let (e, z) = (&mut self.engine, &mut self.zones);
        if set.masthead {
            e.run(&mut z.masthead, &cx, text, atlas, scene);
        }
        if set.sidebar {
            e.run(&mut z.sidebar, &cx, text, atlas, scene);
            e.run(&mut z.rows, &cx, text, atlas, scene);
            e.run(&mut z.sidebar_bar, &cx, text, atlas, scene);
        }
        if set.rest {
            e.run(&mut z.tabbar, &cx, text, atlas, scene);
            e.run(&mut z.center, &cx, text, atlas, scene);
            e.run(&mut z.center_top, &cx, text, atlas, scene);
            e.run(&mut z.pin_strip, &cx, text, atlas, scene);
            e.run(&mut z.pane_overlay, &cx, text, atlas, scene);
            e.run(&mut z.panel, &cx, text, atlas, scene);
        }
        if set.status {
            e.run(&mut z.status, &cx, text, atlas, scene);
        }
        if set.rest {
            e.run(&mut z.handles, &cx, text, atlas, scene);
            e.run(&mut z.scrim, &cx, text, atlas, scene);
            e.run(&mut z.palette, &cx, text, atlas, scene);
            // A surface first, then a dialog asked from inside it (discard,
            // cancel a run, push): same z, so the later zone is the upper one.
            e.run(&mut z.surface, &cx, text, atlas, scene);
            e.run(&mut z.dialog_scrim, &cx, text, atlas, scene);
            e.run(&mut z.dialog, &cx, text, atlas, scene);
            e.run(&mut z.menu, &cx, text, atlas, scene);
            e.run(&mut z.toasts, &cx, text, atlas, scene);
            e.run(&mut z.tooltip, &cx, text, atlas, scene);
            e.run(&mut z.tui_banner, &cx, text, atlas, scene);
            e.run(&mut z.touch_accessory, &cx, text, atlas, scene);
        }
    }

    /// After zones: install the capturing layer, stamp the map, publish stats.
    fn finish(&mut self, app: &App, l: &Layout) {
        self.layers = LayerStack::new();
        if app.palette.is_some() {
            self.layers.push(Layer {
                zone: ids::PALETTE_ZONE,
                kind: LayerKind::Modal,
                z: z::MODAL,
            });
        }
        if app.overlay().is_some() {
            self.layers.push(Layer {
                zone: ids::SURFACE_ZONE,
                kind: LayerKind::Modal,
                z: z::MODAL,
            });
        }
        if !app.surfaces.toasts.is_empty() {
            self.layers.push(Layer {
                zone: ids::TOASTS_ZONE,
                kind: LayerKind::Toast,
                z: z::TOAST,
            });
        }
        if app.dialog.is_some() {
            self.layers.push(Layer {
                zone: ids::DIALOG_ZONE,
                kind: LayerKind::Modal,
                z: z::DIALOG,
            });
        }
        if app.menu.is_some() {
            self.layers.push(Layer {
                zone: ids::MENU_ZONE,
                kind: LayerKind::Menu,
                z: z::MENU,
            });
        }
        if app.tooltip().is_some() {
            self.layers.push(Layer {
                zone: ids::TOOLTIP_ZONE,
                kind: LayerKind::Tooltip,
                z: z::TOOLTIP,
            });
        }
        {
            let mut map = self.engine.hits.lock();
            self.layers.apply(&mut map);
            map.set_stamp(hit_stamp(app, l));
        }
        self.engine.fill_stats(&mut self.stats);
    }

    /// The `Full` plan: every zone (rebuilt only where its inputs changed)
    /// and every visible pane.
    pub fn full(
        &mut self,
        app: &App,
        facts: &StatusFacts,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        scene: &mut Scene,
    ) {
        self.link(app);
        let l = app.layout();
        if app.theme != self.theme {
            self.theme = app.theme.clone();
            self.rebuild_tokens();
            for pv in self.panes.values_mut() {
                pv.grid.set_theme(&self.theme);
                pv.renderer.invalidate();
            }
        }
        // Panes first (their fitted font sizes feed the chrome): drop lists
        // for panes no longer shown (they rebuild whole when shown again), and
        // views for panes that are gone.
        let now: Vec<PaneId> = l.panes.iter().chain(&l.pin_panes).map(|p| p.id).collect();
        for id in std::mem::take(&mut self.visible) {
            if !now.contains(&id) {
                scene.remove(pane_list(id));
                scene.remove(pane_fill_list(id));
                if let Some(pv) = self.panes.get_mut(&id) {
                    pv.renderer.invalidate();
                    pv.fill = None;
                }
            }
        }
        self.panes.retain(|id, _| app.panes.contains_key(id));
        for g in l.panes.iter().chain(&l.pin_panes) {
            self.update_pane(app, g, text, atlas, scene);
        }
        self.visible = now;
        self.run_set(app, &l, facts, Set::ALL, text, atlas, scene);
        self.finish(app, &l);
    }

    /// The `Incremental` plan: only the named panes and zones.
    #[allow(clippy::too_many_arguments)]
    pub fn incremental(
        &mut self,
        app: &App,
        facts: &StatusFacts,
        panes: &[PaneId],
        bars: bool,
        statusbar: bool,
        sidebar: bool,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        scene: &mut Scene,
    ) {
        self.link(app);
        let l = app.layout();
        for id in panes {
            if let Some(g) = l.panes.iter().chain(&l.pin_panes).find(|p| p.id == *id) {
                self.update_pane(app, g, text, atlas, scene);
            }
        }
        let set = Set {
            masthead: bars,
            status: bars || statusbar,
            sidebar,
            rest: false,
        };
        if set.masthead || set.status || set.sidebar {
            self.run_set(app, &l, facts, set, text, atlas, scene);
        }
        self.finish(app, &l);
    }

    fn update_pane(
        &mut self,
        app: &App,
        g: &PaneGeom,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        scene: &mut Scene,
    ) {
        let Some(pane) = app.panes.get(&g.id) else {
            return;
        };
        let base = self.mono_px();
        let theme = &self.theme;
        let pv = self.panes.entry(g.id).or_insert_with(|| PaneView {
            grid: TermGrid::new(theme),
            renderer: GridRenderer::new(text, base, theme.cursor),
            fill: None,
        });
        pv.grid.sync(&pane.term);
        let (rows, cols) = (pv.grid.rows_f(), pv.grid.cols_f());
        // Observers with fit-to-pane shrink the font until the PTY grid fits;
        // the glyph cache is keyed by size, so toggling back is free.
        let px = if !pane.interactive && pane.fit_grid {
            self.fit_px(text, base, rows, cols, g.content)
        } else {
            base
        };
        let roles = self.tokens.roles.clone();
        let term_bg = self.theme.term_bg;
        let Some(pv) = self.panes.get_mut(&g.id) else {
            return;
        };
        pv.renderer.set_font_size(text, px);
        // A hollow cursor outside the focused pane; a steady one there unless
        // the blink phase says otherwise.
        let focused = app.window_focused
            && app.focus == Focus::Center
            && app.input_target_id() == Some(g.id);
        pv.renderer.set_focused(focused);
        pv.grid.set_blink_on(app.blink_on || !focused);
        let hovered: &[thegn_gfx::CellRange] = match &pane.hover_link {
            Some(l) => &l.cells,
            None => &[],
        };
        pv.grid.set_hover(hovered);
        let hint = pv.grid.scroll_hint();
        if hint != 0 {
            pv.renderer.scroll(hint);
        }
        let (cw, ch) = pv.renderer.cell_size();
        pane.drawn_cell.set((cw, ch));
        // The sub-row remainder of a smooth scroll moves the whole list.
        let glide = (pane.scroll_frac * ch).round();
        pv.renderer.set_origin(g.content.x, g.content.y + glide);
        // The grid moves by `glide` inside a clip that is the grid's own rect, so
        // a strip of the pane at one edge has nothing drawn over it: the row
        // that is scrolling in has not been fetched. Fill the pane's whole
        // content rect behind the grid while a glide shows, and only then (one
        // quad, uploaded when the rect changes, never while the grid scrolls).
        let want_fill = (glide != 0.0).then_some(g.content);
        if pv.fill != want_fill {
            pv.fill = want_fill;
            match want_fill {
                Some(rect) => {
                    let fill = scene.list_mut(pane_fill_list(g.id));
                    fill.clear();
                    fill.z = z::PANE;
                    fill.push_quad(thegn_gfx::QuadInstance::solid(rect, term_bg));
                }
                None => {
                    scene.remove(pane_fill_list(g.id));
                }
            }
        }
        highlights(pv, app, pane, g.id, &roles);
        let list = scene.list_mut(pane_list(g.id));
        list.z = z::PANE;
        pv.renderer
            .update(&pv.grid, pv.grid.damage(), text, atlas, list);
        let grid = Rect::new(
            g.content.x,
            g.content.y + glide,
            cw * pv.grid.cols_f(),
            ch * pv.grid.rows_f(),
        );
        list.clip = Some(intersect(grid, g.content));
        self.stats.pane_updates += 1;
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn put_recording_text(canvas: &mut [Vec<String>], y: usize, x: usize, text: &str) {
    let Some(row) = canvas.get_mut(y) else { return };
    let mut col = x;
    let mut last_base: Option<usize> = None;
    for ch in text.chars() {
        if ch.is_control() {
            if col < row.len() {
                row[col] = " ".into();
            }
            col = col.saturating_add(1);
            last_base = None;
            continue;
        }
        let cells = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if cells == 0 {
            if let Some(base) = last_base.filter(|base| *base < row.len()) {
                row[base].push(ch);
            }
            continue;
        }
        if col >= row.len() || col.saturating_add(cells) > row.len() {
            break;
        }
        clear_recording_span(row, col, col + cells);
        row[col] = ch.to_string();
        last_base = Some(col);
        for slot in row.iter_mut().skip(col + 1).take(cells - 1) {
            *slot = String::new();
        }
        col += cells;
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn clear_recording_span(row: &mut [String], start: usize, end: usize) {
    let start = start.min(row.len());
    let end = end.min(row.len());
    if start >= end {
        return;
    }
    // Remove a previous glyph if this cell is its continuation.
    if start > 0 && row[start].is_empty() {
        let mut base = start - 1;
        while base > 0 && row[base].is_empty() {
            base -= 1;
        }
        row[base] = " ".into();
    }
    let mut end = end;
    while end < row.len() && row[end].is_empty() {
        end += 1;
    }
    for cell in row.iter_mut().take(end).skip(start) {
        *cell = " ".into();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn clear_recording_rect(canvas: &mut [Vec<String>], rect: Rect, cell_w: f32, cell_h: f32) {
    if rect.is_empty() {
        return;
    }
    let left = (rect.x / cell_w).floor().max(0.0) as usize;
    let top = (rect.y / cell_h).floor().max(0.0) as usize;
    let right = ((rect.x + rect.w) / cell_w).ceil().max(0.0) as usize;
    let bottom = ((rect.y + rect.h) / cell_h).ceil().max(0.0) as usize;
    for row in canvas.iter_mut().skip(top).take(bottom.saturating_sub(top)) {
        clear_recording_span(row, left, right);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn clip_recording_run(
    text: &str,
    x: f32,
    clip: Rect,
    cell_w: f32,
) -> Option<(usize, String)> {
    let mut px = x;
    let mut start = None;
    let mut out = String::new();
    for ch in text.chars() {
        let width = cell_w
            * unicode_width::UnicodeWidthChar::width(ch)
                .unwrap_or(1)
                .max(1) as f32;
        if px >= clip.x + clip.w {
            break;
        }
        if px >= clip.x && px + width <= clip.x + clip.w {
            start.get_or_insert_with(|| (px / cell_w).floor().max(0.0) as usize);
            out.push(ch);
        }
        px += width;
    }
    start.map(|col| (col, out))
}

#[cfg(not(target_arch = "wasm32"))]
fn recording_glyph_span(
    x_px: f32,
    output_cell_w: f32,
    glyph_width: usize,
    row_width: usize,
) -> Option<(usize, usize)> {
    let col = (x_px / output_cell_w).floor().max(0.0) as usize;
    let end = col.checked_add(glyph_width)?;
    (end <= row_width).then_some((col, end))
}

/// Paint the pane's selection and search matches as highlight layers. The
/// emulator holds both in absolute lines; they are mapped through the view the
/// snapshot shows, so they stay on their text while it scrolls.
fn highlights(
    pv: &mut PaneView,
    app: &App,
    pane: &crate::app::Pane,
    id: PaneId,
    roles: &crate::ui::tokens::Roles,
) {
    use crate::app::selection::{match_cells, selection_cells};
    use thegn_gfx::{GridSource, HighlightKind, HighlightStyle};
    let (rows, cols) = (pv.grid.rows(), pv.grid.cols());
    let offset = pv.grid.view().snap.display_offset;
    let sel = pane.sel.active.then(|| pv.grid.view().selection).flatten();
    match sel {
        Some(r) => {
            let style = HighlightStyle {
                bg: roles.selection,
                fg: None,
            };
            pv.renderer.set_highlights(
                HighlightKind::Selection,
                &selection_cells(&r, rows, cols, offset),
                Some(style),
            );
        }
        None => pv
            .renderer
            .set_highlights(HighlightKind::Selection, &[], None),
    }
    let Some(s) = app.search().filter(|s| s.pane == id) else {
        pv.renderer.set_highlights(HighlightKind::Search, &[], None);
        pv.renderer
            .set_highlights(HighlightKind::SearchCurrent, &[], None);
        return;
    };
    let all: Vec<_> = pv
        .grid
        .view()
        .matches
        .iter()
        .flat_map(|m| match_cells(m, rows, cols, offset))
        .collect();
    let others = HighlightStyle {
        bg: crate::theme::alpha(roles.warn.fill, tokens::opacity::OUTLINE),
        fg: None,
    };
    pv.renderer
        .set_highlights(HighlightKind::Search, &all, Some(others));
    let current: Vec<_> = s
        .current
        .iter()
        .flat_map(|m| match_cells(m, rows, cols, offset))
        .collect();
    let now = HighlightStyle {
        bg: roles.accent,
        fg: Some(roles.on_accent),
    };
    pv.renderer
        .set_highlights(HighlightKind::SearchCurrent, &current, Some(now));
}

#[cfg(test)]
mod tests;
