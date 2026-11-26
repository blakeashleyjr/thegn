use super::*;
use crate::app::{Effect, UiEvent};
mod golden;
use crate::actions::UiAction;
use crate::demo;
use crate::net::{NetCmd, NetEvent};
use thegn_gfx::{CosmicText, FontFamily};
use thegn_ui_core::render_plan::{RenderPlan, plan};

struct Rig {
    app: App,
    view: View,
    text: CosmicText,
    atlas: GlyphAtlas,
    scene: Scene,
}

impl Rig {
    fn new() -> Self {
        Self::sized(1600, 1000, 1.0)
    }

    fn sized(width: u32, height: u32, scale: f32) -> Self {
        let mut text = CosmicText::new();
        let mut app = App::new(Theme::default(), true);
        let mut view = View::new(scale, &app.theme);
        view.set_trace(true);
        let cell = view.cell_size(&mut text);
        app.update(UiEvent::ScaleFactor(scale));
        app.update(UiEvent::Resized { width, height });
        app.update(UiEvent::CellSize {
            w: cell.0,
            h: cell.1,
        });
        app.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
        app.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
        Self {
            app,
            view,
            text,
            atlas: GlyphAtlas::default(),
            scene: Scene::new(),
        }
    }

    /// Run one frame the way the shell does: plan from the app's damage.
    fn frame(&mut self) -> RenderPlan {
        self.app.update(UiEvent::PaneOutput {
            now: thegn_gfx::pacing::Instant::now(),
        });
        let (d, _) = self.app.take_damage();
        let p = if d.is_empty() {
            RenderPlan::Skip
        } else {
            plan(&d, &self.app.overlays())
        };
        let facts = StatusFacts::default();
        self.view.set_verify_memo(true);
        match &p {
            RenderPlan::Skip => {}
            RenderPlan::Full => self.view.full(
                &self.app,
                &facts,
                &mut self.text,
                &mut self.atlas,
                &mut self.scene,
            ),
            RenderPlan::Incremental {
                panes,
                bars,
                statusbar,
                sidebar,
            } => self.view.incremental(
                &self.app,
                &facts,
                panes,
                *bars,
                *statusbar,
                *sidebar,
                &mut self.text,
                &mut self.atlas,
                &mut self.scene,
            ),
        }
        p
    }

    fn gens(&self) -> Vec<(ListId, u64)> {
        self.scene
            .lists()
            .map(|(id, l)| (id, l.generation()))
            .collect()
    }

    fn act(&mut self, a: UiAction) -> Vec<Effect> {
        self.app.update(UiEvent::Action(a))
    }
}

fn changed(a: &[(ListId, u64)], b: &[(ListId, u64)]) -> Vec<ListId> {
    b.iter()
        .filter(|(id, g)| a.iter().find(|(i, _)| i == id).is_none_or(|(_, h)| h != g))
        .map(|(id, _)| *id)
        .collect()
}

#[test]
fn an_unchanged_full_frame_changes_no_list() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    assert_eq!(r.frame(), RenderPlan::Full);
    let before = r.gens();
    let shaped = r.view.stats.shaped;
    // Force another Full with nothing visibly different.
    r.app.update(UiEvent::Action(UiAction::ClosePalette)); // no-op
    r.app.update(UiEvent::Resized {
        width: 1601,
        height: 1000,
    });
    r.app.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    assert_eq!(r.frame(), RenderPlan::Full);
    assert_eq!(
        changed(&before, &r.gens()),
        Vec::<ListId>::new(),
        "zero uploads for unchanged lists"
    );
    assert_eq!(r.view.stats.shaped, shaped, "a warm frame shapes nothing");
}

#[test]
fn pane_output_rebuilds_only_that_pane() {
    let mut r = Rig::new();
    let fx = r.act(UiAction::AttachSession("build-7f3a".into()));
    let term = fx
        .iter()
        .find_map(|e| match e {
            Effect::Net(NetCmd::Attach { term, .. }) => Some(term.clone()),
            _ => None,
        })
        .unwrap();
    r.act(UiAction::SplitRight);
    assert_eq!(r.frame(), RenderPlan::Full);
    let before = r.gens();
    let built = r.view.stats.zones_built;
    term.feed(b"\x1b[32m   Compiling\x1b[0m thegn-gui\r\n");
    term.mark_dirty();
    let p = r.frame();
    assert_eq!(
        p,
        RenderPlan::Incremental {
            panes: vec![1],
            bars: false,
            statusbar: false,
            sidebar: false
        }
    );
    assert_eq!(
        changed(&before, &r.gens()),
        vec![pane_list(1)],
        "only pane 1's list changed"
    );
    assert_eq!(
        r.view.stats.zones_built, built,
        "no chrome zone was even rebuilt"
    );
    // Nothing more to do: the next wake is a Skip.
    assert_eq!(r.frame(), RenderPlan::Skip);
}

#[test]
fn sidebar_touchpad_scroll_moves_the_list_transform_only() {
    let mut r = Rig::new();
    r.app.update(UiEvent::Resized {
        width: 1600,
        height: 260,
    });
    assert_eq!(r.frame(), RenderPlan::Full);
    let side = r.app.layout().sidebar.unwrap();
    r.app.update(UiEvent::PointerMoved {
        x: side.x + 40.0,
        y: side.y + side.h - 10.0,
    });
    r.frame();
    let before = r.gens();
    let t0 = r.scene.list(ids::SIDEBAR_ROWS).unwrap().translate;
    r.app.update(UiEvent::Wheel {
        dx: 0.0,
        dy: -12.0,
        pixels: true,
    });
    assert!(matches!(
        r.frame(),
        RenderPlan::Incremental { sidebar: true, .. }
    ));
    let t1 = r.scene.list(ids::SIDEBAR_ROWS).unwrap().translate;
    assert_eq!(t1[1], t0[1] - 12.0);
    // Same instances, new transform: no row or frame list re-uploads (the
    // scrollbar thumb is its own one-quad list).
    let ch = changed(&before, &r.gens());
    assert!(ch.iter().all(|id| *id == ids::SIDEBAR_BAR), "{ch:?}");
}

#[test]
fn hidden_tabs_drop_their_lists_and_rebuild_whole_when_shown() {
    let mut r = Rig::new();
    let fx = r.act(UiAction::AttachSession("build-7f3a".into()));
    if let Some(Effect::Net(NetCmd::Attach { term, .. })) = fx.first() {
        term.feed(b"compiling");
    }
    r.frame();
    assert!(r.scene.list(pane_list(1)).is_some());
    r.act(UiAction::AttachSession("agent-2c91".into()));
    r.frame();
    assert!(r.scene.list(pane_list(1)).is_none(), "tab 1 is hidden");
    assert!(r.scene.list(pane_list(2)).is_some());
    r.act(UiAction::SwitchTab(0));
    assert_eq!(r.frame(), RenderPlan::Full);
    let l = r.scene.list(pane_list(1)).unwrap();
    assert!(
        l.cell_glyphs().iter().any(|g| !g.is_empty()),
        "pane 1 was redrawn whole"
    );
}

#[test]
fn every_zone_is_clipped_to_its_rect_and_the_palette_draws_on_top() {
    let mut r = Rig::new();
    r.act(UiAction::OpenPalette);
    assert_eq!(r.frame(), RenderPlan::Full);
    let order = r.scene.draw_order();
    assert_eq!(order.last(), Some(&ids::PALETTE));
    for id in [ids::MASTHEAD, ids::TABBAR, ids::STATUS, ids::CENTER] {
        assert!(r.scene.list(id).unwrap().clip.is_some(), "{id:?}");
    }
    r.act(UiAction::ClosePalette);
    r.frame();
    assert!(r.scene.list(ids::PALETTE).is_none());
}

#[test]
fn a_theme_switch_recolours_panes_and_chrome() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("top-a1b2".into()));
    r.frame();
    let before = r.gens();
    r.act(UiAction::SetTheme("nord".into()));
    assert_eq!(r.frame(), RenderPlan::Full);
    let ch = changed(&before, &r.gens());
    assert!(
        ch.contains(&pane_list(1)) && ch.contains(&ids::MASTHEAD),
        "{ch:?}"
    );
}

#[test]
fn an_observer_grid_wider_than_its_pane_is_anchored_top_left() {
    let mut r = Rig::new();
    r.app.update(UiEvent::Resized {
        width: 900,
        height: 700,
    });
    let fx = r.act(UiAction::AttachSession("build-7f3a".into()));
    if let Some(Effect::Net(NetCmd::Attach { term, .. })) = fx.first() {
        term.feed(b"$ cargo build --release");
    }
    r.frame();
    let g = r.app.layout().panes[0];
    let cols = r.app.panes[&g.id].term.size().1;
    assert!(
        f32::from(cols) * r.app.cell.0 > g.content.w,
        "the PTY is wider than the pane"
    );
    let l = r.scene.list(pane_list(g.id)).unwrap();
    let clip = l.clip.unwrap();
    assert_eq!((clip.x, clip.y), (g.content.x, g.content.y));
    assert_eq!(clip.w, g.content.w, "clipped on the right only");
    let first = l
        .cell_glyphs()
        .iter()
        .filter(|q| !q.is_empty())
        .map(|q| q.col())
        .min();
    assert_eq!(first, Some(0), "row 0 starts at the left edge");
}

#[test]
fn the_empty_state_fits_a_narrow_center() {
    let mut r = Rig::new();
    for w in [700u32, 1000, 1600] {
        r.app.update(UiEvent::Resized {
            width: w,
            height: 700,
        });
        r.frame();
        let center = r.app.layout().center;
        let l = r.scene.list(ids::CENTER).unwrap();
        for g in l.glyphs().iter().filter(|g| !g.is_empty()) {
            assert!(
                g.rect[0] >= center.x && g.rect[0] + g.rect[2] <= center.x + center.w + 0.5,
                "w={w}: {:?}",
                g.rect
            );
        }
    }
}

#[test]
fn fit_to_pane_shrinks_an_observer_font_until_the_grid_fits() {
    let mut r = Rig::new();
    r.app.update(UiEvent::Resized {
        width: 900,
        height: 700,
    });
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    let g = r.app.layout().panes[0];
    let base = (MONO_PX * 1.0).round();
    let px = r.view.pane_font_px(g.id).unwrap();
    assert!(px < base && px >= FIT_FLOOR_PX, "{px}");
    let l = r.scene.list(pane_list(g.id)).unwrap();
    let clip = l.clip.unwrap();
    assert!(clip.w < g.content.w + 0.5 && clip.h <= g.content.h + 0.5);
    // The whole grid fits: the clip is the grid itself.
    let (rows, cols) = r.app.panes[&g.id].term.size();
    let pv_cell = (clip.w / f32::from(cols), clip.h / f32::from(rows));
    assert!(pv_cell.0 >= 1.0 && pv_cell.1 >= 1.0);
    // Toggle off: full size again (clipped), and the size is remembered free.
    r.act(UiAction::ToggleFit);
    r.frame();
    assert_eq!(r.view.pane_font_px(g.id), Some(base));
    r.act(UiAction::ToggleFit);
    r.frame();
    assert_eq!(r.view.pane_font_px(g.id), Some(px));
}

/// Browser round: a 100x30 observer fitted to a short pane shrank to 39% (rows
/// and columns both had to fit). Width alone decides now, with a readable floor.
#[test]
fn observer_fit_follows_the_width_and_keeps_a_readable_floor() {
    let mut r = Rig::sized(1400, 420, 1.0);
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    let g = r.app.layout().panes[0];
    let base = (MONO_PX * 1.0).round();
    let px = r.view.pane_font_px(g.id).expect("drawn");
    let (rows, cols) = r.app.panes[&g.id].term.size();
    assert!(px >= FIT_FLOOR_PX && px <= base, "{px}");
    // The pane is far shorter than 30 rows need, which used to drive the size down.
    let cell_h = r.view.cell_size(&mut r.text).1;
    assert!(
        f32::from(rows) * cell_h > g.content.h,
        "the grid is taller than the pane (rows {rows})"
    );
    assert!(
        px / base >= 0.6,
        "fitted at {px} of {base}: height must not shrink the font"
    );
    // And the width does fit (or the floor was reached and the grid is clipped).
    let clip = r.scene.list(pane_list(g.id)).unwrap().clip.unwrap();
    let cell_w = clip.w / f32::from(cols);
    assert!(clip.w <= g.content.w + 0.5 && cell_w >= 1.0);
    assert!(
        clip.h <= g.content.h + 0.5,
        "rows past the pane are clipped, not squeezed in"
    );
}

#[test]
fn zooming_out_and_back_leaves_the_terminal_cell_metrics_identical() {
    let mut r = Rig::new();
    let base = r.view.cell_size(&mut r.text);
    // A frame caches the UI (Sans) metrics at 13 px, then zoom out to 13 px.
    r.frame();
    r.view.set_font_px(&mut r.text, 13.0);
    let zoomed = r.view.cell_size(&mut r.text);
    let mut fresh = View::new(1.0, &r.app.theme);
    fresh.set_font_px(&mut r.text, 13.0);
    assert_eq!(
        zoomed,
        fresh.cell_size(&mut r.text),
        "13 px terminal cells come from the Mono face"
    );
    r.view.set_font_px(&mut r.text, MONO_PX);
    assert_eq!(r.view.cell_size(&mut r.text), base);
    // The terminal cell is the monospace advance, never the proportional one.
    let sans = r.text.metrics(&TextStyle::new(FontFamily::Sans, 13.0));
    let mono = r.text.metrics(&TextStyle::new(FontFamily::Mono, 13.0));
    assert_eq!(zoomed.0, mono.cell_advance.round());
    assert_ne!(zoomed.0, sans.cell_advance.round());
}

#[test]
fn hovering_a_tab_rebuilds_exactly_the_tab_bar() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.act(UiAction::AttachSession("agent-2c91".into()));
    r.frame();
    let (before, built) = (r.gens(), r.view.stats.zones_built);
    // Tab 0 is inactive now, so hovering it washes it.
    let tab = r.app.layout().tabs[0].rect;
    r.app.update(UiEvent::PointerMoved {
        x: tab.x + 10.0,
        y: tab.y + 10.0,
    });
    assert_eq!(r.app.hover, Hit::Tab(0));
    r.frame();
    assert_eq!(
        r.view.stats.zones_built - built,
        1,
        "one zone rebuilt, not eleven"
    );
    assert_eq!(
        changed(&before, &r.gens()),
        vec![ids::TABBAR],
        "and only its list uploads"
    );
    // Moving to a pane header button rebuilds the center and the tab bar (hover left it).
    let g = r.app.layout().panes[0];
    let (before, built) = (r.gens(), r.view.stats.zones_built);
    r.app.update(UiEvent::PointerMoved {
        x: g.buttons[1].x + 4.0,
        y: g.buttons[1].y + 4.0,
    });
    r.frame();
    assert_eq!(r.view.stats.zones_built - built, 2);
    let mut ch = changed(&before, &r.gens());
    ch.sort();
    assert_eq!(ch, vec![ids::TABBAR, ids::CENTER]);
}

#[test]
fn a_full_frame_with_nothing_new_builds_no_zone_at_all() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    let built = r.view.stats.zones_built;
    r.app.update(UiEvent::Resized {
        width: 1601,
        height: 1000,
    });
    r.app.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    assert_eq!(r.frame(), RenderPlan::Full);
    assert_eq!(r.view.stats.zones_built, built, "every zone memoised");
    assert!(r.view.stats.zones_skipped > 0);
}

#[test]
fn the_sidebar_builds_only_rows_near_the_viewport_and_scrolls_by_transform() {
    let mut r = Rig::new();
    r.app.update(UiEvent::Resized {
        width: 1600,
        height: 220,
    });
    r.frame();
    let side = r.app.layout().sidebar.unwrap();
    let list = crate::layout::sidebar_list(side, 1.0);
    let (rects, total) = crate::layout::sidebar_rows(&r.app.rows, side, 1.0);
    assert!(
        total > list.h * 2.0,
        "the demo roster overflows a short window"
    );
    // Rows far below the viewport are not in the list: only built rows have glyphs.
    let rows_list = r.scene.list(ids::SIDEBAR_ROWS).unwrap();
    let lowest = rows_list
        .glyphs()
        .iter()
        .filter(|g| !g.is_empty())
        .map(|g| g.rect[1])
        .fold(0.0, f32::max);
    assert!(
        lowest < list.y + list.h * 2.0,
        "built {lowest} for a viewport ending at {}",
        list.y + list.h
    );
    assert!(
        rects.last().unwrap().y > lowest,
        "the last row was not built"
    );
    // Wheel within the window: no row is rebuilt.
    r.app.update(UiEvent::PointerMoved {
        x: side.x + 40.0,
        y: side.y + 60.0,
    });
    r.frame();
    let built = r.view.stats.zones_built;
    r.app.update(UiEvent::Wheel {
        dx: 0.0,
        dy: -20.0,
        pixels: true,
    });
    r.frame();
    assert!(
        r.view.stats.zones_built - built <= 1,
        "only the scrollbar thumb is rebuilt"
    );
}

#[test]
fn the_live_hit_map_and_the_throwaway_one_are_the_same_map() {
    for (w, h, scale, open_palette, attach) in [
        (1600, 1000, 1.0, false, false),
        (1600, 1000, 1.0, false, true),
        (900, 700, 1.0, true, true),
        (1920, 1080, 2.65, false, true),
        (700, 500, 1.0, false, true),
    ] {
        let mut r = Rig::sized(w, h, scale);
        if attach {
            r.act(UiAction::AttachSession("build-7f3a".into()));
            r.act(UiAction::SplitRight);
        }
        if open_palette {
            r.act(UiAction::OpenPalette);
        }
        r.frame();
        let live = r.view.hit_map().lock().clone();
        let dry = View::dry_hit_map(&r.app);
        for id in ids::ALL {
            let ListId::Zone(n) = id else { continue };
            let (a, b) = (live.zone(n), dry.zone(n));
            assert_eq!(
                a.map(|z| &z.regions),
                b.map(|z| &z.regions),
                "{w}x{h}@{scale} palette={open_palette}: zone {id:?}"
            );
        }
        assert_eq!(live.modal(), dry.modal());
        // And what the app resolves is the same either way.
        for (x, y) in [
            (5.0, 5.0),
            (w as f32 / 2.0, 20.0),
            (w as f32 / 2.0, h as f32 / 2.0),
            (50.0, 100.0),
        ] {
            let from_live = match live.probe(x, y) {
                crate::ui::hit_map::Probe::Hit(g) => g.hit,
                crate::ui::hit_map::Probe::Outside => Hit::PaletteOutside,
                crate::ui::hit_map::Probe::Miss => Hit::None,
            };
            assert_eq!(crate::hit::probe(&r.app, x, y).0, from_live, "({x},{y})");
        }
    }
}

#[test]
fn the_palette_is_a_modal_layer_and_the_panes_underneath_stay_unreachable() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.act(UiAction::OpenPalette);
    r.frame();
    assert_eq!(r.view.hit_map().lock().modal(), Some(ids::PALETTE_ZONE));
    let g = r.app.palette_geom().unwrap();
    assert_eq!(
        crate::hit::probe(&r.app, g.items[0].x + 4.0, g.items[0].y + 4.0).0,
        Hit::PaletteItem(0)
    );
    assert_eq!(
        crate::hit::probe(&r.app, 5.0, 5.0).0,
        Hit::PaletteOutside,
        "a click outside dismisses"
    );
    r.act(UiAction::ClosePalette);
    r.frame();
    assert_eq!(r.view.hit_map().lock().modal(), None);
    assert!(r.view.hit_map().lock().zone(ids::PALETTE_ZONE).is_none());
}

#[test]
fn the_status_bar_does_not_allocate_when_unchanged_and_digit_changes_shape_nothing() {
    use crate::ui::alloc_probe::count;
    use crate::ui::hit_map::SharedHitMap;
    use crate::ui::painter::Interaction;
    use crate::ui::tokens::Tokens;
    use crate::ui::zone::{BuildCx, Engine};
    use std::collections::HashMap;

    let mut text = CosmicText::new();
    let mut atlas = GlyphAtlas::default();
    let mut scene = Scene::new();
    let mut app = App::new(Theme::default(), true);
    app.update(UiEvent::Resized {
        width: 1200,
        height: 800,
    });
    let layout = app.layout();
    let tokens = Tokens::new(1.0, &app.theme);
    let (ix, panes) = (Interaction::default(), HashMap::new());
    let mut engine = Engine::new(SharedHitMap::new());
    let mut zone = statusbar::StatusBar::new(true);
    let mut facts = StatusFacts {
        backend: "Vulkan".into(),
        present: "Mailbox".into(),
        latency: "low".into(),
        refresh_hz: 144.0,
        cpu_p50_ms: 0.42,
        cpu_p99_ms: 1.37,
        cpu_samples: 240,
        presented: 1_234_567_890,
        skipped: 987_654_321,
        last_draws: 9,
        last_bytes: 4096,
        ..StatusFacts::default()
    };
    let mut run = |engine: &mut Engine, facts: &StatusFacts| {
        let cx = BuildCx {
            app: &app,
            layout: &layout,
            facts,
            tokens: &tokens,
            ix: &ix,
            panes: &panes,
            base_px: 14.0,
            tooltip: None,
        };
        engine.begin(&text, &atlas, 0);
        engine.run(&mut zone, &cx, &mut text, &mut atlas, &mut scene);
    };
    run(&mut engine, &facts);
    let (built, misses) = (engine.built, engine.cache.misses);
    let allocs = count(|| run(&mut engine, &facts));
    assert_eq!(engine.built, built, "unchanged facts: memo hit");
    assert_eq!(allocs, 0, "an unchanged status bar allocates nothing");
    // Digits that change: a rebuild, but no new shaping (every digit is cached).
    facts.presented = 987_654_321;
    facts.skipped = 1_234_567_890;
    facts.cpu_p50_ms = 0.37;
    run(&mut engine, &facts);
    assert_eq!(engine.built, built + 1);
    assert_eq!(
        engine.cache.misses, misses,
        "changed numerals shape nothing new"
    );
}

#[test]
fn reduced_motion_and_scale_changes_rebuild_the_chrome() {
    let mut r = Rig::new();
    r.frame();
    let before = r.gens();
    r.view.set_reduced_motion(true);
    r.app.update(UiEvent::Resized {
        width: 1601,
        height: 1000,
    });
    r.app.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    r.frame();
    assert!(r.view.tokens().reduced_motion);
    // Tokens identical in effect: same instances, so nothing uploads, but every zone was rebuilt.
    assert_eq!(changed(&before, &r.gens()), Vec::<ListId>::new());
}

#[test]
fn a_tooltip_shows_after_the_dwell_and_leaves_no_deadline_behind() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    let g = r.app.layout().panes[0];
    let b = g.buttons[1];
    r.app.update(UiEvent::PointerMoved {
        x: b.x + 4.0,
        y: b.y + 4.0,
    });
    r.frame();
    assert!(r.app.tooltip().is_none(), "not before the dwell");
    assert!(r.scene.list(ids::TOOLTIP).is_none());
    assert!(
        r.app.next_deadline().is_some(),
        "the dwell timer is pending"
    );
    r.app.update(UiEvent::Deadline {
        now: thegn_gfx::pacing::Instant::now() + std::time::Duration::from_secs(10),
    });
    assert_eq!(
        r.app.tooltip(),
        Some(Hit::PaneButton(g.id, crate::hit::PaneButton::SplitRight))
    );
    r.frame();
    let l = r.scene.list(ids::TOOLTIP).expect("the bubble is drawn");
    assert_eq!(l.z, crate::ui::tokens::z::TOOLTIP);
    assert!(
        r.view
            .trace(ids::TOOLTIP)
            .iter()
            .any(|t| t.text.starts_with("Split right")),
        "{:?}",
        r.view.trace(ids::TOOLTIP)
    );
    assert_eq!(
        r.app.next_deadline(),
        None,
        "once shown the timer is gone: idle again"
    );
    // Leaving hides it.
    r.app.update(UiEvent::PointerMoved {
        x: 5.0,
        y: r.app.layout().center.y + 200.0,
    });
    r.frame();
    assert!(r.app.tooltip().is_none() && r.scene.list(ids::TOOLTIP).is_none());
}

/// G8 #6: at 360x247 logical the masthead's identity text and counts used to be
/// drawn on top of the palette chip and toggles. Whatever is left of the controls
/// must end before them (widths measured with the narrowest face it uses).
#[test]
fn the_masthead_draws_nothing_under_its_controls_in_a_phone_sized_window() {
    use crate::ui::tokens::Type;
    for scale in [1.0f32, 2.0] {
        let mut r = Rig::sized((360.0 * scale) as u32, (247.0 * scale) as u32, scale);
        r.frame();
        let controls = r.app.layout().mast_sidebar.x;
        let label = r.view.tokens().style(Type::Label);
        let runs: Vec<_> = r.view.trace(ids::MASTHEAD).to_vec();
        assert!(
            runs.iter().any(|t| t.text == "thegn"),
            "the name is always drawn: {runs:?}"
        );
        for run in runs.iter().filter(|t| t.x < controls - 0.5) {
            let w = run
                .fit
                .unwrap_or_else(|| r.text.shape(&run.text, &label, &mut r.atlas).advance);
            assert!(
                run.x + w <= controls + 1.0,
                "scale {scale}: {:?} ends at {} under the controls at {controls}",
                run.text,
                run.x + w
            );
        }
    }
}

/// Browser round: with an interactive pane focused F1 and Ctrl+K belong to the
/// program, so the masthead chip must advertise the leader sequence, which
/// always reaches the client, not a chord that would print "OP" into the shell.
#[test]
fn the_commands_chip_advertises_a_chord_that_works_in_the_current_context() {
    use crate::view::masthead::palette_hint;
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    let id = r.app.tab().expect("a tab").focus;
    r.app.focus = Focus::Sidebar;
    let chrome = palette_hint(&r.app);
    assert!(!chrome.is_empty(), "something is bound");
    r.app.focus = Focus::Center;
    r.app.panes.get_mut(&id).expect("pane").interactive = true;
    assert!(r.app.typing(), "keys now go to the program");
    let typing = palette_hint(&r.app);
    assert!(
        !typing.is_empty() && typing != "F1" && typing != "Ctrl+K",
        "a chord the program does not own, not {typing:?}"
    );
    let km = r.app.bindings();
    let reserved = km
        .bindings()
        .iter()
        .any(|b| b.action == UiAction::OpenPalette && !b.yields && b.label(&km.leader) == typing);
    assert!(
        reserved,
        "{typing:?} is a binding that never yields to the program"
    );
}

/// Browser round: the frame telemetry was hidden behind an environment
/// variable the browser does not have. It is a palette action now.
#[test]
fn the_performance_readout_is_a_palette_action_that_redraws_only_the_status_bar() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    assert!(!r.app.perf_hud);
    r.act(UiAction::OpenPalette);
    let listed = r
        .app
        .palette
        .as_ref()
        .expect("open")
        .items
        .iter()
        .any(|i| i.action == UiAction::TogglePerfHud);
    assert!(listed, "the palette offers it");
    r.act(UiAction::ClosePalette);
    r.frame();
    let before = r.gens();
    r.act(UiAction::TogglePerfHud);
    assert!(r.app.perf_hud);
    r.frame();
    assert!(
        changed(&before, &r.gens()).contains(&ids::STATUS),
        "the status bar now draws the readout"
    );
    r.act(UiAction::TogglePerfHud);
    assert!(!r.app.perf_hud);
}

/// Item 12: the palette fades in and the panel slides in through per-list
/// uniforms: no zone rebuilds, a deadline only while moving (the landing frame
/// included), none once settled, none at all under reduced motion.
#[test]
fn the_palette_fades_in_and_the_panel_slides_in_without_rebuilding_zones_or_leaving_a_deadline() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    assert_eq!(
        r.app.motion.deadline(),
        None,
        "settled UI: no animation deadline"
    );
    r.act(UiAction::OpenPalette);
    r.frame();
    let l = r.scene.list(ids::PALETTE).expect("the palette zone");
    assert!(l.opacity < 1.0, "starts transparent: {}", l.opacity);
    assert!(l.translate[1] > 0.0, "and below its place");
    assert!(
        r.app.motion.deadline().is_some() && r.app.next_deadline().is_some(),
        "a frame is due"
    );
    let built = r.view.stats.zones_built;
    // The wake long after the landing: the final frame is still drawn, at the exact target.
    r.app.update(UiEvent::Deadline {
        now: thegn_gfx::pacing::Instant::now() + std::time::Duration::from_secs(10),
    });
    assert_eq!(
        r.frame(),
        RenderPlan::Full,
        "the landing frame is requested"
    );
    let l = r.scene.list(ids::PALETTE).expect("still open");
    assert_eq!((l.opacity, l.translate), (1.0, [0.0, 0.0]));
    assert_eq!(r.view.stats.zones_built, built, "animating rebuilt no zone");
    assert_eq!(r.app.motion.deadline(), None, "nothing left armed");
}

#[test]
fn reduced_motion_shows_the_end_state_at_once_and_arms_no_deadline() {
    let mut r = Rig::new();
    r.app.set_reduced_motion(true);
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    r.act(UiAction::OpenPalette);
    r.frame();
    assert_eq!(r.scene.list(ids::PALETTE).expect("open").opacity, 1.0);
    assert_eq!(r.app.motion.deadline(), None);
    r.act(UiAction::ClosePalette);
    r.act(UiAction::TogglePanel);
    r.act(UiAction::TogglePanel);
    r.frame();
    assert_eq!(r.app.motion.deadline(), None);
}
