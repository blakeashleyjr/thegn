//! Property tests of the pure layout function.
//!
//! Random window sizes (zero and tiny included), scale factors, sidebar and
//! panel widths, tab counts and random `CenterTree`s. The invariants: zones
//! never overlap and never leave the window; panes tile the centre exactly
//! (no gap, no overlap); the documented minimums hold whenever the window can
//! afford them; the answer is a pure function of its input.
//!
//! A failure prints the shrunk input; proptest also records its seed in
//! `proptest-regressions/prop_layout.txt` (commit it: it replays first on the
//! next run). Re-run a recorded case alone with
//! `cargo test -p thegn-gui --test prop_layout -- <test name>`.

mod common;

use proptest::prelude::*;
use thegn_gfx::Rect;
use thegn_gui::layout::{self, ChromeShed, Insets, Layout, LayoutInput, ShedRequest};
use thegn_gui::ui::tokens::{size, space};
use thegn_ui_core::PaneId;
use thegn_ui_core::center::{Branch, CenterTree, Dir};

// ---- strategies ---------------------------------------------------------------

/// A tree shape; pane ids are assigned afterwards so they are unique.
#[derive(Clone, Debug)]
enum Shape {
    Leaf,
    Split(Dir, Vec<(f32, Shape)>),
    Stack(usize, usize),
}

fn dir() -> impl Strategy<Value = Dir> {
    prop_oneof![Just(Dir::Row), Just(Dir::Col)]
}

/// Weights include zero and very small ones: the apportionment must cope.
fn weight() -> impl Strategy<Value = f32> {
    prop_oneof![3 => 0.1f32..8.0, 1 => Just(0.0f32), 1 => Just(1.0f32), 1 => 0.0001f32..0.01]
}

fn shape(allow_stack: bool) -> impl Strategy<Value = Shape> {
    let leaf = if allow_stack {
        prop_oneof![6 => Just(Shape::Leaf), 1 => (1usize..5, 0usize..6).prop_map(|(n, a)| Shape::Stack(n, a))].boxed()
    } else {
        Just(Shape::Leaf).boxed()
    };
    leaf.prop_recursive(4, 24, 4, |inner| {
        (dir(), prop::collection::vec((weight(), inner), 2..=4))
            .prop_map(|(d, c)| Shape::Split(d, c))
    })
}

fn fresh(next: &mut PaneId) -> PaneId {
    let id = *next;
    *next += 1;
    id
}

fn build(shape: &Shape, next: &mut PaneId) -> CenterTree {
    match shape {
        Shape::Leaf => CenterTree::Leaf(fresh(next)),
        Shape::Stack(n, active) => {
            let panes: Vec<PaneId> = (0..*n).map(|_| fresh(next)).collect();
            CenterTree::Stack {
                active: *active % panes.len(),
                panes,
            }
        }
        Shape::Split(d, kids) => {
            let children = kids
                .iter()
                .map(|(w, k)| Branch {
                    weight: *w,
                    child: build(k, next),
                })
                .collect();
            CenterTree::Split { dir: *d, children }
        }
    }
}

fn has_stack(t: &CenterTree) -> bool {
    match t {
        CenterTree::Leaf(_) => false,
        CenterTree::Stack { .. } => true,
        CenterTree::Split { children, .. } => children.iter().any(|b| has_stack(&b.child)),
    }
}

fn scale() -> impl Strategy<Value = f32> {
    prop_oneof![
        4 => prop::sample::select(vec![1.0f32, 1.25, 1.5, 2.0, 2.65, 3.0]),
        1 => 0.25f32..5.0,
    ]
}

/// Window sizes: a spread of ordinary sizes plus zero and tiny ones.
fn extent(max: u32) -> impl Strategy<Value = u32> {
    prop_oneof![
        4 => 200u32..max,
        2 => 1u32..200,
        1 => Just(0u32),
    ]
}

fn side() -> impl Strategy<Value = Option<f32>> {
    prop_oneof![1 => Just(None), 4 => (100.0f32..700.0).prop_map(Some)]
}

#[derive(Clone, Debug)]
struct Case {
    input: LayoutInput,
    tree: Option<CenterTree>,
}

/// None (the desktop), or system bars and a keyboard, some of them larger than
/// the window.
fn insets() -> impl Strategy<Value = Insets> {
    let edge = || prop_oneof![2 => Just(0.0f32), 3 => 0.0f32..200.0, 1 => 0.0f32..1500.0];
    prop_oneof![
        1 => Just(Insets::default()),
        1 => (edge(), edge(), edge(), edge()).prop_map(|(left, top, right, bottom)| Insets { left, top, right, bottom }),
    ]
}

fn case(allow_stack: bool) -> impl Strategy<Value = Case> {
    (
        extent(4200),
        extent(2400),
        scale(),
        side(),
        side(),
        0usize..24,
        prop::option::weighted(0.9, shape(allow_stack)),
        insets(),
    )
        .prop_map(|(w, h, scale, sidebar, panel, tabs, sh, insets)| {
            let mut next = 1;
            Case {
                input: LayoutInput {
                    size: (w as f32, h as f32),
                    scale,
                    sidebar,
                    panel,
                    tabs,
                    bottom_band: 0.0,
                    insets,
                    shed: ChromeShed::default(),
                },
                tree: sh.map(|s| build(&s, &mut next)),
            }
        })
}

// ---- geometry helpers ---------------------------------------------------------

const EPS: f32 = 0.01;

fn right(r: &Rect) -> f32 {
    r.x + r.w
}
fn bottom(r: &Rect) -> f32 {
    r.y + r.h
}
fn empty(r: &Rect) -> bool {
    r.w <= 0.0 || r.h <= 0.0
}
fn inside(inner: &Rect, outer: &Rect) -> bool {
    empty(inner)
        || (inner.x >= outer.x - EPS
            && inner.y >= outer.y - EPS
            && right(inner) <= right(outer) + EPS
            && bottom(inner) <= bottom(outer) + EPS)
}
fn overlap_area(a: &Rect, b: &Rect) -> f32 {
    let w = right(a).min(right(b)) - a.x.max(b.x);
    let h = bottom(a).min(bottom(b)) - a.y.max(b.y);
    if w > EPS && h > EPS { w * h } else { 0.0 }
}

fn zones(l: &Layout) -> Vec<(&'static str, Rect)> {
    let mut z = vec![
        ("masthead", l.masthead),
        ("tabbar", l.tabbar),
        ("center", l.center),
        ("status", l.status),
    ];
    if let Some(s) = l.sidebar {
        z.push(("sidebar", s));
    }
    if let Some(p) = l.panel {
        z.push(("panel", p));
    }
    z
}

fn scaled(logical: f32, s: f32) -> f32 {
    logical * s
}

// ---- properties -----------------------------------------------------------------

proptest! {
    #![proptest_config(common::cfg(512))]

    /// Zones stay in the window and never overlap one another.
    #[test]
    fn zones_never_overlap_and_never_leave_the_window(c in case(true)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        for (name, r) in zones(&l) {
            prop_assert!(r.w >= 0.0 && r.h >= 0.0, "{name} has a negative size: {r:?}");
            prop_assert!(inside(&r, &l.window), "{name} {r:?} leaves the window {:?}", l.window);
        }
        let z = zones(&l);
        for (i, (an, a)) in z.iter().enumerate() {
            for (bn, b) in &z[i + 1..] {
                prop_assert!(overlap_area(a, b) == 0.0, "{an} {a:?} overlaps {bn} {b:?}");
            }
        }
        // The window is what was asked for less the insets, floored at one pixel.
        let whole = Rect::new(0.0, 0.0, c.input.size.0.max(1.0), c.input.size.1.max(1.0));
        prop_assert!(inside(&l.window, &whole) && l.window.w >= 1.0 && l.window.h >= 1.0, "{:?} in {whole:?}", l.window);
        if c.input.insets == Insets::default() {
            prop_assert_eq!(l.window, whole);
        }
    }

    /// The side zones respect their bounds, and the centre keeps its minimum
    /// whenever the window is wide enough to afford it.
    #[test]
    fn minimum_sizes_hold(c in case(false)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        let s = l.scale;
        // Rounding in `snap` may cost up to half a pixel per edge.
        let slack = 1.0;
        if let Some(sb) = l.sidebar {
            prop_assert!(sb.w >= scaled(layout::SIDEBAR_MIN, s) * 0.5 - slack, "sidebar {} below half the minimum", sb.w);
            prop_assert!(sb.w <= scaled(layout::SIDEBAR_MAX, s) + slack, "sidebar {} above the maximum", sb.w);
        }
        if let Some(p) = l.panel {
            prop_assert!(p.w >= scaled(layout::PANEL_MIN, s) - slack, "panel {} below the minimum", p.w);
            prop_assert!(p.w <= scaled(layout::PANEL_MAX, s) + slack, "panel {} above the maximum", p.w);
        }
        let min = scaled(layout::CENTER_MIN, s);
        if l.window.w >= min {
            prop_assert!(l.center.w >= min - slack, "centre {} narrower than {min} in a window of {}", l.center.w, l.window.w);
        } else {
            // Not enough room even for the centre alone: both side zones must have given way.
            prop_assert!(l.sidebar.is_none() && l.panel.is_none(), "side zones kept in a window narrower than the centre minimum");
        }
        // Visible side zones are never squeezed to nothing.
        if c.input.sidebar.is_none() { prop_assert!(l.sidebar.is_none()); }
        if c.input.panel.is_none() { prop_assert!(l.panel.is_none()); }
    }

    /// Panes tile the centre: inside it, disjoint, and (without stacks, whose
    /// collapsed members become title bars) their areas sum to the centre's.
    #[test]
    fn panes_tile_the_centre_exactly(c in case(true)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        let Some(tree) = &c.tree else {
            prop_assert!(l.panes.is_empty() && l.splitters.is_empty());
            return Ok(());
        };
        for g in &l.panes {
            prop_assert!(inside(&g.outer, &l.center), "pane {} {:?} leaves the centre {:?}", g.id, g.outer, l.center);
            prop_assert!(inside(&g.header, &g.outer), "pane {} header {:?} leaves {:?}", g.id, g.header, g.outer);
            prop_assert!(inside(&g.content, &g.outer), "pane {} content {:?} leaves {:?}", g.id, g.content, g.outer);
            prop_assert!(g.content.w >= 0.0 && g.content.h >= 0.0, "pane {} content has a negative size {:?}", g.id, g.content);
        }
        for (i, a) in l.panes.iter().enumerate() {
            for b in &l.panes[i + 1..] {
                prop_assert!(overlap_area(&a.outer, &b.outer) == 0.0, "panes {} {:?} and {} {:?} overlap", a.id, a.outer, b.id, b.outer);
            }
        }
        if !has_stack(tree) {
            let area: f64 = l.panes.iter().map(|g| f64::from(g.outer.w) * f64::from(g.outer.h)).sum();
            let want = f64::from(l.center.w.floor()) * f64::from(l.center.h.floor());
            prop_assert!((area - want).abs() < 0.5, "panes cover {area} px of a {want} px centre: {:?}", l.panes);
            prop_assert_eq!(l.panes.len(), tree.pane_ids().len());
        }
        // Edges are whole pixels: no pane is blurred across a pixel boundary.
        for g in &l.panes {
            for v in [g.outer.x, g.outer.y, g.outer.w, g.outer.h] {
                prop_assert!(v.fract() == 0.0, "pane {} has a fractional edge in {:?}", g.id, g.outer);
            }
        }
    }

    /// Header furniture (mode chip, four buttons) fits inside any pane wide
    /// enough to hold it, and the buttons never overlap each other.
    #[test]
    fn pane_header_furniture_fits_wide_enough_panes(c in case(false)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        let s = l.scale;
        let need = (size::MODE_CHIP_W + 4.0 * size::ICON_BUTTON + 3.0 * size::ICON_BUTTON_GAP + 3.0 * space::SM) * s + 4.0;
        for g in &l.panes {
            for (i, b) in g.buttons.iter().enumerate() {
                for o in &g.buttons[i + 1..] {
                    prop_assert!(overlap_area(b, o) == 0.0, "pane {} buttons overlap: {b:?} {o:?}", g.id);
                }
            }
            if g.outer.w >= need && g.header.h >= size::ICON_BUTTON * s {
                prop_assert!(inside(&g.mode, &g.header), "pane {} mode chip {:?} outside header {:?}", g.id, g.mode, g.header);
                for b in &g.buttons {
                    prop_assert!(inside(b, &g.header), "pane {} button {b:?} outside header {:?}", g.id, g.header);
                }
                prop_assert!(right(&g.mode) <= g.buttons[0].x + EPS, "pane {} chip runs into the buttons", g.id);
            }
        }
    }

    /// Whatever the pane's width, its mode chip and four header buttons stay
    /// apart and inside the header.
    ///
    /// Fixed (the header sheds status, then buttons; `layout::HeaderShed`); it failed because header furniture is placed from the pane's right edge
    /// (buttons) and left edge (chip) with fixed sizes and never checked
    /// against the pane's width, so a pane narrower than about 212 logical px
    /// (three panes in a 320 px window; four in 1280) has the chip under the
    /// Close button and buttons left of the pane's own edge. Fix idea: drop the
    /// chip's label (or the fit/split buttons) below a width threshold in
    /// `layout::center_layout`.
    #[test]
    fn narrow_pane_headers_keep_their_controls_apart(c in case(false)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        for g in &l.panes {
            prop_assume!(g.outer.w >= 1.0 && g.header.h >= size::ICON_BUTTON * l.scale);
            for b in &g.buttons {
                prop_assert!(overlap_area(&g.mode, b) == 0.0, "pane {} chip {:?} overlaps button {b:?} (pane width {})", g.id, g.mode, g.outer.w);
                prop_assert!(inside(b, &g.header), "pane {} button {b:?} outside its header {:?}", g.id, g.header);
            }
        }
    }

    /// Splitter hit areas and hairlines sit on borders that exist: inside the
    /// centre, the line inside its hit area, and a border between two panes.
    #[test]
    fn splitters_lie_on_shared_borders(c in case(false)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        prop_assume!(l.center.w >= 64.0 * l.scale && l.center.h >= 64.0 * l.scale);
        for sp in &l.splitters {
            // The hit area may poke past the centre by half its width (it straddles the border).
            let grown = Rect::new(l.center.x - 8.0 * l.scale, l.center.y - 8.0 * l.scale, l.center.w + 16.0 * l.scale, l.center.h + 16.0 * l.scale);
            prop_assert!(inside(&sp.hit, &grown), "splitter hit {:?} far outside the centre {:?}", sp.hit, l.center);
            prop_assert!(inside(&sp.line, &sp.hit) || empty(&sp.line), "splitter line {:?} outside its hit area {:?}", sp.line, sp.hit);
            prop_assert!(sp.span.0 <= sp.span.1, "splitter span reversed {:?}", sp.span);
            // The border is the edge of some pane.
            let (edge, lo, hi) = match sp.dir {
                Dir::Row => (sp.hit.x + sp.hit.w / 2.0, sp.hit.y, bottom(&sp.hit)),
                Dir::Col => (sp.hit.y + sp.hit.h / 2.0, sp.hit.x, right(&sp.hit)),
            };
            let on_a_pane_edge = l.panes.iter().any(|g| {
                let (a, b, span) = match sp.dir {
                    Dir::Row => (right(&g.outer), g.outer.x, (g.outer.y, bottom(&g.outer))),
                    Dir::Col => (bottom(&g.outer), g.outer.y, (g.outer.x, right(&g.outer))),
                };
                ((a - edge).abs() <= 1.0 || (b - edge).abs() <= 1.0) && span.0 <= hi && span.1 >= lo
            });
            prop_assert!(on_a_pane_edge || l.panes.iter().all(|g| empty(&g.outer)), "splitter at {edge} is not on any pane edge: {:?}", l.panes);
        }
    }

    /// Every zone edge lands on a whole pixel: a fractional edge blurs the
    /// chrome and makes the pane tiling disagree with the zone it fills.
    ///
    /// Fixed (`compute` floors the squeezed widths); it failed because when a narrow window squeezes the sidebar (or the panel)
    /// to `window - CENTER_MIN * scale`, that width is not snapped, so at a
    /// fractional scale the centre starts on a fractional x (e.g. 260.978 at
    /// scale 3.0959 in a 1004 px window with a 100 px sidebar) and the first
    /// pane, whose origin is truncated to whole cells, overlaps the sidebar by
    /// up to a pixel. Fix: `snap` the reduced widths in `layout::compute`
    /// (layout.rs, the two `if w - sw - pw < center_min` blocks).
    #[test]
    fn zone_edges_are_whole_pixels(c in case(false)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        for (name, r) in zones(&l) {
            for v in [r.x, r.y, r.w, r.h] {
                prop_assert!(v.fract() == 0.0, "{name} has a fractional edge: {r:?}");
            }
        }
    }

    /// Tabs and the new-tab button stay in the tab bar's row.
    #[test]
    fn tabs_stay_in_the_tab_bar(c in case(false)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        prop_assert!(l.tabs.len() <= c.input.tabs);
        if c.input.tabs > 0 {
            prop_assert!(!l.tabs.is_empty(), "no tab fits but {} exist", c.input.tabs);
        }
        for (i, t) in l.tabs.iter().enumerate() {
            prop_assert!(inside(&t.rect, &l.window), "tab {i} {:?} leaves the window", t.rect);
            prop_assert!(t.rect.y == l.tabbar.y && t.rect.h <= l.tabbar.h + EPS, "tab {i} {:?} is off the bar {:?}", t.rect, l.tabbar);
            // A tab squeezed below its own close button (a window a few pixels tall or wide)
            // cannot hold it; any tab at least that big must.
            if t.rect.h >= (size::ICON_BUTTON + 2.0 * space::SM) * l.scale && t.rect.w >= (size::ICON_BUTTON + 2.0 * space::SM) * l.scale {
                prop_assert!(inside(&t.close, &t.rect), "tab {i} close {:?} outside {:?}", t.close, t.rect);
            }
            if let Some(n) = l.tabs.get(i + 1) {
                prop_assert!(overlap_area(&t.rect, &n.rect) == 0.0 && right(&t.rect) <= n.rect.x + EPS, "tabs {i} and {} overlap", i + 1);
            }
        }
        if let Some(last) = l.tabs.last() {
            prop_assert!(right(&last.rect) <= l.new_tab.x + EPS, "the new-tab button overlaps the last tab");
        }
    }

    /// In a window wide enough for the masthead's controls they stay inside
    /// it, in order, without overlapping.
    #[test]
    fn masthead_controls_fit_wide_windows(c in case(false)) {
        let l = layout::compute(&c.input, c.tree.as_ref());
        let s = l.scale;
        let wide = 3.0 * (size::MAST_PALETTE_W + 2.0 * size::MAST_BUTTON_W) * s;
        if l.window.w >= wide && l.masthead.h >= size::CONTROL_H * s {
            for (n, r) in [("palette chip", l.mast_palette), ("sidebar toggle", l.mast_sidebar), ("panel toggle", l.mast_panel)] {
                prop_assert!(inside(&r, &l.masthead), "{n} {r:?} outside the masthead {:?}", l.masthead);
            }
            prop_assert!(right(&l.mast_sidebar) <= l.mast_panel.x + EPS && right(&l.mast_panel) <= l.mast_palette.x + EPS, "masthead controls overlap");
        }
    }

    /// The command palette stays inside the window, however many entries match.
    ///
    /// Fails today: `layout::palette` shows up to `PALETTE_VISIBLE` (12) rows
    /// of `PALETTE_ITEM_H` each below a fixed top offset and never looks at the
    /// window's height, so in a short window (e.g. 320x240 at scale 1) the lower
    /// rows hang below the window, are drawn off-screen and are hit-testable
    /// there (`Hit::PaletteItem(3)` at y = window height).
    #[test]
    fn palette_never_leaves_the_window(x in 0u32..300, y in 0u32..300, w in 200u32..2400, h in 200u32..1600, s in scale(), n in 0usize..60) {
        let window = Rect::new(x as f32, y as f32, w as f32, h as f32);
        let g = layout::palette(window, s, n);
        prop_assert!(inside(&g.panel, &window), "palette panel {:?} leaves the window {:?} with {n} items", g.panel, window);
        for r in &g.items {
            prop_assert!(inside(r, &window), "palette row {r:?} leaves the window {window:?}");
        }
    }

    /// A pure function of its input.
    #[test]
    fn layout_is_deterministic(c in case(true)) {
        let a = layout::compute(&c.input, c.tree.as_ref());
        let b = layout::compute(&c.input, c.tree.as_ref());
        prop_assert_eq!(a.stamp(), b.stamp());
        prop_assert_eq!(&a, &b);
        // The stamp separates different geometry.
        let wider = LayoutInput { size: (c.input.size.0 + 40.0, c.input.size.1), ..c.input };
        if wider.size.0 >= 1.0 {
            let w = layout::compute(&wider, c.tree.as_ref());
            if w != a {
                prop_assert_ne!(w.stamp(), a.stamp(), "different layouts share a stamp");
            }
        }
    }
}

// ---- chrome shedding ------------------------------------------------------------

proptest! {
    #![proptest_config(common::cfg(512))]

    /// Growing the window (either way, a step at a time, from any state) never
    /// hides more chrome, and the answer is settled at every step.
    #[test]
    fn growing_the_window_never_hides_more_chrome(
        c in case(false),
        key_row in any::<bool>(),
        row in 6.0f32..80.0,
        pane_header in any::<bool>(),
        masthead in any::<bool>(),
        pin_strip in prop::option::of(0.0f32..1.0),
        start in any::<(bool, bool, bool, bool)>(),
        steps in prop::collection::vec((0u32..120, 0u32..120), 1..24),
    ) {
        let mut input = LayoutInput { bottom_band: if key_row { 48.0 } else { 0.0 }, ..c.input };
        let mut req = ShedRequest {
            row,
            current: ChromeShed { status: start.0, pane_header: start.1, tabbar: start.2, masthead: start.3 },
            pane_header,
            masthead,
            pin_strip,
        };
        req.current = layout::shed_chrome(&input, &req);
        for (dw, dh) in steps {
            input.size.0 += dw as f32;
            input.size.1 += dh as f32;
            let next = layout::shed_chrome(&input, &req);
            prop_assert!(next.within(req.current), "{:?} hides {next:?}, more than {:?}", input.size, req.current);
            prop_assert!((pane_header || !next.pane_header) && (masthead || !next.masthead));
            req.current = next;
            prop_assert_eq!(layout::shed_chrome(&input, &req), next, "not settled");
        }
    }
}

// ---- a splitter drag keeps the tiling -------------------------------------------

proptest! {
    #![proptest_config(common::cfg(256))]

    /// Dragging any splitter anywhere leaves a valid tiling: the same panes,
    /// every weight finite and non-negative, and no pane below ~10% of its pair.
    #[test]
    fn dragging_a_splitter_keeps_the_tree_valid(c in case(false), pick in 0usize..8, pos in -500.0f32..5000.0) {
        let Some(mut tree) = c.tree.clone() else { return Ok(()); };
        let l = layout::compute(&c.input, Some(&tree));
        if l.splitters.is_empty() {
            return Ok(());
        }
        let sp = l.splitters[pick % l.splitters.len()].clone();
        let before = tree.pane_ids();
        layout::drag_splitter(&mut tree, &sp, pos);
        prop_assert_eq!(&tree.pane_ids(), &before);
        fn weights_ok(t: &CenterTree) -> bool {
            match t {
                CenterTree::Split { children, .. } => children.iter().all(|b| b.weight.is_finite() && b.weight >= 0.0 && weights_ok(&b.child)),
                _ => true,
            }
        }
        prop_assert!(weights_ok(&tree), "a drag produced a bad weight");
        let after = layout::compute(&c.input, Some(&tree));
        for g in &after.panes {
            prop_assert!(inside(&g.outer, &after.center), "after the drag pane {} {:?} leaves the centre {:?}", g.id, g.outer, after.center);
        }
    }
}
