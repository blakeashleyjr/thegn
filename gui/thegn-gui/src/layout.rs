//! Pixel layout: a pure function of (window size, scale, panel widths, the
//! active tab's `CenterTree`). Everything is in **physical** pixels; sizes
//! below are logical and multiplied by the scale factor, then snapped to
//! whole pixels so hairlines stay crisp at any scale.
//!
//! The pane split itself is `thegn_ui_core::center::CenterTree::layout`, run
//! with one unit = one physical pixel. Split borders (for dragging) come from
//! a walk that mirrors its integer apportionment; a test pins that every
//! border sits exactly on the boundary between the panes it separates.

use thegn_gfx::Rect;
use thegn_ui_core::center::{Branch, CenterTree, Dir};
use thegn_ui_core::{PaneId, Rect as CellRect};

use crate::model::{RowKind, SidebarRow};
use crate::ui::hash::InputHasher;
use crate::ui::tokens::{size, space};

/// The pane header's mode chip width (logical px).
pub const MODE_CHIP_W: f32 = size::MODE_CHIP_W;
/// The masthead's palette chip width.
pub const MAST_PALETTE_W: f32 = size::MAST_PALETTE_W;
/// A masthead toggle button.
pub const MAST_BUTTON_W: f32 = size::MAST_BUTTON_W;

/// Masthead height (logical px).
pub const MASTHEAD_H: f32 = size::MASTHEAD_H;
/// Tab bar height.
pub const TABBAR_H: f32 = size::TABBAR_H;
/// Status bar height.
pub const STATUS_H: f32 = size::STATUS_H;
/// Pane header strip.
pub const PANE_HEADER_H: f32 = size::PANE_HEADER_H;
/// Inset between a pane's edge and its terminal grid.
pub const PANE_PAD: f32 = size::PANE_PAD;
/// Width of a split border's drag target.
pub const SPLIT_HIT: f32 = size::SPLIT_HIT;
/// Width of a side panel's resize edge.
pub const EDGE_HIT: f32 = size::EDGE_HIT;
/// Tab width bounds and the "+" button.
pub const TAB_MIN: f32 = size::TAB_MIN;
/// Widest tab.
pub const TAB_MAX: f32 = size::TAB_MAX;
/// The new-tab button.
pub const NEW_TAB_W: f32 = size::NEW_TAB_W;
/// Sidebar width bounds and default.
pub const SIDEBAR_MIN: f32 = size::SIDEBAR_MIN;
/// Widest sidebar.
pub const SIDEBAR_MAX: f32 = size::SIDEBAR_MAX;
/// Default sidebar width.
pub const SIDEBAR_DEFAULT: f32 = size::SIDEBAR_DEFAULT;
/// Right panel bounds and default.
pub const PANEL_MIN: f32 = size::PANEL_MIN;
/// Widest right panel.
pub const PANEL_MAX: f32 = size::PANEL_MAX;
/// Default right panel width.
pub const PANEL_DEFAULT: f32 = size::PANEL_DEFAULT;
/// The center keeps at least this much width.
pub const CENTER_MIN: f32 = size::CENTER_MIN;
/// Sidebar header (title row) height.
pub const SIDEBAR_HEADER_H: f32 = size::SECTION_HEADER_H;
/// Command palette width bound, input row and item row heights.
pub const PALETTE_W: f32 = size::PALETTE_W;
/// Palette input row.
pub const PALETTE_INPUT_H: f32 = size::PALETTE_INPUT_H;
/// Palette item row.
pub const PALETTE_ITEM_H: f32 = size::PALETTE_ITEM_H;
/// Most palette rows shown at once.
pub const PALETTE_VISIBLE: usize = 12;

/// The least width (logical px) the pane header keeps for its status text
/// (and "scrolled" badge) before that is the next thing to go.
pub const HEADER_STATUS_MIN_W: f32 = 96.0;
/// A mode chip narrower than this is not drawn at all (it could not hold even
/// a clipped label).
pub const MODE_CHIP_MIN_W: f32 = 28.0;

/// Whether `(x, y)` is inside `r` (half-open).
pub fn contains(r: &Rect, x: f32, y: f32) -> bool {
    x >= r.x && y >= r.y && x < r.x + r.w && y < r.y + r.h
}

/// `r` shrunk by `l, t, rgt, b`.
pub fn inset(r: Rect, l: f32, t: f32, rgt: f32, b: f32) -> Rect {
    Rect::new(
        r.x + l,
        r.y + t,
        (r.w - l - rgt).max(0.0),
        (r.h - t - b).max(0.0),
    )
}

/// The intersection of two rects (empty when disjoint).
pub fn intersect(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let r = (a.x + a.w).min(b.x + b.w);
    let bt = (a.y + a.h).min(b.y + b.h);
    Rect::new(x, y, (r - x).max(0.0), (bt - y).max(0.0))
}

/// Window edges covered by the platform (status and navigation bars, a display
/// cutout, the soft keyboard), physical px. Zero on the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Insets {
    /// Left edge.
    pub left: f32,
    /// Top edge.
    pub top: f32,
    /// Right edge.
    pub right: f32,
    /// Bottom edge.
    pub bottom: f32,
}

/// The part of a window of `size` that `insets` leave uncovered. Whole-pixel
/// edges, at least 1x1, and inside the window even when the insets claim more
/// than there is.
pub fn safe_area(size: (f32, f32), insets: Insets) -> Rect {
    let axis = |len: f32, before: f32, after: f32| {
        let len = len.max(1.0);
        let start = before.max(0.0).ceil().min((len - 1.0).floor());
        (start, (len - start - after.max(0.0).ceil()).max(1.0))
    };
    let (x, w) = axis(size.0, insets.left, insets.right);
    let (y, h) = axis(size.1, insets.top, insets.bottom);
    Rect::new(x, y, w, h)
}

/// What the layout depends on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutInput {
    /// Window size, physical px.
    pub size: (f32, f32),
    /// Scale factor.
    pub scale: f32,
    /// Sidebar width (logical) when visible.
    pub sidebar: Option<f32>,
    /// Right panel width (logical) when visible.
    pub panel: Option<f32>,
    /// Open tabs.
    pub tabs: usize,
    /// A band (logical px) kept free above the status bar for a control row
    /// (the touch keys): the columns are laid out above it, never under it.
    pub bottom_band: f32,
    /// Window edges covered by the platform: every zone stays clear of them.
    pub insets: Insets,
    /// Chrome left out to free terminal rows (see [`shed_chrome`]).
    pub shed: ChromeShed,
}

/// Fewer terminal rows than this and a touch device's single zone gives up
/// chrome (see [`shed_chrome`]).
pub const SHED_BELOW_ROWS: f32 = 12.0;
/// Hidden chrome returns only when this many rows still fit beside it. The
/// gap above [`SHED_BELOW_ROWS`] keeps a window at the edge from flickering.
pub const UNSHED_AT_ROWS: f32 = 13.0;

/// Chrome a short touch window leaves out. The default hides nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ChromeShed {
    /// The status bar.
    pub status: bool,
    /// The pane header (only ever for a pane alone in its zone).
    pub pane_header: bool,
    /// The tab bar.
    pub tabbar: bool,
    /// The masthead.
    pub masthead: bool,
}

impl ChromeShed {
    /// Everything hidden in either.
    fn union(self, other: Self) -> Self {
        Self {
            status: self.status || other.status,
            pane_header: self.pane_header || other.pane_header,
            tabbar: self.tabbar || other.tabbar,
            masthead: self.masthead || other.masthead,
        }
    }

    /// Whether everything hidden here is hidden in `other` too.
    #[must_use]
    pub fn within(self, other: Self) -> bool {
        (!self.status || other.status)
            && (!self.pane_header || other.pane_header)
            && (!self.tabbar || other.tabbar)
            && (!self.masthead || other.masthead)
    }
}

/// What [`shed_chrome`] needs beside the layout's own input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShedRequest {
    /// A terminal row's height, physical px.
    pub row: f32,
    /// What is hidden now.
    pub current: ChromeShed,
    /// The pane header may go: one pane is on screen, and nothing the user
    /// needs is only in its header.
    pub pane_header: bool,
    /// The masthead may go: the key row is there to open the palette.
    pub masthead: bool,
    /// The pin strip's share of the center, while it is shown.
    pub pin_strip: Option<f32>,
}

/// The chrome to hide so that [`SHED_BELOW_ROWS`] terminal rows fit in the
/// center zone, or all that may go when even that is not enough. The order is
/// status bar, pane header, tab bar, masthead. Nothing goes while a side zone
/// shares the window. [`LayoutInput::shed`] is ignored.
///
/// Pure, and settled: feeding the answer back as [`ShedRequest::current`]
/// gives the same answer. For a given `current`, a larger window never hides
/// more.
#[must_use]
pub fn shed_chrome(input: &LayoutInput, req: &ShedRequest) -> ChromeShed {
    let one_zone = is_narrow(input) || (input.sidebar.is_none() && input.panel.is_none());
    let mut shed = ChromeShed::default();
    if !one_zone {
        return shed;
    }
    let s = input.scale.max(0.25);
    let window_h = safe_area(input.size, input.insets).h;
    let enough = |shed: ChromeShed| {
        let b = bands(&LayoutInput { shed, ..*input }, window_h, s);
        let center = (b.body - b.tabbar).max(0.0);
        let pane = center - req.pin_strip.map_or(0.0, |r| pin_strip_h(center, r, s));
        let header = pane_header_h(shed, s);
        let content = pane - header - snap(space::XXS * s) - snap(PANE_PAD * s);
        // Showing something that is hidden now takes the larger margin.
        let rows = if req.current.within(shed) {
            SHED_BELOW_ROWS
        } else {
            UNSHED_AT_ROWS
        };
        content >= rows * req.row.max(1.0)
    };
    let steps = [
        (
            true,
            ChromeShed {
                status: true,
                ..shed
            },
        ),
        (
            req.pane_header,
            ChromeShed {
                pane_header: true,
                ..shed
            },
        ),
        (
            true,
            ChromeShed {
                tabbar: true,
                ..shed
            },
        ),
        (
            req.masthead,
            ChromeShed {
                masthead: true,
                ..shed
            },
        ),
    ];
    for (_, part) in steps.into_iter().filter(|(may, _)| *may) {
        if enough(shed) {
            break;
        }
        shed = shed.union(part);
    }
    shed
}

/// The heights (physical px) of the window's horizontal bands.
struct Bands {
    masthead: f32,
    status: f32,
    /// [`LayoutInput::bottom_band`].
    bottom: f32,
    /// What the columns get.
    body: f32,
    /// The tab bar, at the top of the center's column.
    tabbar: f32,
}

fn bands(input: &LayoutInput, h: f32, s: f32) -> Bands {
    let unless = |hidden: bool, logical: f32| if hidden { 0.0 } else { snap(logical * s) };
    let masthead = unless(input.shed.masthead, MASTHEAD_H).min(h);
    let status = unless(input.shed.status, STATUS_H).min((h - masthead).max(0.0));
    let bottom = snap(input.bottom_band.max(0.0) * s).min((h - masthead - status).max(0.0));
    let body = (h - masthead - status - bottom).max(0.0);
    let tabbar = unless(input.shed.tabbar, TABBAR_H).min(body);
    Bands {
        masthead,
        status,
        bottom,
        body,
        tabbar,
    }
}

/// The pin strip's height in a center `center_h` px tall.
fn pin_strip_h(center_h: f32, ratio: f32, s: f32) -> f32 {
    snap((center_h * ratio.clamp(0.08, 0.55)).max(snap(PANE_HEADER_H * s))).min(center_h)
}

/// The center panes' header height.
fn pane_header_h(shed: ChromeShed, s: f32) -> f32 {
    if shed.pane_header {
        0.0
    } else {
        snap(PANE_HEADER_H * s)
    }
}

/// Main content zone selected when the shared layout collapses for a narrow
/// viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NarrowZone {
    /// Workspace navigation.
    Sidebar,
    /// Tabs and panes.
    Center,
    /// Worktree details.
    Panel,
}

/// One pane's rects.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaneGeom {
    /// Pane id.
    pub id: PaneId,
    /// The whole pane (its split cell).
    pub outer: Rect,
    /// Header strip.
    pub header: Rect,
    /// Where the terminal grid goes.
    pub content: Rect,
    /// The observer/interactive chip (click toggles).
    pub mode: Rect,
    /// Header buttons: fit, split right, split down, close. Empty rects
    /// (zero size) when the header has collapsed them into [`Self::overflow`].
    pub buttons: [Rect; 4],
    /// The "more" button that stands in for the four buttons in a narrow
    /// header; an empty rect while they are shown (or when not even this fits).
    pub overflow: Rect,
    /// What the header still shows at this width.
    pub shed: HeaderShed,
}

/// How much of a pane header survives at its width. The shed order, as the
/// pane narrows: the **title** elides first (it takes whatever room the
/// controls leave, down to nothing), then the **status** text and badges go
/// ([`Self::Compact`]), then the four **buttons collapse** into one overflow
/// button ([`Self::Overflow`]); the mode chip is clipped last, and dropped
/// when it could not even hold a clipped label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeaderShed {
    /// Chip, title, status, four buttons.
    Full,
    /// Chip, title, four buttons: no status text.
    Compact,
    /// Chip, title, one overflow button.
    Overflow,
}

/// A draggable border between two adjacent split children.
#[derive(Clone, Debug, PartialEq)]
pub struct Splitter {
    /// Drag target.
    pub hit: Rect,
    /// The visible hairline.
    pub line: Rect,
    /// Split axis (`Row`: a vertical border dragged horizontally).
    pub dir: Dir,
    /// Child indices from the root to the split node.
    pub path: Vec<usize>,
    /// The border between children `index` and `index + 1`.
    pub index: usize,
    /// Start and end (physical px, along the axis) of that child pair.
    pub span: (f32, f32),
}

/// One tab's rects.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TabGeom {
    /// The tab.
    pub rect: Rect,
    /// Its close button.
    pub close: Rect,
}

/// The window's zones.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// Scale factor used.
    pub scale: f32,
    /// Chrome left out to free terminal rows ([`LayoutInput::shed`]).
    pub shed: ChromeShed,
    /// The usable window: all of it, less [`LayoutInput::insets`]. Dialogs,
    /// menus and toasts are placed inside it too.
    pub window: Rect,
    /// Top bar.
    pub masthead: Rect,
    /// Left sidebar.
    pub sidebar: Option<Rect>,
    /// Its resize edge.
    pub sidebar_edge: Option<Rect>,
    /// Tab strip above the center.
    pub tabbar: Rect,
    /// The pane area.
    pub center: Rect,
    /// Top pin strip, when this client has visible pinned panes.
    pub pin_strip: Option<Rect>,
    /// Pinned panes laid out side by side in the strip.
    pub pin_panes: Vec<PaneGeom>,
    /// The full-width band above the status bar reserved by
    /// [`LayoutInput::bottom_band`] (empty when none). Once a drawer is docked
    /// ([`Layout::dock_drawer`]) this is what the band has left.
    pub bottom_band: Rect,
    /// The worktree drawer: a pane docked across the bottom of the window,
    /// above the status bar, while one is open.
    pub drawer: Option<PaneGeom>,
    /// Right panel.
    pub panel: Option<Rect>,
    /// Its resize edge.
    pub panel_edge: Option<Rect>,
    /// Bottom bar.
    pub status: Rect,
    /// Visible panes of the active tab.
    pub panes: Vec<PaneGeom>,
    /// Draggable split borders.
    pub splitters: Vec<Splitter>,
    /// Tabs that fit (the rest overflow into the palette's tab switcher).
    pub tabs: Vec<TabGeom>,
    /// The new-tab button.
    pub new_tab: Rect,
    /// Masthead: the command-palette chip.
    pub mast_palette: Rect,
    /// Masthead: sidebar toggle.
    pub mast_sidebar: Rect,
    /// Masthead: right-panel toggle.
    pub mast_panel: Rect,
    /// Masthead: the "TUI mode" button; an empty rect in a narrow window.
    pub mast_tui: Rect,
    /// Masthead: the "terminal" button that returns to the panes from the
    /// zone a narrow window is showing; an empty rect when every zone fits.
    pub mast_terminal: Rect,
}

fn snap(v: f32) -> f32 {
    v.round()
}

/// Compute the layout.
pub fn compute(input: &LayoutInput, tree: Option<&CenterTree>) -> Layout {
    compute_with_pins(input, tree, &[], true, 0.24)
}

/// Compute the regular layout plus this client's local pin strip.
pub fn compute_with_pins(
    input: &LayoutInput,
    tree: Option<&CenterTree>,
    pinned: &[PaneId],
    strip_visible: bool,
    strip_ratio: f32,
) -> Layout {
    let s = input.scale.max(0.25);
    let window = safe_area(input.size, input.insets);
    let (w, h) = (window.w, window.h);
    // The reserved band (the touch key row) spans the window above the
    // status bar: every column above it is that much shorter.
    let Bands {
        masthead: mh,
        status: sh,
        bottom: band,
        body: body_h,
        tabbar: th,
    } = bands(input, h, s);
    let body_y = window.y + mh;
    let center_min = CENTER_MIN * s;
    let mut sw = input
        .sidebar
        .map_or(0.0, |v| snap(v.clamp(SIDEBAR_MIN, SIDEBAR_MAX) * s));
    let mut pw = input
        .panel
        .map_or(0.0, |v| snap(v.clamp(PANEL_MIN, PANEL_MAX) * s));
    // Narrow windows: the panel gives way first, then the sidebar.
    // The squeezed widths are `window - CENTER_MIN * scale`, a fractional
    // number at fractional scales: floor them (never eat into the centre's
    // minimum) so every zone edge stays on a whole pixel.
    if w - sw - pw < center_min {
        pw = (w - sw - center_min).max(0.0).min(pw).floor();
        if pw < PANEL_MIN * s {
            pw = 0.0;
        }
    }
    if w - sw - pw < center_min {
        sw = (w - center_min).max(0.0).min(sw).floor();
        if sw < SIDEBAR_MIN * s * 0.5 {
            sw = 0.0;
        }
    }
    let edge = snap(EDGE_HIT * s);
    let half_edge = (edge / 2.0).floor();
    let sidebar = (sw > 0.0).then(|| Rect::new(window.x, body_y, sw, body_h));
    let sidebar_edge = sidebar.map(|r| Rect::new(r.x + r.w - half_edge, r.y, edge, r.h));
    let panel = (pw > 0.0).then(|| Rect::new(window.x + w - pw, body_y, pw, body_h));
    let panel_edge = panel.map(|r| Rect::new(r.x - half_edge, r.y, edge, r.h));
    let main_x = window.x + sw;
    let main_w = (w - sw - pw).max(0.0);
    let tabbar = Rect::new(main_x, body_y, main_w, th);
    let center_all = Rect::new(main_x, body_y + th, main_w, (body_h - th).max(0.0));
    let strip_h = if !pinned.is_empty() && strip_visible {
        pin_strip_h(center_all.h, strip_ratio, s)
    } else {
        0.0
    };
    let pin_strip =
        (strip_h > 0.0).then(|| Rect::new(center_all.x, center_all.y, center_all.w, strip_h));
    let center = Rect::new(
        center_all.x,
        center_all.y + strip_h,
        center_all.w,
        (center_all.h - strip_h).max(0.0),
    );
    let bottom_band = Rect::new(window.x, body_y + body_h, w, band);

    let new_w = snap(NEW_TAB_W * s);
    let avail = (main_w - new_w).max(0.0);
    let mut tabs = Vec::new();
    if input.tabs > 0 && !input.shed.tabbar {
        // As many tabs as fit at the minimum width; the width left over is
        // shared among them (up to the maximum), so no space sits unused.
        let fit = ((avail / (TAB_MIN * s)).floor() as usize).max(1);
        let shown = input.tabs.min(fit);
        let tw = (avail / shown as f32).min(TAB_MAX * s).floor();
        let close = snap(size::ICON_BUTTON * s);
        for i in 0..shown {
            let x = main_x + i as f32 * tw;
            let rect = Rect::new(x, body_y, tw, th);
            let c = Rect::new(
                x + tw - close - snap(space::SM * s),
                body_y + snap((th - close) / 2.0),
                close,
                close,
            );
            tabs.push(TabGeom { rect, close: c });
        }
    }
    let new_tab = Rect::new(
        main_x + tabs.len() as f32 * tabs.first().map_or(0.0, |t| t.rect.w),
        body_y,
        if input.shed.tabbar { 0.0 } else { new_w },
        th,
    );

    let bh = snap(size::CONTROL_H * s);
    let by = window.y + snap((mh - bh) / 2.0);
    let pw_chip = snap(MAST_PALETTE_W * s);
    let bw = snap(MAST_BUTTON_W * s);
    let mast_palette = Rect::new(
        window.x + w - snap(space::LG * s) - pw_chip,
        by,
        pw_chip,
        bh,
    );
    let mast_panel = Rect::new(mast_palette.x - snap(space::SM * s) - bw, by, bw, bh);
    let mast_sidebar = Rect::new(mast_panel.x - snap(space::XS * s) - bw, by, bw, bh);
    // The TUI button is the first masthead item shed: it needs a window wide
    // enough that the identity text on the left keeps its room.
    let tui_w = snap(size::MAST_TUI_W * s);
    let mast_tui = if w >= size::MAST_TUI_MIN_WINDOW * s {
        Rect::new(mast_sidebar.x - snap(space::SM * s) - tui_w, by, tui_w, bh)
    } else {
        Rect::new(mast_sidebar.x, by, 0.0, 0.0)
    };

    let (panes, splitters) = match tree {
        Some(t) => center_layout_with_header(t, center, s, pane_header_h(input.shed, s)),
        None => (Vec::new(), Vec::new()),
    };
    let pin_panes = pin_strip.map_or_else(Vec::new, |strip| {
        let count = pinned.len().max(1) as f32;
        let gap = snap(space::XS * s);
        let widths = (strip.w - gap * (count - 1.0)).max(0.0) / count;
        pinned
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let outer = Rect::new(
                    strip.x + i as f32 * (widths + gap),
                    strip.y,
                    widths,
                    strip.h,
                );
                pane_geom(*id, outer, snap(PANE_HEADER_H * s), snap(PANE_PAD * s), s)
            })
            .collect()
    });
    // A hidden masthead leaves no control behind, not even off its edge.
    let mast = |r: Rect| {
        if input.shed.masthead {
            Rect::new(window.x, window.y, 0.0, 0.0)
        } else {
            r
        }
    };
    Layout {
        scale: s,
        shed: input.shed,
        window,
        masthead: Rect::new(window.x, window.y, w, mh),
        sidebar,
        sidebar_edge,
        tabbar,
        center,
        pin_strip,
        pin_panes,
        bottom_band,
        drawer: None,
        panel,
        panel_edge,
        status: Rect::new(window.x, window.y + h - sh, w, sh),
        panes,
        splitters,
        tabs,
        new_tab,
        mast_palette: mast(mast_palette),
        mast_sidebar: mast(mast_sidebar),
        mast_panel: mast(mast_panel),
        mast_tui: mast(mast_tui),
        mast_terminal: mast(Rect::new(mast_sidebar.x, by, 0.0, 0.0)),
    }
}

/// Whether the window is too narrow for every *configured* zone at its
/// minimum width, so [`compute_adaptive`] shows one zone at a time.
///
/// The breakpoint is the centre minimum plus the minimum of each side zone
/// that is actually present in `input`: a hidden panel (or sidebar) does not
/// force single-zone mode, and a window that fits what is shown keeps
/// [`compute`]'s own graceful squeeze. With no side zone configured there is
/// nothing to collapse. Pure: a function of `input` alone.
#[must_use]
pub fn is_narrow(input: &LayoutInput) -> bool {
    if input.sidebar.is_none() && input.panel.is_none() {
        return false;
    }
    let need = CENTER_MIN
        + input.sidebar.map_or(0.0, |_| SIDEBAR_MIN)
        + input.panel.map_or(0.0, |_| PANEL_MIN);
    safe_area(input.size, input.insets).w < need * input.scale.max(0.25)
}

/// Compute the configured multi-zone layout at normal widths, and a
/// single-zone layout below the minimum width needed to show every configured
/// zone (see [`is_narrow`]).
/// The caller supplies the focused zone so rendering and hit testing share
/// the same choice. A zone that is not configured falls back to the center.
pub fn compute_adaptive(
    input: &LayoutInput,
    tree: Option<&CenterTree>,
    selected: NarrowZone,
) -> Layout {
    compute_adaptive_with_pins(input, tree, selected, &[], true, 0.24)
}

/// [`compute_adaptive`] with this client's pin strip: shown with the panes
/// (the wide layout, or the center zone of a narrow window), never over the
/// sidebar or the details.
pub fn compute_adaptive_with_pins(
    input: &LayoutInput,
    tree: Option<&CenterTree>,
    selected: NarrowZone,
    pinned: &[PaneId],
    strip_visible: bool,
    strip_ratio: f32,
) -> Layout {
    if !is_narrow(input) {
        return compute_with_pins(input, tree, pinned, strip_visible, strip_ratio);
    }

    let selected = match selected {
        NarrowZone::Sidebar if input.sidebar.is_some() => selected,
        NarrowZone::Panel if input.panel.is_some() => selected,
        _ => NarrowZone::Center,
    };
    let mut layout = if selected == NarrowZone::Center {
        compute_with_pins(
            &LayoutInput {
                sidebar: None,
                panel: None,
                ..*input
            },
            tree,
            pinned,
            strip_visible,
            strip_ratio,
        )
    } else {
        compute(
            &LayoutInput {
                sidebar: None,
                panel: None,
                ..*input
            },
            None,
        )
    };
    // The way back to the panes: a masthead button beside the zone toggles,
    // present in every zone of a narrow window so the one on screen is never
    // a dead end (and the panes' own zone shows which one is current).
    let s = input.scale.max(0.25);
    let terminal_w = snap(size::MAST_TERMINAL_W * s);
    if !input.shed.masthead {
        layout.mast_terminal = Rect::new(
            layout.mast_sidebar.x - snap(space::XS * s) - terminal_w,
            layout.mast_sidebar.y,
            terminal_w,
            layout.mast_sidebar.h,
        );
    }
    if selected == NarrowZone::Center {
        return layout;
    }

    let body_y = layout.masthead.y + layout.masthead.h;
    let body_h = (layout.status.y - body_y - layout.bottom_band.h).max(0.0);
    let body = Rect::new(layout.window.x, body_y, layout.window.w, body_h);
    layout.tabbar = Rect::default();
    layout.center = Rect::default();
    layout.panes.clear();
    layout.splitters.clear();
    layout.tabs.clear();
    layout.new_tab = Rect::default();
    match selected {
        NarrowZone::Sidebar => layout.sidebar = Some(body),
        NarrowZone::Panel => layout.panel = Some(body),
        NarrowZone::Center => unreachable!("center case returned above"),
    }
    layout
}

fn to_cells(r: Rect) -> CellRect {
    CellRect {
        x: r.x.max(0.0) as usize,
        y: r.y.max(0.0) as usize,
        cols: r.w.max(0.0) as usize,
        rows: r.h.max(0.0) as usize,
    }
}

fn to_px(r: CellRect) -> Rect {
    Rect::new(r.x as f32, r.y as f32, r.cols as f32, r.rows as f32)
}

/// Panes and split borders inside `center`.
pub fn center_layout(tree: &CenterTree, center: Rect, s: f32) -> (Vec<PaneGeom>, Vec<Splitter>) {
    center_layout_with_header(tree, center, s, snap(PANE_HEADER_H * s))
}

/// [`center_layout`] with panes whose header is `header` physical px tall.
fn center_layout_with_header(
    tree: &CenterTree,
    center: Rect,
    s: f32,
    header: f32,
) -> (Vec<PaneGeom>, Vec<Splitter>) {
    let cells = to_cells(center);
    let pad = snap(PANE_PAD * s);
    let panes = tree
        .layout(cells)
        .into_iter()
        .map(|(id, r)| pane_geom(id, to_px(r), header, pad, s))
        .collect();
    let mut splitters = Vec::new();
    let mut path = Vec::new();
    walk_splitters(tree, cells, s, &mut path, &mut splitters);
    (panes, splitters)
}

/// One pane's rects, with the header shed to fit `outer.w` (see [`HeaderShed`]).
/// With no `header` its controls are empty rects.
pub(crate) fn pane_geom(id: PaneId, outer: Rect, header: f32, pad: f32, s: f32) -> PaneGeom {
    let hh = header.min(outer.h);
    if header <= 0.0 {
        let none = Rect::new(outer.x, outer.y, 0.0, 0.0);
        return PaneGeom {
            id,
            outer,
            header: Rect::new(outer.x, outer.y, outer.w, 0.0),
            content: inset(outer, pad, snap(space::XXS * s), pad, pad),
            mode: none,
            buttons: [none; 4],
            overflow: none,
            shed: HeaderShed::Overflow,
        };
    }
    let b = snap(size::ICON_BUTTON * s);
    let by = outer.y + snap((hh - b) / 2.0);
    let gap = snap(size::ICON_BUTTON_GAP * s);
    let (sm, xs) = (snap(space::SM * s), snap(space::XS * s));
    let chip_h = snap(size::CHIP_H * s);
    let chip_w = snap(MODE_CHIP_W * s);
    // Never left of the pane, however narrow it is.
    let right = (outer.x + outer.w - sm).max(outer.x);
    let buttons_w = 4.0 * b + 3.0 * gap;
    let w = outer.w;
    let w_full = sm + chip_w + sm + snap(HEADER_STATUS_MIN_W * s) + xs + buttons_w + sm;
    let w_compact = sm + chip_w + xs + buttons_w + sm;
    let (shed, controls_w) = if w >= w_full {
        (HeaderShed::Full, buttons_w)
    } else if w >= w_compact {
        (HeaderShed::Compact, buttons_w)
    } else {
        (HeaderShed::Overflow, b)
    };
    let empty_at = Rect::new(right, by, 0.0, 0.0);
    let (buttons, overflow) = match shed {
        HeaderShed::Overflow => {
            // Only when the button fits at all beside a (possibly clipped) chip.
            let fits = w >= sm + b + sm;
            (
                [empty_at; 4],
                if fits {
                    Rect::new(right - b, by, b, b)
                } else {
                    empty_at
                },
            )
        }
        _ => {
            let button =
                |i: usize| Rect::new(right - (4 - i) as f32 * b - (3 - i) as f32 * gap, by, b, b);
            ([button(0), button(1), button(2), button(3)], empty_at)
        }
    };
    // The chip takes what the controls leave, up to its width; too little and
    // it is dropped rather than drawn clipped to nothing.
    let controls_left = if shed == HeaderShed::Overflow && overflow.w == 0.0 {
        right
    } else {
        right - controls_w
    };
    let chip_room = (controls_left - xs - (outer.x + sm)).max(0.0);
    let chip_w = chip_w.min(chip_room);
    let chip_w = if chip_w < snap(MODE_CHIP_MIN_W * s) {
        0.0
    } else {
        chip_w
    };
    PaneGeom {
        id,
        outer,
        header: Rect::new(outer.x, outer.y, outer.w, hh),
        content: inset(outer, pad, hh + snap(space::XXS * s), pad, pad),
        mode: Rect::new(
            outer.x + sm,
            outer.y + snap((hh - chip_h) / 2.0),
            chip_w,
            if chip_w > 0.0 { chip_h } else { 0.0 },
        ),
        buttons,
        overflow,
        shed,
    }
}

/// Mirrors `CenterTree::visit_layout`'s integer apportionment exactly.
fn walk_splitters(
    tree: &CenterTree,
    rect: CellRect,
    s: f32,
    path: &mut Vec<usize>,
    out: &mut Vec<Splitter>,
) {
    let CenterTree::Split { dir, children } = tree else {
        return;
    };
    if children.is_empty() {
        return;
    }
    let total: f32 = children.iter().map(|b| b.weight.max(0.0)).sum();
    let total = if total <= 0.0 {
        children.len() as f32
    } else {
        total
    };
    let extent = match dir {
        Dir::Row => rect.cols,
        Dir::Col => rect.rows,
    };
    let mut offset = 0usize;
    let mut bounds = Vec::with_capacity(children.len());
    for (i, b) in children.iter().enumerate() {
        let w = if total <= 0.0 { 1.0 } else { b.weight.max(0.0) };
        let remaining = extent.saturating_sub(offset);
        let size = if i + 1 == children.len() {
            remaining
        } else {
            (((w / total) * extent as f32).round() as usize).min(remaining)
        };
        let child = match dir {
            Dir::Row => CellRect {
                x: rect.x + offset,
                y: rect.y,
                cols: size,
                rows: rect.rows,
            },
            Dir::Col => CellRect {
                x: rect.x,
                y: rect.y + offset,
                cols: rect.cols,
                rows: size,
            },
        };
        bounds.push((offset, size));
        path.push(i);
        walk_splitters(&b.child, child, s, path, out);
        path.pop();
        offset += size;
    }
    let hit = (SPLIT_HIT * s).round().max(2.0);
    let line = s.round().max(1.0);
    for i in 0..bounds.len().saturating_sub(1) {
        let (start, size) = bounds[i];
        let edge = start + size;
        let pair_end = bounds[i + 1].0 + bounds[i + 1].1;
        let (hit_r, line_r, span) = match dir {
            Dir::Row => {
                let x = (rect.x + edge) as f32;
                (
                    Rect::new(x - hit / 2.0, rect.y as f32, hit, rect.rows as f32),
                    Rect::new(
                        x - (line / 2.0).floor(),
                        rect.y as f32,
                        line,
                        rect.rows as f32,
                    ),
                    ((rect.x + start) as f32, (rect.x + pair_end) as f32),
                )
            }
            Dir::Col => {
                let y = (rect.y + edge) as f32;
                (
                    Rect::new(rect.x as f32, y - hit / 2.0, rect.cols as f32, hit),
                    Rect::new(
                        rect.x as f32,
                        y - (line / 2.0).floor(),
                        rect.cols as f32,
                        line,
                    ),
                    ((rect.y + start) as f32, (rect.y + pair_end) as f32),
                )
            }
        };
        out.push(Splitter {
            hit: hit_r,
            line: line_r,
            dir: *dir,
            path: path.clone(),
            index: i,
            span,
        });
    }
}

/// Re-weight the pair a splitter separates so their border lands at `pos`
/// (physical px along the axis). Clamped so neither side drops below 10%.
/// Returns whether anything changed.
pub fn drag_splitter(tree: &mut CenterTree, sp: &Splitter, pos: f32) -> bool {
    let mut node = tree;
    for &i in &sp.path {
        match node {
            CenterTree::Split { children, .. } if i < children.len() => {
                node = &mut children[i].child
            }
            _ => return false,
        }
    }
    let CenterTree::Split { children, .. } = node else {
        return false;
    };
    if sp.index + 1 >= children.len() {
        return false;
    }
    let len = (sp.span.1 - sp.span.0).max(1.0);
    let f = ((pos - sp.span.0) / len).clamp(0.1, 0.9);
    let pair = children[sp.index].weight.max(0.0) + children[sp.index + 1].weight.max(0.0);
    let pair = if pair <= 0.0 { 2.0 } else { pair };
    let (a, b) = (pair * f, pair * (1.0 - f));
    if (children[sp.index].weight - a).abs() < 1e-4 {
        return false;
    }
    children[sp.index].weight = a;
    children[sp.index + 1].weight = b;
    true
}

/// Drag a splitter drawn from a pin-filtered view of `tree`. Removing pinned
/// panes can shift child indexes or collapse an ancestor split, so the path in
/// `sp` cannot be applied directly to the authoritative tree. Resolve the
/// visible split back to the source split and resize the two surviving source
/// branches that form the displayed pair.
pub fn drag_projected_splitter(
    tree: &mut CenterTree,
    pinned: &[PaneId],
    sp: &Splitter,
    pos: f32,
) -> bool {
    let mut visible = tree.clone();
    for pane in pinned {
        visible.remove(*pane);
    }
    let Some(wanted) = split_at_path(&visible, &sp.path) else {
        return false;
    };
    let Some(source_path) = find_projected_split(tree, pinned, wanted) else {
        return false;
    };
    let Some(source) = split_mut_at_path(tree, &source_path) else {
        return false;
    };
    let CenterTree::Split { children, .. } = source else {
        return false;
    };
    let Some(left_ids) = split_at_path(&visible, &sp.path).and_then(|node| match node {
        CenterTree::Split { children, .. } => children.get(sp.index).map(|b| b.child.pane_ids()),
        _ => None,
    }) else {
        return false;
    };
    let Some(right_ids) = split_at_path(&visible, &sp.path).and_then(|node| match node {
        CenterTree::Split { children, .. } => {
            children.get(sp.index + 1).map(|b| b.child.pane_ids())
        }
        _ => None,
    }) else {
        return false;
    };
    let branch_ids = |branch: &Branch| {
        let mut projected = branch.child.clone();
        for pane in pinned {
            projected.remove(*pane);
        }
        projected.pane_ids()
    };
    let left = children
        .iter()
        .position(|branch| branch_ids(branch) == left_ids);
    let right = children
        .iter()
        .position(|branch| branch_ids(branch) == right_ids);
    let (Some(left), Some(right)) = (left, right) else {
        return false;
    };
    if left == right {
        return false;
    }

    let len = (sp.span.1 - sp.span.0).max(1.0);
    let f = ((pos - sp.span.0) / len).clamp(0.1, 0.9);
    let pair = children[left].weight.max(0.0) + children[right].weight.max(0.0);
    let pair = if pair <= 0.0 { 2.0 } else { pair };
    let (a, b) = (pair * f, pair * (1.0 - f));
    if (children[left].weight - a).abs() < 1e-4 {
        return false;
    }
    children[left].weight = a;
    children[right].weight = b;
    true
}

fn split_at_path<'a>(tree: &'a CenterTree, path: &[usize]) -> Option<&'a CenterTree> {
    let mut node = tree;
    for &i in path {
        node = match node {
            CenterTree::Split { children, .. } => &children.get(i)?.child,
            _ => return None,
        };
    }
    Some(node)
}

fn split_mut_at_path<'a>(tree: &'a mut CenterTree, path: &[usize]) -> Option<&'a mut CenterTree> {
    let mut node = tree;
    for &i in path {
        node = match node {
            CenterTree::Split { children, .. } => &mut children.get_mut(i)?.child,
            _ => return None,
        };
    }
    Some(node)
}

fn find_projected_split(
    tree: &CenterTree,
    pinned: &[PaneId],
    wanted: &CenterTree,
) -> Option<Vec<usize>> {
    fn walk(
        node: &CenterTree,
        pinned: &[PaneId],
        wanted: &CenterTree,
        path: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        let mut projected = node.clone();
        for pane in pinned {
            projected.remove(*pane);
        }
        if let CenterTree::Split { children, .. } = node {
            for (i, branch) in children.iter().enumerate() {
                path.push(i);
                if let Some(found) = walk(&branch.child, pinned, wanted, path) {
                    return Some(found);
                }
                path.pop();
            }
        }
        if &projected == wanted {
            return Some(path.clone());
        }
        None
    }
    walk(tree, pinned, wanted, &mut Vec::new())
}

/// A sidebar row's height (logical px).
pub fn row_height(kind: &RowKind) -> f32 {
    match kind {
        RowKind::Repo { .. } | RowKind::Other { .. } => size::ROW_GROUP,
        RowKind::Worktree { .. } | RowKind::Folder { .. } => size::ROW_WORKTREE,
        RowKind::Session { .. } => size::ROW_SESSION,
    }
}

/// A sidebar row's painted height (physical px) at scale `s`. The one
/// formula: production geometry (`App::rebuild_sidebar_geometry`) and
/// [`sidebar_rows`] both use it, so tests cannot drift from the app.
pub fn sidebar_row_height(kind: &RowKind, s: f32) -> f32 {
    snap(row_height(kind) * s)
}

/// Sidebar rows' rects in **unscrolled** content coordinates, and the total
/// content height. The list area starts below the sidebar header.
pub fn sidebar_rows(rows: &[SidebarRow], sidebar: Rect, s: f32) -> (Vec<Rect>, f32) {
    let mut y = sidebar.y + snap(SIDEBAR_HEADER_H * s);
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let h = sidebar_row_height(&r.kind, s);
        out.push(Rect::new(sidebar.x, y, sidebar.w, h));
        y += h;
    }
    let total = y - sidebar.y - snap(SIDEBAR_HEADER_H * s) + snap(space::SM * s);
    (out, total)
}

/// The sidebar's scrolling list viewport.
pub fn sidebar_list(sidebar: Rect, s: f32) -> Rect {
    inset(sidebar, 0.0, snap(SIDEBAR_HEADER_H * s), 0.0, 0.0)
}

/// The "+" (new session) button inside a worktree row.
pub fn row_plus(row: Rect, s: f32) -> Rect {
    let b = snap(size::ICON_BUTTON * s);
    Rect::new(
        row.x + row.w - b - snap(space::SM * s),
        row.y + snap((row.h - b) / 2.0),
        b,
        b,
    )
}

/// Command palette rects.
#[derive(Clone, Debug, PartialEq)]
pub struct PaletteGeom {
    /// The whole box.
    pub panel: Rect,
    /// The query row.
    pub input: Rect,
    /// Visible item rows.
    pub items: Vec<Rect>,
}

/// How many palette rows fit in `window` at `s` (at most [`PALETTE_VISIBLE`],
/// at least one: the "no matches" line shares the row height). The palette is
/// slid up as far as the top of the window to make room, never past it.
pub fn palette_capacity(window: Rect, s: f32) -> usize {
    let (y, ih, rh, pad) = palette_metrics(window, s);
    palette_fit(window, y, ih, rh, pad)
}

fn palette_metrics(window: Rect, s: f32) -> (f32, f32, f32, f32) {
    let ih = snap(PALETTE_INPUT_H * s).min(window.h.max(0.0));
    let rh = snap(PALETTE_ITEM_H * s).max(1.0);
    let pad = snap(space::SM * s);
    let top = snap((MASTHEAD_H + size::PALETTE_TOP) * s);
    // Slide up until PALETTE_VISIBLE rows (or all that the window holds) fit.
    let want_h = ih + 2.0 * pad + PALETTE_VISIBLE as f32 * rh;
    let y = top.min((window.h - want_h).max(0.0));
    (y, ih, rh, pad)
}

fn palette_fit(window: Rect, y: f32, ih: f32, rh: f32, pad: f32) -> usize {
    ((((window.h - y - ih - 2.0 * pad) / rh).floor().max(0.0)) as usize).clamp(1, PALETTE_VISIBLE)
}

/// Lay out the palette for `n` matching items. The box stays inside the
/// window: in a short window it moves up and shows fewer rows (the app scrolls
/// by [`palette_capacity`]); the rows that are drawn are always hit-testable
/// inside it.
pub fn palette(window: Rect, s: f32, n: usize) -> PaletteGeom {
    let w = (PALETTE_W * s)
        .min(window.w - space::XXXL * s)
        .max(0.0)
        .round();
    let x = window.x + ((window.w - w) / 2.0).round();
    let (y, ih, rh, pad) = palette_metrics(window, s);
    let fit = palette_fit(window, y, ih, rh, pad);
    // A window too short for even one row shows none (the input row alone).
    let rows_room = ((window.h - y - ih - 2.0 * pad) / rh).floor() >= 1.0;
    let shown = if rows_room { n.min(fit) } else { 0 };
    let items = (0..shown)
        .map(|i| {
            Rect::new(
                x + pad,
                window.y + y + ih + pad + i as f32 * rh,
                w - 2.0 * pad,
                rh,
            )
        })
        .collect();
    let body = if shown == 0 && rows_room {
        rh
    } else {
        shown as f32 * rh
    };
    let h = (ih + 2.0 * pad + body).min((window.h - y).max(0.0));
    let y = window.y + y;
    PaletteGeom {
        panel: Rect::new(x, y, w, h),
        input: Rect::new(x, y, w, ih),
        items,
    }
}

/// The drawer's height (logical px) at most.
pub const DRAWER_H: f32 = 280.0;

/// The share of the window's height the drawer may take.
pub const DRAWER_MAX_SHARE: f32 = 0.4;

/// The drawer's height (logical px) in a window `window_h` logical px tall:
/// [`DRAWER_H`], and never more than [`DRAWER_MAX_SHARE`] of the window, so the
/// panes above always keep most of it.
pub fn drawer_logical_h(window_h: f32) -> f32 {
    DRAWER_H.min((window_h * DRAWER_MAX_SHARE).max(0.0)).floor()
}

/// Whether a window `window_h` logical px tall has room to dock the drawer:
/// its height, [`drawer_logical_h`], must hold a header and some rows. Used
/// to decide before the band is reserved, so a window too short to dock it
/// never gets a blank strip.
pub fn drawer_fits(window_h: f32) -> bool {
    drawer_logical_h(window_h) >= 2.0 * PANE_HEADER_H + 2.0
}

impl Layout {
    /// Every pane geometry on screen: the center's, the pins' and the drawer's.
    pub fn all_panes(&self) -> impl Iterator<Item = &PaneGeom> {
        self.panes
            .iter()
            .chain(&self.pin_panes)
            .chain(self.drawer.as_ref())
    }

    /// Dock the drawer pane `id` in the top `height` px (logical) of the
    /// reserved bottom band. The columns were already laid out above the whole
    /// band, so nothing else moves; what the touch row (or any later user of
    /// the band) sees is the rest. Does nothing when the band holds no room.
    pub fn dock_drawer(&mut self, id: PaneId, height: f32) {
        let band = self.bottom_band;
        let s = self.scale;
        let h = snap(height * s).min(band.h).max(0.0);
        if h < snap(PANE_HEADER_H * s) * 2.0 {
            return;
        }
        let outer = Rect::new(band.x, band.y, band.w, h);
        self.drawer = Some(pane_geom(
            id,
            outer,
            snap(PANE_HEADER_H * s),
            snap(PANE_PAD * s),
            s,
        ));
        self.bottom_band = Rect::new(band.x, band.y + h, band.w, (band.h - h).max(0.0));
    }

    /// A hash of the geometry the hit map depends on: when it differs from
    /// the stamp a map was built under, the map is stale.
    pub fn stamp(&self) -> u64 {
        let mut h = InputHasher::new();
        h.f32(self.scale)
            .put(&self.shed)
            .rect(self.window)
            .rect(self.masthead)
            .opt_rect(self.sidebar)
            .opt_rect(self.panel);
        h.rect(self.tabbar)
            .rect(self.center)
            .rect(self.status)
            .rect(self.new_tab);
        h.opt_rect(self.pin_strip);
        h.rect(self.mast_palette)
            .rect(self.mast_sidebar)
            .rect(self.mast_panel)
            .rect(self.mast_tui)
            .rect(self.mast_terminal);
        for p in &self.panes {
            h.put(&p.id).rect(p.outer);
        }
        for p in &self.pin_panes {
            h.put(&p.id).rect(p.outer);
        }
        if let Some(d) = &self.drawer {
            h.put(&d.id).rect(d.outer).rect(self.bottom_band);
        }
        for t in &self.tabs {
            h.rect(t.rect);
        }
        h.put(&self.splitters.len());
        h.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_ui_core::center::Branch;

    fn input(w: f32, h: f32) -> LayoutInput {
        LayoutInput {
            size: (w, h),
            scale: 1.0,
            sidebar: Some(SIDEBAR_DEFAULT),
            panel: Some(PANEL_DEFAULT),
            tabs: 2,
            bottom_band: 0.0,
            insets: Insets::default(),
            shed: ChromeShed::default(),
        }
    }

    /// Every rect of `l`, by name.
    fn rects(l: &Layout) -> Vec<(String, Rect)> {
        let mut v: Vec<(String, Rect)> = [
            ("masthead", l.masthead),
            ("tabbar", l.tabbar),
            ("center", l.center),
            ("bottom band", l.bottom_band),
            ("status", l.status),
            ("new tab", l.new_tab),
            ("palette chip", l.mast_palette),
            ("sidebar toggle", l.mast_sidebar),
            ("panel toggle", l.mast_panel),
            ("tui button", l.mast_tui),
            ("terminal button", l.mast_terminal),
        ]
        .map(|(n, r)| (n.to_owned(), r))
        .into();
        let zones = [
            ("sidebar", l.sidebar),
            ("sidebar edge", l.sidebar_edge),
            ("panel", l.panel),
            ("panel edge", l.panel_edge),
            ("pin strip", l.pin_strip),
        ];
        v.extend(
            zones
                .into_iter()
                .filter_map(|(n, r)| Some((n.to_owned(), r?))),
        );
        for p in l.all_panes() {
            v.push((format!("pane {}", p.id), p.outer));
            v.push((format!("pane {} content", p.id), p.content));
            v.push((format!("pane {} chip", p.id), p.mode));
            for b in p.buttons {
                v.push((format!("pane {} button", p.id), b));
            }
        }
        for t in &l.tabs {
            v.push(("tab".into(), t.rect));
            v.push(("tab close".into(), t.close));
        }
        for sp in &l.splitters {
            v.push(("splitter".into(), sp.hit));
            v.push(("splitter line".into(), sp.line));
        }
        v
    }

    fn split() -> CenterTree {
        CenterTree::Split {
            dir: Dir::Row,
            children: [1, 2]
                .map(|id| Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(id),
                })
                .into(),
        }
    }

    /// A window with insets is laid out exactly as a window of the size they
    /// leave, moved clear of them.
    #[test]
    fn insets_keep_every_zone_inside_the_safe_area() {
        let insets = Insets {
            left: 30.0,
            top: 63.0,
            right: 20.0,
            bottom: 840.0,
        };
        for (w, h, scale) in [(1080.0, 2400.0, 2.625), (2400.0, 1880.0, 1.0)] {
            for zone in [NarrowZone::Center, NarrowZone::Sidebar, NarrowZone::Panel] {
                let full = LayoutInput {
                    scale,
                    bottom_band: 148.0,
                    insets,
                    ..input(w, h)
                };
                let small = LayoutInput {
                    size: (w - 50.0, h - 903.0),
                    insets: Insets::default(),
                    ..full
                };
                let of = |i: &LayoutInput| {
                    let tree = split();
                    let mut l =
                        compute_adaptive_with_pins(i, Some(&tree), zone, &[3, 4], true, 0.24);
                    l.dock_drawer(9, 100.0);
                    l
                };
                let (l, reference) = (of(&full), of(&small));
                let safe = Rect::new(30.0, 63.0, w - 50.0, h - 903.0);
                assert_eq!(l.window, safe);
                let (got, want) = (rects(&l), rects(&reference));
                assert_eq!(got.len(), want.len());
                for ((name, r), (_, q)) in got.iter().zip(&want) {
                    // A zone this window does not show has no place to compare.
                    if r.w == 0.0 && r.h == 0.0 {
                        assert_eq!((q.w, q.h), (0.0, 0.0), "{name}");
                        continue;
                    }
                    assert_eq!(
                        *r,
                        Rect::new(q.x + 30.0, q.y + 63.0, q.w, q.h),
                        "{name} in {w}x{h}, {zone:?}"
                    );
                    assert!(
                        r.is_empty() || intersect(*r, safe) == *r,
                        "{name} {r:?} leaves {safe:?}"
                    );
                }
            }
        }
    }

    /// The desktop: with zero insets the layout starts at the window's corner
    /// and fills all of it.
    #[test]
    fn zero_insets_use_the_whole_window() {
        for size in [(1280.0, 800.0), (400.0, 700.0), (1003.5, 640.5), (0.0, 0.0)] {
            let whole = Rect::new(0.0, 0.0, f32::max(size.0, 1.0), f32::max(size.1, 1.0));
            assert_eq!(safe_area(size, Insets::default()), whole);
        }
        let l = compute(&input(1600.0, 900.0), Some(&split()));
        assert_eq!(l.masthead, Rect::new(0.0, 0.0, 1600.0, MASTHEAD_H));
        assert_eq!(l.status, Rect::new(0.0, 900.0 - STATUS_H, 1600.0, STATUS_H));
        assert_eq!(l.sidebar.map(|r| r.x), Some(0.0));
        assert_eq!(l.panel.map(|r| r.x + r.w), Some(1600.0));
    }

    #[test]
    fn insets_larger_than_the_window_leave_a_pixel_inside_it() {
        let insets = Insets {
            top: 500.0,
            bottom: 900.0,
            left: 12.4,
            right: -3.0,
        };
        let r = safe_area((300.0, 400.0), insets);
        assert_eq!(r, Rect::new(13.0, 399.0, 287.0, 1.0));
    }

    #[test]
    fn narrow_viewports_select_one_interactive_zone_and_widening_restores_all_zones() {
        let input = input(620.0, 800.0);
        let tree = Some(CenterTree::Leaf(1));

        let sidebar = compute_adaptive(&input, tree.as_ref(), NarrowZone::Sidebar);
        assert_eq!(
            sidebar.sidebar,
            Some(Rect::new(
                0.0,
                sidebar.masthead.h,
                620.0,
                sidebar.status.y - sidebar.masthead.h
            ))
        );
        assert!(sidebar.center.w == 0.0 && sidebar.center.h == 0.0);
        assert!(sidebar.panel.is_none());
        assert!(sidebar.panes.is_empty() && sidebar.splitters.is_empty());

        let center = compute_adaptive(&input, tree.as_ref(), NarrowZone::Center);
        assert!(center.sidebar.is_none() && center.panel.is_none());
        assert!(center.center.w > 0.0 && center.center.h > 0.0);
        assert_eq!(center.panes.len(), 1);

        let panel = compute_adaptive(&input, tree.as_ref(), NarrowZone::Panel);
        assert_eq!(
            panel.panel,
            Some(Rect::new(
                0.0,
                panel.masthead.h,
                620.0,
                panel.status.y - panel.masthead.h
            ))
        );
        assert!(panel.sidebar.is_none());
        assert!(panel.center.w == 0.0 && panel.center.h == 0.0);
        assert!(panel.panes.is_empty() && panel.splitters.is_empty());

        let wide = LayoutInput {
            size: (1200.0, 800.0),
            ..input
        };
        let restored = compute_adaptive(&wide, tree.as_ref(), NarrowZone::Panel);
        assert!(restored.sidebar.is_some() && restored.panel.is_some());
        assert!(restored.center.w > 0.0 && !restored.panes.is_empty());
    }

    #[test]
    fn the_breakpoint_follows_the_zones_that_are_configured() {
        let at = |logical: f32, sidebar: bool, panel: bool| LayoutInput {
            size: (logical * 2.65, 800.0),
            scale: 2.65,
            sidebar: sidebar.then_some(280.0),
            panel: panel.then_some(320.0),
            ..input(1000.0, 800.0)
        };
        // Both side zones need 632 logical px; 483 does not fit them.
        assert!(is_narrow(&at(483.0, true, true)));
        assert!(!is_narrow(&at(632.0, true, true)));
        // A hidden panel leaves sidebar + panes (408): 483 fits, 400 does not.
        assert!(!is_narrow(&at(483.0, true, false)));
        assert!(is_narrow(&at(400.0, true, false)));
        // A hidden sidebar likewise (panel + panes is 464).
        assert!(!is_narrow(&at(483.0, false, true)));
        assert!(is_narrow(&at(460.0, false, true)));
        // Nothing to collapse when no side zone is configured.
        assert!(!is_narrow(&at(100.0, false, false)));
        // A fitting window keeps compute's own result bit for bit.
        let fit = at(483.0, true, false);
        let tree = Some(CenterTree::Leaf(1));
        assert_eq!(
            compute_adaptive(&fit, tree.as_ref(), NarrowZone::Center),
            compute(&fit, tree.as_ref())
        );
        assert!(compute(&fit, tree.as_ref()).sidebar.is_some());
    }

    #[test]
    fn a_reserved_band_shortens_every_column_and_sits_above_the_status_bar() {
        let base = compute(&input(1000.0, 700.0), None);
        assert_eq!(base.bottom_band.h, 0.0, "no band unless asked for");
        let with = compute(
            &LayoutInput {
                bottom_band: 48.0,
                ..input(1000.0, 700.0)
            },
            None,
        );
        assert_eq!(with.bottom_band.h, 48.0);
        assert_eq!(with.bottom_band.w, 1000.0, "the band spans the window");
        assert_eq!(with.bottom_band.y + with.bottom_band.h, with.status.y);
        assert_eq!(with.center.h, base.center.h - 48.0);
        assert_eq!(
            with.sidebar.map(|r| r.h),
            base.sidebar.map(|r| r.h - 48.0),
            "the sidebar steps up too"
        );
        assert_eq!(with.panel.map(|r| r.h), base.panel.map(|r| r.h - 48.0));
        assert_eq!(
            with.tabbar, base.tabbar,
            "the band takes from the bottom only"
        );
    }

    /// A touch window with only the panes on screen, the key row up, 17 px
    /// terminal rows and one interactive pane.
    fn touch(w: f32, h: f32, current: ChromeShed) -> (ChromeShed, Layout) {
        let base = LayoutInput {
            sidebar: None,
            panel: None,
            bottom_band: 48.0,
            ..input(w, h)
        };
        let shed = shed_chrome(
            &base,
            &ShedRequest {
                row: 17.0,
                current,
                pane_header: true,
                masthead: true,
                pin_strip: None,
            },
        );
        let l = compute(&LayoutInput { shed, ..base }, Some(&CenterTree::Leaf(1)));
        (shed, l)
    }

    fn rows(l: &Layout) -> f32 {
        (l.panes[0].content.h / 17.0).floor()
    }

    #[test]
    fn a_short_touch_window_sheds_chrome_in_order_until_the_rows_fit() {
        let none = ChromeShed::default();
        for (w, h) in [(360.0, 800.0), (360.0, 500.0)] {
            let (shed, l) = touch(w, h, none);
            assert_eq!(shed, none, "{w}x{h} has room for everything");
            assert!(rows(&l) >= 12.0);
        }

        // Landscape: the status bar is not enough, the pane header is.
        let (shed, l) = touch(800.0, 360.0, none);
        let two = ChromeShed {
            status: true,
            pane_header: true,
            ..none
        };
        assert_eq!(shed, two);
        assert_eq!((l.status.h, l.panes[0].header.h), (0.0, 0.0));
        assert_eq!((l.masthead.h, l.tabbar.h), (MASTHEAD_H, TABBAR_H));
        assert_eq!(l.panes[0].mode.w + l.panes[0].buttons[3].w, 0.0);
        assert!(rows(&l) >= 12.0);

        // Landscape with the keyboard open: only the pane and the key row.
        let (shed, l) = touch(800.0, 160.0, none);
        assert!(shed.status && shed.pane_header && shed.tabbar && shed.masthead);
        assert!(rows(&l) >= 4.0, "{} rows", rows(&l));
        assert_eq!(l.bottom_band, Rect::new(0.0, 112.0, 800.0, 48.0));
        assert_eq!(l.center, Rect::new(0.0, 0.0, 800.0, 112.0));
        assert!(l.tabs.is_empty());
        for r in [
            l.masthead,
            l.tabbar,
            l.new_tab,
            l.mast_palette,
            l.mast_sidebar,
            l.mast_panel,
            l.mast_tui,
            l.mast_terminal,
        ] {
            assert!(r.is_empty(), "{r:?} is left behind");
        }

        assert_eq!(touch(800.0, 800.0, shed).0, none, "space brings it back");
    }

    #[test]
    fn chrome_returns_only_past_the_gap() {
        let none = ChromeShed::default();
        // Everything takes 186 px here: 390 leaves exactly 12 rows, 407 has 13.
        let (hidden, _) = touch(800.0, 389.0, none);
        assert!(hidden.status);
        assert_eq!(touch(800.0, 390.0, none).0, none);
        assert_eq!(touch(800.0, 390.0, hidden).0, hidden);
        assert_eq!(touch(800.0, 406.0, hidden).0, hidden);
        assert_eq!(touch(800.0, 407.0, hidden).0, none);
    }

    #[test]
    fn shedding_keeps_what_the_user_could_not_do_without() {
        let base = LayoutInput {
            sidebar: None,
            panel: None,
            ..input(800.0, 100.0)
        };
        let req = ShedRequest {
            row: 17.0,
            current: ChromeShed::default(),
            pane_header: false,
            masthead: false,
            pin_strip: None,
        };
        let shed = shed_chrome(&base, &req);
        assert!(shed.status && shed.tabbar && !shed.pane_header && !shed.masthead);
        // A side zone beside the panes: not the one-zone case.
        let beside = LayoutInput {
            sidebar: Some(SIDEBAR_DEFAULT),
            ..base
        };
        assert_eq!(shed_chrome(&beside, &req), ChromeShed::default());
    }

    #[test]
    fn client_local_pin_strip_reserves_height_and_lays_panes_side_by_side() {
        let tree = three_way();
        let l = compute_with_pins(&input(1600.0, 1000.0), Some(&tree), &[4, 5], true, 0.25);
        let strip = l.pin_strip.expect("visible pins reserve a strip");
        assert_eq!(l.pin_panes.iter().map(|p| p.id).collect::<Vec<_>>(), [4, 5]);
        assert!(strip.y + strip.h <= l.center.y);
        assert_eq!(l.pin_panes[0].outer.y, strip.y);
        assert!(l.pin_panes[0].outer.x + l.pin_panes[0].outer.w <= l.pin_panes[1].outer.x);
        assert!((l.center.h + strip.h - 900.0).abs() <= 1.0);

        let hidden = compute_with_pins(&input(1600.0, 1000.0), Some(&tree), &[4, 5], false, 0.25);
        assert!(hidden.pin_strip.is_none());
        assert!(hidden.pin_panes.is_empty());
        assert_eq!(hidden.center.h, 900.0);
    }

    fn three_way() -> CenterTree {
        // [1 | (2 / 3)]
        let mut t = CenterTree::single(1);
        assert!(t.split(1, Dir::Row, 2));
        assert!(t.split(2, Dir::Col, 3));
        t
    }

    #[test]
    fn zones_tile_the_window_without_overlap() {
        let l = compute(&input(1600.0, 1000.0), Some(&CenterTree::single(1)));
        let side = l.sidebar.unwrap();
        let panel = l.panel.unwrap();
        assert_eq!(l.masthead, Rect::new(0.0, 0.0, 1600.0, 40.0));
        assert_eq!(l.status, Rect::new(0.0, 976.0, 1600.0, 24.0));
        assert_eq!(side, Rect::new(0.0, 40.0, 272.0, 936.0));
        assert_eq!(panel, Rect::new(1296.0, 40.0, 304.0, 936.0));
        assert_eq!(l.tabbar, Rect::new(272.0, 40.0, 1024.0, 36.0));
        assert_eq!(l.center, Rect::new(272.0, 76.0, 1024.0, 900.0));
        assert_eq!(l.panes.len(), 1);
        assert_eq!(l.panes[0].outer, l.center);
        assert!(contains(
            &l.panes[0].outer,
            l.panes[0].content.x,
            l.panes[0].content.y
        ));
    }

    #[test]
    fn scale_doubles_chrome_and_snaps_to_pixels() {
        let mut i = input(3200.0, 2000.0);
        i.scale = 1.5;
        let l = compute(&i, None);
        assert_eq!(l.masthead.h, 60.0);
        for r in [
            l.masthead,
            l.tabbar,
            l.center,
            l.status,
            l.sidebar.unwrap(),
            l.panel.unwrap(),
        ] {
            for v in [r.x, r.y, r.w, r.h] {
                assert_eq!(v, v.round(), "{r:?}");
            }
        }
    }

    #[test]
    fn narrow_windows_drop_the_panel_then_the_sidebar() {
        let l = compute(&input(700.0, 600.0), None);
        assert!(l.panel.is_none());
        assert!(l.sidebar.is_some());
        assert!(l.center.w >= CENTER_MIN);
        let l = compute(&input(300.0, 600.0), None);
        assert!(l.panel.is_none() && l.sidebar.is_none());
        assert_eq!(l.center.w, 300.0);
    }

    #[test]
    fn hidden_side_panels_give_the_center_their_width() {
        let mut i = input(1600.0, 1000.0);
        i.sidebar = None;
        i.panel = None;
        let l = compute(&i, None);
        assert_eq!((l.center.x, l.center.w), (0.0, 1600.0));
        assert!(l.sidebar_edge.is_none() && l.panel_edge.is_none());
    }

    #[test]
    fn splitters_sit_on_pane_boundaries() {
        let t = three_way();
        let center = Rect::new(100.0, 50.0, 801.0, 601.0);
        let (panes, sps) = center_layout(&t, center, 1.0);
        assert_eq!(panes.len(), 3);
        assert_eq!(sps.len(), 2);
        let p = |id| panes.iter().find(|p| p.id == id).unwrap().outer;
        // The vertical border between 1 and the right column.
        let v = sps.iter().find(|s| s.dir == Dir::Row).unwrap();
        assert_eq!(v.line.x, p(1).x + p(1).w);
        assert_eq!(v.line.x, p(2).x);
        assert_eq!(v.span, (100.0, 901.0));
        // The horizontal border between 2 and 3.
        let hz = sps.iter().find(|s| s.dir == Dir::Col).unwrap();
        assert_eq!(hz.line.y, p(2).y + p(2).h);
        assert_eq!(hz.line.y, p(3).y);
        assert_eq!(hz.path, vec![1]);
        // Panes tile the center exactly.
        let area: f32 = panes.iter().map(|p| p.outer.w * p.outer.h).sum();
        assert_eq!(area, 801.0 * 601.0);
    }

    #[test]
    fn dragging_a_splitter_moves_the_boundary_and_clamps() {
        let mut t = three_way();
        let center = Rect::new(0.0, 0.0, 1000.0, 600.0);
        let (_, sps) = center_layout(&t, center, 1.0);
        let v = sps.iter().find(|s| s.dir == Dir::Row).unwrap().clone();
        assert!(drag_splitter(&mut t, &v, 300.0));
        let (panes, _) = center_layout(&t, center, 1.0);
        assert_eq!(panes.iter().find(|p| p.id == 1).unwrap().outer.w, 300.0);
        assert!(drag_splitter(&mut t, &v, -50.0));
        let (panes, _) = center_layout(&t, center, 1.0);
        assert_eq!(
            panes.iter().find(|p| p.id == 1).unwrap().outer.w,
            100.0,
            "clamped to 10%"
        );
        if let CenterTree::Split { children, .. } = &t {
            let sum: f32 = children.iter().map(|b: &Branch| b.weight).sum();
            assert!((sum - 2.0).abs() < 1e-4, "pair weight conserved");
        }
    }

    /// Weights are f32 products: equal within rounding, not bit for bit.
    fn assert_weights(got: &[f32], want: &[f32]) {
        assert_eq!(got.len(), want.len(), "{got:?} vs {want:?}");
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-4, "{got:?} vs {want:?}");
        }
    }

    #[test]
    fn projected_splitter_skips_a_pinned_leading_branch_and_preserves_it_on_unpin() {
        let mut tree = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::single(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::single(2),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::single(3),
                },
            ],
        };
        let pinned = [1];
        let mut visible = tree.clone();
        visible.remove(pinned[0]);
        let center = Rect::new(0.0, 0.0, 900.0, 600.0);
        let (_, splitters) = center_layout(&visible, center, 1.0);
        let splitter = splitters
            .iter()
            .find(|s| s.dir == Dir::Row)
            .unwrap()
            .clone();

        assert!(drag_projected_splitter(
            &mut tree, &pinned, &splitter, 600.0
        ));
        let CenterTree::Split { children, .. } = &tree else {
            panic!("source row stays split");
        };
        assert_weights(
            &children
                .iter()
                .map(|branch| branch.weight)
                .collect::<Vec<_>>(),
            &[1.0, 4.0 / 3.0, 2.0 / 3.0],
        );
        let (panes, _) = center_layout(&tree, center, 1.0);
        assert_eq!(
            panes
                .iter()
                .map(|pane| (pane.id, pane.outer.w))
                .collect::<Vec<_>>(),
            [(1, 300.0), (2, 400.0), (3, 200.0)]
        );
    }

    #[test]
    fn projected_splitter_follows_a_nested_split_collapsed_to_the_root() {
        let mut tree = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::single(1),
                },
                Branch {
                    weight: 2.0,
                    child: CenterTree::Split {
                        dir: Dir::Row,
                        children: vec![
                            Branch {
                                weight: 1.0,
                                child: CenterTree::single(2),
                            },
                            Branch {
                                weight: 1.0,
                                child: CenterTree::single(3),
                            },
                            Branch {
                                weight: 1.0,
                                child: CenterTree::single(4),
                            },
                        ],
                    },
                },
            ],
        };
        let pinned = [1];
        let mut visible = tree.clone();
        visible.remove(pinned[0]);
        let center = Rect::new(0.0, 0.0, 900.0, 600.0);
        let (_, splitters) = center_layout(&visible, center, 1.0);
        let splitter = splitters
            .iter()
            .find(|s| s.dir == Dir::Row)
            .unwrap()
            .clone();
        assert!(
            splitter.path.is_empty(),
            "the nested split is now the visible root"
        );

        // The first border separates panes 2 and 3 (span 0..600 of the
        // three-pane row): x = 400 puts it two thirds of the way across them.
        assert_eq!(splitter.span, (0.0, 600.0));
        assert!(drag_projected_splitter(
            &mut tree, &pinned, &splitter, 400.0
        ));
        let CenterTree::Split { children, .. } = &tree else {
            panic!("outer split remains in source");
        };
        let CenterTree::Split {
            children: nested, ..
        } = &children[1].child
        else {
            panic!("nested split remains in source");
        };
        assert_weights(
            &nested
                .iter()
                .map(|branch| branch.weight)
                .collect::<Vec<_>>(),
            &[4.0 / 3.0, 2.0 / 3.0, 1.0],
        );
        assert_weights(
            &children
                .iter()
                .map(|branch| branch.weight)
                .collect::<Vec<_>>(),
            &[1.0, 2.0],
        );
    }

    #[test]
    fn tabs_have_bounded_width_and_overflow() {
        let mut i = input(1600.0, 1000.0);
        i.tabs = 3;
        let l = compute(&i, None);
        assert_eq!(l.tabs.len(), 3);
        assert_eq!(l.tabs[0].rect.w, TAB_MAX);
        assert_eq!(l.new_tab.x, l.tabs[2].rect.x + l.tabs[2].rect.w);
        i.tabs = 40;
        let l = compute(&i, None);
        assert!(l.tabs.len() < 40 && !l.tabs.is_empty());
        assert!(
            l.tabs
                .iter()
                .all(|t| t.rect.w >= TAB_MIN && t.rect.w == l.tabs[0].rect.w)
        );
        let last = l.tabs.last().unwrap().rect;
        assert!(last.x + last.w <= l.tabbar.x + l.tabbar.w - NEW_TAB_W + 0.5);
        // The leftover is shared: less than one pixel per tab is unused.
        let unused = l.tabbar.x + l.tabbar.w - NEW_TAB_W - (last.x + last.w);
        assert!(unused < l.tabs.len() as f32, "{unused}");
    }

    #[test]
    fn header_buttons_and_masthead_toggles_are_inside_their_zones() {
        let l = compute(&input(1600.0, 1000.0), Some(&three_way()));
        for p in &l.panes {
            assert!(contains(&p.header, p.mode.x, p.mode.y));
            for b in p.buttons {
                assert!(
                    contains(&p.header, b.x, b.y)
                        && contains(&p.header, b.x + b.w - 1.0, b.y + b.h - 1.0)
                );
                assert!(b.x >= p.mode.x + p.mode.w);
            }
            assert!(p.buttons.windows(2).all(|w| w[0].x + w[0].w <= w[1].x));
        }
        for r in [l.mast_palette, l.mast_sidebar, l.mast_panel] {
            assert!(contains(&l.masthead, r.x, r.y) && r.x + r.w <= l.masthead.w);
        }
        assert!(l.mast_sidebar.x + l.mast_sidebar.w <= l.mast_panel.x);
    }

    /// The shed order as a pane narrows: the title elides first (it gets what
    /// the controls leave), then the status goes, then four buttons become one
    /// overflow button, and the chip is clipped last. At no width do the chip
    /// and a button overlap, or a control leave the header.
    #[test]
    fn a_narrowing_pane_header_sheds_status_then_buttons_never_overlapping() {
        let header = snap(PANE_HEADER_H);
        let mut seen = Vec::new();
        for w in (1..=700).rev() {
            let g = pane_geom(1, Rect::new(0.0, 0.0, w as f32, 300.0), header, 4.0, 1.0);
            if seen.last() != Some(&g.shed) {
                seen.push(g.shed);
            }
            let visible: Vec<Rect> = g
                .buttons
                .iter()
                .copied()
                .chain([g.overflow])
                .filter(|r| r.w > 0.0)
                .collect();
            match g.shed {
                HeaderShed::Overflow => assert!(
                    g.buttons.iter().all(|b| b.w == 0.0),
                    "w={w}: the four collapse"
                ),
                _ => assert!(
                    g.buttons.iter().all(|b| b.w > 0.0) && g.overflow.w == 0.0,
                    "w={w}: the four show"
                ),
            }
            for r in &visible {
                assert!(
                    r.x >= 0.0 && r.x + r.w <= w as f32 && r.y + r.h <= g.header.h,
                    "w={w}: {r:?} leaves the header"
                );
                if g.mode.w > 0.0 {
                    assert!(
                        g.mode.x + g.mode.w <= r.x,
                        "w={w}: chip {:?} overlaps {r:?}",
                        g.mode
                    );
                }
            }
            for pair in visible.windows(2) {
                assert!(
                    pair[0].x + pair[0].w <= pair[1].x,
                    "w={w}: controls overlap"
                );
            }
        }
        assert_eq!(
            seen,
            [HeaderShed::Full, HeaderShed::Compact, HeaderShed::Overflow],
            "in that order"
        );
        // A comfortably wide pane keeps everything; the chip keeps its full width until the end.
        let wide = pane_geom(1, Rect::new(0.0, 0.0, 600.0, 300.0), header, 4.0, 1.0);
        assert_eq!((wide.shed, wide.mode.w), (HeaderShed::Full, MODE_CHIP_W));
        let tiny = pane_geom(1, Rect::new(0.0, 0.0, 40.0, 300.0), header, 4.0, 1.0);
        assert_eq!(
            tiny.mode.w, 0.0,
            "no room for a chip: dropped, not clipped to a sliver"
        );
    }

    /// G8 #2: a squeezed side zone is floored to a whole pixel at any scale.
    #[test]
    fn squeezed_side_zones_land_on_whole_pixels() {
        for s in [1.25f32, 1.5, 2.65, 3.3] {
            for w in [500.0f32, 640.0, 733.0, 801.0] {
                let l = compute(
                    &LayoutInput {
                        size: (w, 600.0),
                        scale: s,
                        sidebar: Some(SIDEBAR_DEFAULT),
                        panel: Some(PANEL_DEFAULT),
                        tabs: 1,
                        bottom_band: 0.0,
                        insets: Insets::default(),
                        shed: ChromeShed::default(),
                    },
                    None,
                );
                for r in [
                    Some(l.center),
                    l.sidebar,
                    l.panel,
                    l.sidebar_edge,
                    l.panel_edge,
                ]
                .into_iter()
                .flatten()
                {
                    for v in [r.x, r.y, r.w, r.h] {
                        assert_eq!(v.fract(), 0.0, "s={s} w={w}: {r:?}");
                    }
                }
            }
        }
    }

    /// G8 #4: rows are never laid out below the window.
    #[test]
    fn the_palette_fits_short_windows_and_reports_how_many_rows_it_shows() {
        for (w, h, s) in [
            (1000.0f32, 200.0f32, 1.0f32),
            (800.0, 300.0, 2.0),
            (360.0, 247.0, 1.0),
            (1280.0, 800.0, 1.0),
            (300.0, 60.0, 1.0),
        ] {
            let win = Rect::new(0.0, 0.0, w, h);
            for n in [0usize, 1, 5, 30] {
                let g = palette(win, s, n);
                let inside = |r: &Rect| {
                    r.x >= 0.0 && r.y >= 0.0 && r.x + r.w <= w + 0.5 && r.y + r.h <= h + 0.5
                };
                assert!(inside(&g.panel), "{w}x{h}@{s} n={n}: {:?}", g.panel);
                assert!(
                    g.items.iter().all(inside),
                    "{w}x{h}@{s} n={n}: a row leaves the window"
                );
                assert!(
                    g.items.iter().all(|r| contains(&g.panel, r.x, r.y)),
                    "rows are inside the box"
                );
                assert!(g.items.len() <= palette_capacity(win, s) && g.items.len() <= n);
            }
        }
        // An ordinary window is unchanged: the full twelve rows below the usual top.
        let g = palette(Rect::new(0.0, 0.0, 1280.0, 800.0), 1.0, 30);
        assert_eq!((g.items.len(), g.panel.y), (PALETTE_VISIBLE, 80.0));
        // A short one scrolls by what it shows, not by twelve.
        assert!(palette_capacity(Rect::new(0.0, 0.0, 1000.0, 300.0), 1.0) < PALETTE_VISIBLE);
    }

    #[test]
    fn the_tui_button_sits_left_of_the_toggles_and_is_shed_in_narrow_windows() {
        let wide = compute(&input(1600.0, 1000.0), None);
        assert!(wide.mast_tui.w > 0.0 && wide.mast_tui.x + wide.mast_tui.w <= wide.mast_sidebar.x);
        for w in [360.0, 600.0, 699.0] {
            assert_eq!(
                compute(&input(w, 600.0), None).mast_tui.w,
                0.0,
                "shed at {w}"
            );
        }
        assert!(compute(&input(700.0, 600.0), None).mast_tui.w > 0.0);
    }

    #[test]
    fn palette_is_centered_and_bounded() {
        let g = palette(Rect::new(0.0, 0.0, 1000.0, 800.0), 1.0, 30);
        assert_eq!(g.items.len(), PALETTE_VISIBLE);
        assert_eq!(g.panel.x, (1000.0 - PALETTE_W) / 2.0);
        assert!(g.items.iter().all(|r| contains(&g.panel, r.x, r.y)));
    }
}
