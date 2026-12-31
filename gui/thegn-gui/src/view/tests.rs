use super::*;
use crate::app::{Effect, KeyInput, UiEvent};
mod golden;
use crate::actions::UiAction;
use crate::demo;
use crate::net::{NetCmd, NetEvent};
use thegn_gfx::{CosmicText, FontFamily};
use thegn_term::input::{Key, Mods};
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

    fn palette_run(&mut self, query: &str) -> Vec<Effect> {
        self.act(UiAction::OpenPalette);
        for c in query.chars() {
            self.app.update(UiEvent::Key(KeyInput {
                key: Some(Key::Char(c)),
                text: Some(c.to_string()),
                mods: Mods::NONE,
            }));
        }
        self.app.update(UiEvent::Key(KeyInput {
            key: Some(Key::Enter),
            text: None,
            mods: Mods::NONE,
        }))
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

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn recording_projection_uses_the_painted_overlay_text() {
    let mut r = Rig::new();
    r.frame();
    // An overlay fades in; the projection reads what is painted, so show the
    // end state at once.
    r.app.set_reduced_motion(true);
    r.act(UiAction::OpenHelp);
    assert!(r.app.overlay().is_some(), "the help overlay opened");
    r.frame();
    let cast = r.view.recording_frame(&r.app, &r.scene, 160, 60);
    assert!(
        cast.contains("Help"),
        "the visible overlay title is captured: {cast:?}"
    );
    assert!(!cast.contains("OVERLAY:"), "no synthetic overlay label");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn recording_text_keeps_wide_cells_and_replaces_controls() {
    let mut canvas = vec![vec![" ".to_string(); 7]];
    put_recording_text(&mut canvas, 0, 0, "A日e\u{301}\u{1b}B");
    assert_eq!(canvas[0], ["A", "日", "", "e\u{301}", " ", "B", " "]);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn recording_projection_reserves_terminal_glyph_spans_at_fractional_origins() {
    // Fractional origins must not make adjacent one-cell glyphs overlap in
    // the projected terminal grid. Wide cells reserve both continuation slots.
    assert_eq!(recording_glyph_span(45.0, 10.0, 1, 16), Some((4, 5)));
    assert_eq!(recording_glyph_span(55.0, 10.0, 1, 16), Some((5, 6)));
    assert_eq!(recording_glyph_span(65.0, 10.0, 2, 16), Some((6, 8)));
    assert_eq!(recording_glyph_span(155.0, 10.0, 2, 16), None);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn translated_overlay_mask_clears_whole_wide_glyph_without_touching_neighbor() {
    let mut canvas = vec![vec![
        "A".into(),
        "日".into(),
        String::new(),
        "B".into(),
        "C".into(),
    ]];
    let translated = Rect::new(1.0, 0.0, 1.0, 1.0).translated(1.0, 0.0);
    clear_recording_rect(&mut canvas, translated, 1.0, 1.0);
    assert_eq!(canvas[0], ["A", " ", " ", "B", "C"]);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn recording_projection_tracks_resized_window_bounds() {
    let mut r = Rig::sized(1200, 800, 1.0);
    r.frame();
    let (rows, cols) = r.app.fit(r.app.layout().window);
    let first = r
        .view
        .recording_frame(&r.app, &r.scene, cols as usize, rows as usize);
    assert_eq!(first.matches("\r\n").count(), rows as usize - 1);

    r.app.update(UiEvent::Resized {
        width: 820,
        height: 540,
    });
    r.frame();
    let (rows, cols) = r.app.fit(r.app.layout().window);
    let resized = r
        .view
        .recording_frame(&r.app, &r.scene, cols as usize, rows as usize);
    assert_eq!(resized.matches("\r\n").count(), rows as usize - 1);
    assert_ne!(first, resized);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn recording_projection_captures_pane_graphemes_and_replay_rows() {
    let mut r = Rig::new();
    let fx = r.act(UiAction::AttachSession("recording-fixture".into()));
    let term = fx
        .iter()
        .find_map(|effect| match effect {
            Effect::Net(NetCmd::Attach { term, .. }) => Some(term.clone()),
            _ => None,
        })
        .expect("attached pane terminal");
    r.frame();
    term.feed("top 界 e\u{301}\r\nlast".as_bytes());
    term.mark_dirty();
    r.frame();
    let (rows, cols) = r.app.fit(r.app.layout().window);
    let cast = r
        .view
        .recording_frame(&r.app, &r.scene, cols as usize, rows as usize);
    assert!(cast.contains("top 界 e\u{301}"));
    assert!(cast.contains("last"));
    assert_eq!(cast.matches("\r\n").count(), rows as usize - 1);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn recording_projection_keeps_offset_pane_text() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("recording-left".into()));
    r.frame();
    r.act(UiAction::SplitRight);
    let fx = r.act(UiAction::AttachSession("recording-right".into()));
    let term = fx
        .iter()
        .find_map(|effect| match effect {
            Effect::Net(NetCmd::Attach { term, .. }) => Some(term.clone()),
            _ => None,
        })
        .expect("right pane terminal");
    term.feed(b"OFFSET_RIGHT_EDGE");
    term.mark_dirty();
    r.frame();
    let right = *r.app.layout().panes.last().expect("right pane");
    let cast = r.view.recording_frame(&r.app, &r.scene, 160, 60);
    let marker = cast.find("OFFSET_RIGHT_EDGE").expect("offset pane text");
    assert!(marker > 60, "right pane starts at a nonzero window column");
    assert!(right.content.x > 0.0);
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
fn pin_strip_renders_selects_resizes_and_promotes_from_the_existing_pane_fixture() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    // Three panes: the shared model keeps a tab's last pane in the center
    // (`OpError::LastPane`), so two can be pinned and one stays.
    r.act(UiAction::SplitRight);
    r.act(UiAction::SplitRight);
    r.act(UiAction::FocusPane(thegn_ui_core::center::Move::Right));
    r.palette_run("pin focused pane");
    let second_pin = r.app.session_pin_strip().selected.unwrap();
    // The newly pinned pane renders above the remaining center pane. Move
    // through that actual vertical adjacency rather than the source tree's
    // horizontal split direction.
    r.act(UiAction::FocusPane(thegn_ui_core::center::Move::Down));
    assert_ne!(r.app.tab().unwrap().focus, second_pin);
    r.act(UiAction::from_id("promote-pin").expect("audited promote-pin route"));
    assert_eq!(r.frame(), RenderPlan::Full);
    assert_ne!(
        r.app.session_pin_strip().selected,
        Some(second_pin),
        "notice: {:?}",
        r.app.notice
    );
    assert_eq!(r.app.layout().pin_panes.len(), 2);
    assert_eq!(
        r.app.layout().panes.len(),
        1,
        "the last pane stays in the center"
    );
    let action_target = r.app.input_target_id().unwrap();
    assert_eq!(r.app.session_pin_strip().selected, Some(action_target));
    let other = r
        .app
        .session_pin_strip()
        .panes
        .iter()
        .copied()
        .find(|pane| *pane != action_target)
        .unwrap();
    let target_x = r
        .app
        .layout()
        .pin_panes
        .iter()
        .find(|pane| pane.id == action_target)
        .unwrap()
        .outer
        .x;
    let other_x = r
        .app
        .layout()
        .pin_panes
        .iter()
        .find(|pane| pane.id == other)
        .unwrap()
        .outer
        .x;
    let toward_other = if other_x < target_x {
        thegn_ui_core::center::Move::Left
    } else {
        thegn_ui_core::center::Move::Right
    };
    r.act(UiAction::FocusPane(toward_other));
    assert_eq!(r.app.input_target_id(), Some(other));
    assert_eq!(
        r.app.session_pin_strip().selected,
        Some(other),
        "pin actions follow keyboard focus"
    );
    let key = r.app.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('k')),
        text: Some("k".into()),
        mods: Mods::NONE,
    }));
    assert!(
        key.iter().any(|effect| matches!(effect,
            Effect::Net(NetCmd::Input { pane, bytes }) if *pane == other && bytes == b"k"
        )),
        "typing follows the focused pin"
    );
    let paste = r.app.update(UiEvent::Paste("paste-to-pin".into()));
    assert!(
        paste.iter().any(|effect| matches!(effect,
            Effect::Net(NetCmd::Paste { pane, text }) if *pane == other && text == "paste-to-pin"
        )),
        "paste follows the focused pin"
    );
    r.act(UiAction::from_id("gui-promote-pin-to-center").expect("GUI return action"));
    assert!(r.app.layout().panes.iter().any(|pane| pane.id == other));
    assert_eq!(r.app.session_pin_strip().panes, vec![action_target]);
    r.frame();
    assert!(
        r.scene.list(pane_list(second_pin)).is_some(),
        "strip panes use the normal terminal renderer"
    );
    assert!(
        !r.view.trace(ids::PIN_STRIP).is_empty(),
        "the strip is part of the retained scene"
    );
    let live_pin_hits = r.view.hit_map().lock().zone(63).unwrap().regions.clone();
    let dry_pin_hits = View::dry_hit_map(&r.app).zone(63).unwrap().regions.clone();
    assert_eq!(
        live_pin_hits, dry_pin_hits,
        "pin strip hit targets match the normal dry-map path"
    );

    let initial_ratio = r.app.session_pin_strip().ratio;
    r.act(UiAction::GrowStrip);
    assert!((r.app.session_pin_strip().ratio - (initial_ratio + 0.04)).abs() < 0.0001);
    r.act(UiAction::ShrinkStrip);
    assert!((r.app.session_pin_strip().ratio - initial_ratio).abs() < 0.0001);

    let strip = r.app.layout().pin_strip.unwrap();
    r.app.update(UiEvent::PointerMoved {
        x: strip.x + 8.0,
        y: strip.y + 8.0,
    });
    r.app.update(UiEvent::Button {
        button: crate::app::PointerButton::Left,
        pressed: true,
    });
    assert_eq!(r.app.session_pin_strip().selected, Some(action_target));
    assert_eq!(r.app.input_target_id(), Some(action_target));

    r.act(UiAction::from_id("gui-promote-pin-to-center").expect("GUI return action"));
    assert!(r.app.session_pin_strip().panes.is_empty());
    assert!(r.app.layout().panes.iter().any(|p| p.id == second_pin));
}

#[test]
fn promote_pin_route_refuses_to_pin_the_sole_center_pane() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    let pane = r.app.tab().unwrap().focus;
    r.act(UiAction::from_id("promote-pin").expect("audited promote-pin route"));
    assert!(r.app.session_pin_strip().panes.is_empty());
    assert!(
        r.app
            .layout()
            .panes
            .iter()
            .any(|visible| visible.id == pane)
    );
    assert!(r.app.session_model().owns_pane(pane));
}

#[test]
fn hidden_pin_strip_keeps_local_placement_and_unpin_restores_the_pane() {
    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.act(UiAction::SplitRight);
    // The shared model keeps a tab's last pane in the center, so pin the
    // attached pane (it has a session to end on unpin) and keep the new one.
    r.act(UiAction::FocusPane(thegn_ui_core::center::Move::Left));
    r.act(UiAction::PinFocused);
    r.frame();
    let pane = r.app.session_pin_strip().selected.unwrap();
    r.act(UiAction::ToggleStrip);
    assert_eq!(r.app.layout().pin_strip, None);
    assert_eq!(r.app.session_pin_strip().panes, vec![pane]);
    let to_pin = |fx: &[Effect]| {
        fx.iter().any(|effect| {
            matches!(effect, Effect::Net(NetCmd::Input { pane: target, .. }) if *target == pane)
        })
    };
    assert_ne!(
        r.app.tab().unwrap().focus,
        pane,
        "a hidden pin must not remain the focused pane"
    );
    let key = r.app.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('k')),
        text: Some("k".into()),
        mods: Mods::NONE,
    }));
    assert!(
        !to_pin(&key),
        "a hidden pin must not remain the typing target"
    );
    r.act(UiAction::FocusCenter);
    assert_ne!(
        r.app.tab().unwrap().focus,
        pane,
        "Focus panes cannot restore a hidden terminal"
    );
    let paste = r.app.update(UiEvent::Paste("not-to-the-pin".into()));
    assert!(!to_pin(&paste), "a paste never reaches a hidden pin");
    r.act(UiAction::ToggleStrip);
    let unpin = r.act(UiAction::Unpin);
    assert!(r.app.session_pin_strip().panes.is_empty());
    assert!(!r.app.layout().panes.iter().any(|p| p.id == pane));
    assert_eq!(
        unpin
            .iter()
            .filter(|effect| matches!(effect, Effect::Net(NetCmd::Kill { .. })))
            .count(),
        1,
        "unpin ends the pinned process once"
    );
}

#[test]
fn pin_strip_and_tui_banner_use_distinct_retained_zones() {
    assert_ne!(ids::PIN_STRIP, super::tui_banner::TUI_BANNER);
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
    let effects = r.act(UiAction::AttachSession("build-7f3a".into()));
    if let Some(Effect::Net(NetCmd::Attach { term, .. })) = effects.first() {
        term.feed(b"FITTED_OBSERVER_TEXT");
    }
    r.frame();
    let g = r.app.layout().panes[0];
    let base = (MONO_PX * 1.0).round();
    let px = r.view.pane_font_px(g.id).unwrap();
    assert!(px < base && px >= FIT_FLOOR_PX, "{px}");
    let l = r.scene.list(pane_list(g.id)).unwrap();
    let clip = l.clip.unwrap();
    assert!(clip.w < g.content.w + 0.5 && clip.h <= g.content.h + 0.5);
    let (rows, cols) = r.app.fit(r.app.layout().window);
    let cast = r
        .view
        .recording_frame(&r.app, &r.scene, cols as usize, rows as usize);
    assert!(cast.contains("FITTED_OBSERVER_TEXT"), "{cast:?}");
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
fn long_sidebar_virtualization_keeps_keyboard_menu_and_accessibility_reachable() {
    let mut r = Rig::sized(1600, 220, 1.0);
    let mut worktrees = demo::worktrees();
    let template = worktrees[0].clone();
    let root = format!("{}/zzzz-registered", template.repo_root);
    let prefix = format!("{root}/registered");
    let scrolled_path = format!("{prefix}-120");
    let mut detail = crate::sidebar_state::SidebarDetail::default();
    detail.worktrees.push(crate::sidebar_state::WorktreeDetail {
        path: scrolled_path.clone(),
        dirty: 7,
        tier: crate::sidebar_state::Tier::Blocked,
        ..Default::default()
    });
    r.app
        .update(UiEvent::Net(NetEvent::sidebar(detail.clone())));
    for i in 0..240 {
        let mut row = template.clone();
        row.id = format!("registered-{i}");
        row.path = format!("{prefix}-{i}");
        row.repo_root = root.clone();
        row.branch = format!("registered/{i}");
        worktrees.push(row);
    }
    r.app.update(UiEvent::Net(NetEvent::worktrees(worktrees)));
    r.frame();

    let last = r.app.rows.len() - 1;
    let last_key = r.app.rows[last].key.clone();
    let scrolled_index = r
        .app
        .rows
        .iter()
        .position(|row| row.key == crate::model::RowKey::Worktree(scrolled_path.clone()))
        .expect("the daemon roster row exists");
    let hit_map = r.app.hit_map().lock().clone();
    let painted = hit_map
        .zone(12)
        .unwrap()
        .regions
        .iter()
        .filter(|region| matches!(region.hit, Hit::SidebarRow(_)))
        .count();
    assert!(painted < r.app.rows.len(), "the list is virtualized");
    assert!(
        painted <= 32,
        "initial row regions stay viewport/overscan bounded: {painted}"
    );
    assert!(
        !hit_map
            .zone(12)
            .unwrap()
            .regions
            .iter()
            .any(|region| region.hit == Hit::SidebarRow(scrolled_index)),
        "the later daemon row starts outside the built window"
    );

    // The screen-reader tree includes off-window rows under the visible tree
    // and keeps their stable key identity when they enter the painted window.
    let tree = crate::a11y::Tree::from_app(&r.app, &hit_map);
    let last_id = crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &last_key));
    let node = tree.get(last_id).expect("the off-window row is accessible");
    assert_eq!(node.role, crate::a11y::Role::TreeItem);
    assert!(node.name.contains("registered/"));
    assert!(
        !tree.orphans().contains(&last_id),
        "the off-window row is reachable from the window root"
    );
    assert_eq!(
        node.action,
        Some(crate::a11y::Action::Activate(Hit::SidebarRow(last)))
    );

    // A native Focus request selects and reveals the row without activating
    // its worktree. Start keyboard navigation independently from the top.
    r.app.update(UiEvent::Action(UiAction::FocusSidebar));
    tree.focus(last_id, &mut r.app);
    assert_eq!(r.app.selected.as_ref(), Some(&last_key));
    r.app.focus_sidebar_row(0);
    assert_ne!(r.app.selected.as_ref(), Some(&last_key));

    // Keyboard navigation independently reaches the same tail row.
    r.app.update(UiEvent::Key(crate::app::KeyInput {
        key: Some(thegn_term::input::Key::End),
        text: None,
        mods: thegn_term::input::Mods::NONE,
    }));
    assert_eq!(r.app.selected.as_ref(), Some(&last_key));
    r.app.focus_sidebar_row(0);
    assert_ne!(r.app.selected.as_ref(), Some(&last_key));
    tree.activate(last_id, &mut r.app);
    assert_eq!(r.app.selected.as_ref(), Some(&last_key));
    for _ in 0..40 {
        r.app.update(UiEvent::FramePresented);
    }
    r.frame();
    let selected_before_scroll = r.app.selected.clone();
    let original_worktrees = r.app.worktrees.clone();
    let side = r.app.layout().sidebar.unwrap();
    let list = crate::layout::sidebar_list(side, 1.0);
    let (rects, _) = crate::layout::sidebar_rows(&r.app.rows, side, 1.0);
    let scrolled_row = rects[scrolled_index];
    let delta = (scrolled_row.y - list.y).max(1.0);
    r.app.update(UiEvent::PointerMoved {
        x: side.x + 40.0,
        y: list.y + list.h / 2.0,
    });
    r.frame();
    r.app.update(UiEvent::Wheel {
        dx: 0.0,
        dy: -delta,
        pixels: true,
    });
    r.frame();
    assert!(r.app.scroll > 0.0, "the wheel moved the sidebar viewport");
    assert_eq!(
        r.app.selected, selected_before_scroll,
        "wheel scrolling preserves the selected RowKey"
    );
    assert_eq!(
        r.app.worktrees, original_worktrees,
        "scrolling preserves the daemon roster"
    );
    assert_eq!(
        r.app.sb.detail.as_ref(),
        Some(&detail),
        "scrolling preserves daemon sidebar detail"
    );
    let projected = r
        .app
        .rows
        .iter()
        .find(|row| row.key == crate::model::RowKey::Worktree(scrolled_path.clone()));
    assert!(
        matches!(
            projected.map(|row| &row.kind),
            Some(crate::model::RowKind::Worktree { badges, .. })
                if badges.dirty == 7 && badges.tier == crate::sidebar_state::Tier::Blocked
        ),
        "daemon detail remains projected onto the scrolled worktree row"
    );

    let scrolled_hit_map = r.app.hit_map().lock().clone();
    let scrolled_regions = &scrolled_hit_map.zone(12).unwrap().regions;
    let scrolled_painted = scrolled_regions
        .iter()
        .filter(|region| matches!(region.hit, Hit::SidebarRow(_)))
        .count();
    assert!(
        scrolled_painted <= 32,
        "scrolled row regions stay viewport/overscan bounded: {scrolled_painted}"
    );
    assert!(
        scrolled_painted < r.app.rows.len(),
        "scrolling builds only a window of rows"
    );
    assert!(
        scrolled_regions
            .iter()
            .any(|region| region.hit == Hit::SidebarRow(scrolled_index)),
        "the scrolled daemon row replaced the initial built window"
    );

    let (rects, _) = crate::layout::sidebar_rows(&r.app.rows, side, 1.0);
    let row = rects[scrolled_index];
    let y = row.y - r.app.scroll + row.h / 2.0;
    let x = row.x + row.w / 2.0;
    r.app.update(UiEvent::PointerMoved { x, y });
    r.app.update(UiEvent::Button {
        button: crate::app::PointerButton::Right,
        pressed: true,
    });
    assert!(
        r.app.menu.is_some(),
        "the virtualized scrolled row opens its menu"
    );
    assert_eq!(
        r.app.selected.as_ref(),
        Some(&crate::model::RowKey::Worktree(scrolled_path.clone())),
        "right-click selects the row under the pointer"
    );
    assert!(
        r.app
            .menu
            .as_ref()
            .is_some_and(|menu| menu.items.iter().any(|item| {
                item.label == "Copy path"
                    && item.action == crate::app::menu::MenuAction::Ui(UiAction::CopyWorktreePath)
            })),
        "the context menu targets the intended scrolled worktree"
    );
}

#[test]
#[cfg(all(feature = "a11y", not(target_arch = "wasm32")))]
fn accessibility_sidebar_actions_follow_row_keys_before_redraw() {
    let mut r = Rig::sized(1200, 700, 1.0);
    r.frame();
    let retained = r.app.hit_map().lock().clone();
    let mut worktrees = demo::worktrees();
    let old_key = crate::model::RowKey::Worktree(worktrees[0].path.clone());
    let mut replacement = worktrees[0].clone();
    replacement.id = "replacement-before-redraw".into();
    replacement.path = format!("{}/replacement-before-redraw", replacement.repo_root);
    let moved_path = replacement.path.clone();
    worktrees[0] = replacement;
    r.app.update(UiEvent::Net(NetEvent::worktrees(worktrees)));
    let moved_key = crate::model::RowKey::Worktree(moved_path);
    let moved_index = r
        .app
        .rows
        .iter()
        .position(|row| row.key == moved_key)
        .expect("the replacement worktree remains in the model");
    let moved_id = crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &moved_key));

    // Build before another paint: the retained map still names old indices.
    let tree = crate::a11y::Tree::from_app(&r.app, &retained);
    let old_id = crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &old_key));
    assert!(
        tree.get(old_id).is_none(),
        "removed row is not dispatchable"
    );
    let node = tree
        .get(moved_id)
        .expect("the replacement row has a current node");
    assert_eq!(node.sidebar_key.as_ref(), Some(&moved_key));
    assert_eq!(
        node.action,
        Some(crate::a11y::Action::Activate(Hit::SidebarRow(moved_index)))
    );

    let request = |id: crate::a11y::NodeId, action| accesskit::ActionRequest {
        action,
        target_tree: accesskit::TreeId::ROOT,
        target_node: accesskit::NodeId(id.0),
        data: None,
    };
    let focus = crate::a11y::native::action_for_request(
        &tree,
        &request(moved_id, accesskit::Action::Focus),
    )
    .expect("Focus is supported for a row");
    assert_eq!(focus.1, accesskit::Action::Focus);
    tree.focus(focus.0, &mut r.app);
    assert_eq!(r.app.selected.as_ref(), Some(&moved_key));
    assert_eq!(r.app.focus, crate::app::Focus::Sidebar);

    r.app.focus = crate::app::Focus::Center;
    let click = crate::a11y::native::action_for_request(
        &tree,
        &request(moved_id, accesskit::Action::Click),
    )
    .expect("Click is supported for a row");
    assert_eq!(click.1, accesskit::Action::Click);
    tree.activate(click.0, &mut r.app);
    assert_eq!(r.app.selected.as_ref(), Some(&moved_key));
    assert_eq!(
        r.app.focus,
        crate::app::Focus::Sidebar,
        "Click preserves pointer focus behavior"
    );

    let (repo_key, was_collapsed) = r
        .app
        .rows
        .iter()
        .find_map(|row| match &row.kind {
            crate::model::RowKind::Repo { collapsed, .. } => Some((row.key.clone(), *collapsed)),
            _ => None,
        })
        .expect("demo sidebar has an expandable repo row");
    let repo_id = crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &repo_key));
    let focus =
        crate::a11y::native::action_for_request(&tree, &request(repo_id, accesskit::Action::Focus))
            .expect("Focus is supported for expandable rows");
    tree.focus(focus.0, &mut r.app);
    assert_eq!(
        r.app
            .rows
            .iter()
            .find(|row| row.key == repo_key)
            .and_then(|row| match &row.kind {
                crate::model::RowKind::Repo { collapsed, .. } => Some(*collapsed),
                _ => None,
            }),
        Some(was_collapsed),
        "Focus selects the row without toggling it"
    );
    r.app.focus = crate::app::Focus::Center;
    let click =
        crate::a11y::native::action_for_request(&tree, &request(repo_id, accesskit::Action::Click))
            .expect("Click is supported for expandable rows");
    tree.activate(click.0, &mut r.app);
    let now_collapsed = r
        .app
        .rows
        .iter()
        .find(|row| row.key == repo_key)
        .and_then(|row| match &row.kind {
            crate::model::RowKind::Repo { collapsed, .. } => Some(*collapsed),
            _ => None,
        })
        .expect("the repository row remains in the model");
    assert_ne!(now_collapsed, was_collapsed, "Click toggles the repo row");
    assert_eq!(r.app.focus, crate::app::Focus::Sidebar);
}

#[test]
#[cfg(all(feature = "a11y", not(target_arch = "wasm32")))]
fn delayed_native_sidebar_requests_are_invalidated_by_visibility_and_layout() {
    let mut r = Rig::sized(1200, 700, 1.0);
    r.app.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    r.frame();
    assert!(
        !r.app.tabs.is_empty(),
        "fullscreen zoom requires an attached tab"
    );
    let retained = r.app.hit_map().lock().clone();
    let previous = crate::a11y::Tree::from_app(&r.app, &retained);
    let worktree_keys: Vec<_> = r
        .app
        .rows
        .iter()
        .filter(|row| matches!(&row.kind, crate::model::RowKind::Worktree { .. }))
        .map(|row| row.key.clone())
        .collect();
    let key = worktree_keys[1].clone();
    let removed_key = worktree_keys[0].clone();
    let old_index = r.app.rows.iter().position(|row| row.key == key).unwrap();
    let row_id = crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &key));
    let plus_id =
        crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &key).child("plus"));
    let removed_id =
        crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &removed_key));
    assert!(previous.get(row_id).is_some() && previous.get(plus_id).is_some());

    let request = |id: crate::a11y::NodeId, action| accesskit::ActionRequest {
        action,
        target_tree: accesskit::TreeId::ROOT,
        target_node: accesskit::NodeId(id.0),
        data: None,
    };
    let focus = request(row_id, accesskit::Action::Focus);
    let click = request(row_id, accesskit::Action::Click);
    let plus_click = request(plus_id, accesskit::Action::Click);

    // Hide the sidebar and change the daemon roster before another paint.
    // The retained hit map still has the old index-backed controls.
    r.app.update(UiEvent::Action(UiAction::ToggleSidebar));
    let mut worktrees = demo::worktrees();
    worktrees
        .retain(|worktree| crate::model::RowKey::Worktree(worktree.path.clone()) != removed_key);
    let target_path = match &key {
        crate::model::RowKey::Worktree(path) => path,
        _ => unreachable!(),
    };
    for worktree in &mut worktrees {
        if &worktree.path == target_path {
            worktree.branch = "zzzz-delayed-a11y-target".into();
        }
    }
    r.app.update(UiEvent::Net(NetEvent::worktrees(worktrees)));
    let hidden = crate::a11y::Tree::from_app(&r.app, &retained);
    assert!(hidden.get(row_id).is_none(), "hidden rows leave the tree");
    assert!(
        hidden.get(plus_id).is_none(),
        "hidden plus buttons leave the tree"
    );
    assert!(hidden.get(removed_id).is_none());
    assert!(crate::a11y::native::action_for_request(&hidden, &focus).is_none());
    assert!(crate::a11y::native::action_for_request(&hidden, &click).is_none());
    assert!(crate::a11y::native::action_for_request(&hidden, &plus_click).is_none());

    // The same daemon key is actionable again once visible, at its current
    // sorted position; the removed key is never resurrected from the hit map.
    r.app.update(UiEvent::Action(UiAction::ToggleSidebar));
    let visible = crate::a11y::Tree::from_app(&r.app, &retained);
    assert!(visible.get(row_id).is_some());
    assert!(visible.get(plus_id).is_some());
    assert!(visible.get(removed_id).is_none());
    assert_eq!(
        visible
            .get(row_id)
            .and_then(|node| node.sidebar_key.as_ref()),
        Some(&key)
    );
    let current_index = r.app.rows.iter().position(|row| row.key == key).unwrap();
    assert_ne!(current_index, old_index, "daemon update moves the row");
    assert_eq!(
        visible.get(row_id).and_then(|node| node.action),
        Some(crate::a11y::Action::Activate(Hit::SidebarRow(
            current_index
        )))
    );
    assert!(crate::a11y::native::action_for_request(&visible, &focus).is_some());
    assert!(crate::a11y::native::action_for_request(&visible, &click).is_some());
    assert!(crate::a11y::native::action_for_request(&visible, &plus_click).is_some());

    // Fullscreen layout removes the sidebar too; delayed requests from the
    // preceding visible tree must not survive that layout transition.
    r.app.update(UiEvent::Action(UiAction::Zoom));
    r.app.update(UiEvent::Action(UiAction::Zoom));
    assert!(r.app.layout().sidebar.is_none());
    let narrow = crate::a11y::Tree::from_app(&r.app, &retained);
    assert!(narrow.get(row_id).is_none());
    assert!(narrow.get(plus_id).is_none());
    assert!(crate::a11y::native::action_for_request(&narrow, &focus).is_none());
    assert!(crate::a11y::native::action_for_request(&narrow, &click).is_none());
    assert!(crate::a11y::native::action_for_request(&narrow, &plus_click).is_none());
    r.app.update(UiEvent::Action(UiAction::Zoom));
    let restored = crate::a11y::Tree::from_app(&r.app, &retained);
    assert!(restored.get(row_id).is_some());
    assert!(restored.get(plus_id).is_some());
    assert!(restored.get(removed_id).is_none());
    assert!(crate::a11y::native::action_for_request(&restored, &focus).is_some());
    assert!(crate::a11y::native::action_for_request(&restored, &click).is_some());
    assert!(crate::a11y::native::action_for_request(&restored, &plus_click).is_some());
}

#[test]
fn delayed_browser_sidebar_activation_uses_current_ownership_visibility_and_rows() {
    let mut r = Rig::sized(1200, 700, 1.0);
    let retained = r.app.hit_map().lock().clone();
    let tree = crate::a11y::Tree::from_app(&r.app, &retained);
    let worktree_keys: Vec<_> = r
        .app
        .rows
        .iter()
        .filter(|row| matches!(&row.kind, crate::model::RowKind::Worktree { .. }))
        .map(|row| row.key.clone())
        .collect();
    let target = worktree_keys[1].clone();
    let removed = worktree_keys[0].clone();
    let id = |key: &crate::model::RowKey, plus: bool| {
        let element = crate::ui::id::ElementId::new(12, key);
        crate::a11y::NodeId::from_element(if plus { element.child("plus") } else { element })
    };
    let row_id = id(&target, false);
    let plus_id = id(&target, true);
    let removed_plus_id = id(&removed, true);
    assert!(tree.get(row_id).is_some() && tree.get(plus_id).is_some());

    let selected_before = r.app.selected.clone();
    let tabs_at_start = r.app.tabs.len();
    r.act(UiAction::OpenPalette);
    let focus_before = r.app.focus;
    let focus_fx = tree.focus(row_id, &mut r.app);
    assert!(
        focus_fx.is_empty(),
        "a palette refuses a delayed focus request"
    );
    assert_eq!(
        r.app.focus, focus_before,
        "focus does not move behind a palette"
    );
    let row_fx = tree.activate(row_id, &mut r.app);
    let plus_fx = tree.activate(plus_id, &mut r.app);
    assert_eq!(r.app.selected, selected_before, "a palette owns activation");
    assert!(
        row_fx.is_empty() && plus_fx.is_empty(),
        "a palette refuses a delayed row or plus: {row_fx:?} {plus_fx:?}"
    );
    assert_eq!(
        r.app.tabs.len(),
        tabs_at_start,
        "no tab opens under a palette"
    );
    assert!(
        r.app.palette.is_some(),
        "the refused activation left the palette alone"
    );
    assert!(
        r.app.dialog.is_none(),
        "the stale plus does not open a dialog"
    );
    r.act(UiAction::ClosePalette);

    r.act(UiAction::ToggleSidebar);
    let focus_before = r.app.focus;
    assert!(tree.focus(row_id, &mut r.app).is_empty());
    assert_eq!(
        r.app.focus, focus_before,
        "focus does not move to a hidden sidebar"
    );
    assert!(
        !r.app.sidebar_visible,
        "and the hidden sidebar stays hidden"
    );
    let row_fx = tree.activate(row_id, &mut r.app);
    let plus_fx = tree.activate(plus_id, &mut r.app);
    assert_eq!(r.app.selected, selected_before, "a hidden sidebar is inert");
    assert!(
        row_fx.is_empty() && plus_fx.is_empty(),
        "a hidden sidebar refuses a delayed row or plus: {row_fx:?} {plus_fx:?}"
    );
    assert_eq!(
        r.app.tabs.len(),
        tabs_at_start,
        "no tab opens from a hidden sidebar"
    );
    assert!(r.app.dialog.is_none(), "the hidden plus is inert");

    // Remove an earlier daemon row before the browser can publish a new tree.
    // The retained controls still dispatch by RowKey, so the surviving target
    // resolves at its new index and the removed plus cannot target a neighbor.
    r.act(UiAction::ToggleSidebar);
    let mut worktrees = demo::worktrees();
    worktrees.retain(|worktree| crate::model::RowKey::Worktree(worktree.path.clone()) != removed);
    r.app.update(UiEvent::Net(NetEvent::worktrees(worktrees)));
    let current_index = r.app.rows.iter().position(|row| row.key == target).unwrap();
    tree.activate(row_id, &mut r.app);
    assert_eq!(r.app.selected.as_ref(), Some(&target));
    assert_eq!(
        r.app.rows.get(current_index).map(|row| &row.key),
        r.app.selected.as_ref(),
        "the delayed row resolves against the current daemon projection"
    );
    let tabs_before = r.app.tabs.len();
    let removed_fx = tree.activate(removed_plus_id, &mut r.app);
    assert!(removed_fx.is_empty(), "removed identities stay inert");
    assert!(r.app.dialog.is_none(), "removed identities stay inert");
    assert_eq!(
        r.app.tabs.len(),
        tabs_before,
        "no shell opens for a removed row"
    );
    // The plus opens a new shell tab for its worktree (it never opens a dialog),
    // so the surviving control is witnessed by its effects and the new tab.
    let plus_fx = tree.activate(plus_id, &mut r.app);
    assert!(!plus_fx.is_empty(), "the surviving plus still activates");
    assert_eq!(
        r.app.tabs.len(),
        tabs_before + 1,
        "the surviving plus opens a shell"
    );
    // It opened the tab for the RIGHT worktree, not a neighbour that shifted
    // into the removed row's slot.
    let target_path = r
        .app
        .rows
        .iter()
        .find_map(|row| match &row.kind {
            crate::model::RowKind::Worktree { path, .. } if row.key == target => Some(path.clone()),
            _ => None,
        })
        .expect("the target is still a worktree row");
    let opened: Vec<_> = plus_fx
        .iter()
        .filter_map(|e| match e {
            Effect::Net(NetCmd::Open { worktree, .. }) => Some(worktree.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        opened,
        vec![Some(target_path)],
        "exactly one shell opens, in the plus's own worktree"
    );
}

#[test]
fn accessible_worktree_plus_keeps_its_identity_and_order_after_window_shift() {
    let mut r = Rig::sized(1400, 220, 1.0);
    let mut worktrees = demo::worktrees();
    let template = worktrees[0].clone();
    let root = format!("{}/plus-rows", template.repo_root);
    for i in 0..180 {
        let mut row = template.clone();
        row.id = format!("plus-{i}");
        row.path = format!("{root}/{i}");
        row.repo_root = root.clone();
        row.branch = format!("plus/{i}");
        worktrees.push(row);
    }
    r.app.update(UiEvent::Net(NetEvent::worktrees(worktrees)));
    r.frame();
    let index = r
        .app
        .rows
        .iter()
        .position(|row| matches!(&row.kind, crate::model::RowKind::Worktree { .. }))
        .unwrap();
    let key = r.app.rows[index].key.clone();
    let row_id = crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &key));
    let plus_id =
        crate::a11y::NodeId::from_element(crate::ui::id::ElementId::new(12, &key).child("plus"));
    let first = crate::a11y::Tree::from_app(&r.app, &r.app.hit_map().lock().clone());
    assert_eq!(
        first.children_of(row_id).first().map(|node| node.id),
        Some(plus_id)
    );

    let last = r.app.rows.len() - 1;
    let last_key = r.app.rows[last].key.clone();
    r.app.focus_sidebar_key(&last_key);
    for _ in 0..40 {
        r.app.update(UiEvent::FramePresented);
    }
    r.frame();
    let shifted = crate::a11y::Tree::from_app(&r.app, &r.app.hit_map().lock().clone());
    let plus = shifted
        .get(plus_id)
        .expect("plus remains reachable after scrolling");
    assert_eq!(plus.sidebar_key.as_ref(), Some(&key));
    assert_eq!(
        shifted.children_of(row_id).first().map(|node| node.id),
        Some(plus_id)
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

/// Browser round: with an interactive pane focused F1 and Ctrl+Space belong to the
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
        !typing.is_empty() && typing != "F1" && typing != "Ctrl+Space",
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

/// THE-3991: plugin segments draw in the status bar, as the demo publishes
/// them, and shed whole when the bar is narrow.
#[test]
fn demo_plugin_segments_draw_in_the_status_bar_and_shed_whole_when_narrow() {
    let publish = |r: &mut Rig| {
        r.app.update(UiEvent::Net(NetEvent::View {
            topic: crate::net::Topic::Plugins,
            epoch: 1,
            rev: 1,
            stale: Some(false),
            stale_since_ms: None,
            body: crate::net::ViewBody::Plugins(demo::widgets::plugins()),
        }));
        r.frame();
        r.view
            .trace(ids::STATUS)
            .iter()
            .map(|t| t.text.clone())
            .collect::<Vec<_>>()
    };
    let wide = publish(&mut Rig::new());
    for seg in demo::widgets::plugins().segments {
        assert!(
            wide.contains(&seg.text),
            "{:?} is drawn in the status bar: {wide:?}",
            seg.text
        );
    }
    let narrow = publish(&mut Rig::sized(300, 600, 1.0));
    for seg in demo::widgets::plugins().segments {
        let cut = narrow.iter().any(|t| {
            *t != seg.text
                && t.ends_with('\u{2026}')
                && seg.text.starts_with(t.trim_end_matches('\u{2026}'))
        });
        assert!(!cut, "{:?} is never cut mid-text: {narrow:?}", seg.text);
    }
    assert!(
        !narrow.contains(&"builds 3/3 green".to_string()),
        "the rightmost segment sheds first on a narrow bar: {narrow:?}"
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

/// Click the centre of `rect` (physical px) with the left button, after a frame
/// so the hit map is current.
fn click_rect(r: &mut Rig, rect: thegn_gfx::Rect) {
    r.frame();
    r.app.update(UiEvent::PointerMoved {
        x: rect.x + rect.w / 2.0,
        y: rect.y + rect.h / 2.0,
    });
    for pressed in [true, false] {
        r.app.update(UiEvent::Button {
            button: crate::app::PointerButton::Left,
            pressed,
        });
    }
    r.frame();
}

fn feed_touch(
    r: &mut Rig,
    recognizer: &mut crate::platform_touch::TouchRecognizer,
    event: crate::platform_touch::TouchEvent,
) -> Vec<Effect> {
    let mut fx = Vec::new();
    if let Some(gesture) = crate::platform_touch::feed_app(recognizer, &r.app, event) {
        let (events, _) = crate::platform_touch::gesture_events(gesture);
        for event in events {
            fx.extend(r.app.update(event));
        }
    }
    fx
}

/// Slide one finger from `from` by `by` in small steps and lift it.
fn swipe(r: &mut Rig, from: (f32, f32), by: (f32, f32)) -> Vec<Effect> {
    use crate::platform_touch::{TouchEvent, TouchRecognizer};
    const STEPS: u64 = 20;
    let mut touch = TouchRecognizer::new(r.app.scale);
    let (x, y) = from;
    let mut fx = feed_touch(
        r,
        &mut touch,
        TouchEvent::Start {
            id: 1,
            x,
            y,
            at_ms: 0,
        },
    );
    for step in 1..=STEPS {
        let part = step as f32 / STEPS as f32;
        let (x, y) = (from.0 + by.0 * part, from.1 + by.1 * part);
        let at_ms = step * 5;
        fx.extend(feed_touch(
            r,
            &mut touch,
            TouchEvent::Move { id: 1, x, y, at_ms },
        ));
    }
    let (x, y) = (from.0 + by.0, from.1 + by.1);
    let at_ms = STEPS * 5 + 5;
    fx.extend(feed_touch(
        r,
        &mut touch,
        TouchEvent::End { id: 1, x, y, at_ms },
    ));
    r.frame();
    fx
}

fn middle(r: thegn_gfx::Rect) -> (f32, f32) {
    (r.x + r.w / 2.0, r.y + r.h / 2.0)
}

/// A touch rig with one interactive pane that has scrollback.
fn touch_terminal() -> (Rig, thegn_ui_core::PaneId) {
    let mut r = Rig::new();
    r.app.update(UiEvent::TouchDevice(true));
    r.act(UiAction::NewSession);
    let id = r.app.tabs[0].focus;
    r.app.update(UiEvent::Net(NetEvent::PaneSession {
        pane: id,
        session: "s".into(),
    }));
    let lines: String = (0..200).map(|i| format!("line {i}\r\n")).collect();
    pane_output(&mut r, id, lines.as_bytes());
    (r, id)
}

fn pane_output(r: &mut Rig, id: thegn_ui_core::PaneId, bytes: &[u8]) {
    r.app.panes[&id].term.feed(bytes);
    r.app.panes[&id].term.publish();
    r.app.panes[&id].term.mark_dirty();
    r.frame();
}

fn sent_input(fx: &[Effect]) -> Vec<u8> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Net(NetCmd::Input { bytes, .. }) => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

#[test]
fn one_finger_scrolls_the_terminal_and_never_taps() {
    let (mut r, id) = touch_terminal();
    r.act(UiAction::FocusSidebar);
    r.frame();
    let from = middle(r.app.layout().panes[0].content);
    let fx = swipe(&mut r, from, (0.0, -200.0));
    assert!(r.app.panes[&id].scrolled > 0);
    assert!(
        r.app.focus == crate::app::Focus::Sidebar,
        "a tap would have focused the pane"
    );
    assert!(sent_input(&fx).is_empty());
}

#[test]
fn one_finger_sends_wheel_events_to_a_program_that_asked_for_the_mouse() {
    let (mut r, id) = touch_terminal();
    pane_output(&mut r, id, b"\x1b[?1000h\x1b[?1006h");
    let from = middle(r.app.layout().panes[0].content);
    let sent = String::from_utf8(sent_input(&swipe(&mut r, from, (0.0, -200.0)))).unwrap();
    let reports: Vec<&str> = sent.split_terminator('M').collect();
    assert!(!reports.is_empty());
    for report in &reports {
        assert!(report.starts_with("\x1b[<64;"), "only wheel-up: {sent:?}");
        assert_eq!(*report, reports[0], "all at the cell the finger started on");
    }
    assert_eq!(r.app.panes[&id].scrolled, 0);
}

#[test]
fn one_finger_scrolls_the_sidebar_and_never_taps() {
    let mut r = Rig::new();
    r.app.update(UiEvent::Resized {
        width: 1600,
        height: 260,
    });
    r.frame();
    let from = middle(r.app.layout().sidebar.unwrap());
    let (selected, tabs) = (r.app.selected.clone(), r.app.tabs.len());
    swipe(&mut r, from, (0.0, 80.0));
    assert_eq!(r.app.scroll, 80.0, "the list follows the finger's distance");
    assert_eq!((&r.app.selected, r.app.tabs.len()), (&selected, tabs));
}

#[test]
fn one_finger_scrolls_the_surface_part_it_started_on_and_never_taps() {
    use crate::surfaces::Overlay;
    fn help(r: &Rig) -> (usize, f32, usize) {
        match &r.app.surfaces.overlay {
            Some(Overlay::Help(h)) => (h.top, h.scroll, h.page),
            _ => panic!("help is open"),
        }
    }
    let mut r = Rig::sized(1600, 420, 1.0);
    r.act(UiAction::OpenHelp);
    r.frame();
    let g = r.app.surface_geom().expect("help geometry");
    // A stale pointer elsewhere does not choose the part that scrolls.
    let (px, py) = middle(g.body);
    r.app.update(UiEvent::PointerMoved { x: px, y: py });
    let before = help(&r);
    swipe(&mut r, middle(g.list), (0.0, 120.0));
    let after = help(&r);
    assert!(after.0 > before.0, "the contents list scrolled: {after:?}");
    assert_eq!((after.1, after.2), (before.1, before.2), "the page did not");
}

#[test]
fn a_slow_one_finger_drag_moves_through_the_palette() {
    let mut r = Rig::new();
    r.act(UiAction::OpenPalette);
    r.frame();
    let map = r.app.hit_map();
    let row = map
        .lock()
        .iter()
        .find(|(_, region, _)| region.hit == crate::hit::Hit::PaletteItem(0))
        .map(|(_, _, rect)| rect)
        .expect("a palette row");
    swipe(&mut r, middle(row), (0.0, 100.0));
    let palette = r.app.palette.as_ref().expect("no tap ran an entry");
    let rows = (100.0 / r.app.cell.1).trunc() as usize;
    assert!(rows > 0);
    assert_eq!(palette.selected, rows);
}

#[test]
fn a_second_finger_takes_over_a_one_finger_scroll_without_a_jump() {
    use crate::platform_touch::{TouchEvent, TouchRecognizer};
    let mut r = Rig::new();
    r.app.update(UiEvent::Resized {
        width: 1600,
        height: 260,
    });
    r.frame();
    let (x, y) = middle(r.app.layout().sidebar.unwrap());
    let mut touch = TouchRecognizer::default();
    let start = |id, x, y| TouchEvent::Start { id, x, y, at_ms: 0 };
    let moved = |id, x, y| TouchEvent::Move { id, x, y, at_ms: 9 };
    feed_touch(&mut r, &mut touch, start(1, x, y));
    feed_touch(&mut r, &mut touch, moved(1, x, y + 40.0));
    assert_eq!(r.app.scroll, 40.0);
    let zoom = r.app.mono_px;
    // The second finger lands far away: neither it nor a still pair moves.
    feed_touch(&mut r, &mut touch, start(2, x + 60.0, y - 30.0));
    feed_touch(&mut r, &mut touch, moved(2, x + 60.0, y - 30.0));
    feed_touch(&mut r, &mut touch, moved(1, x, y + 40.0));
    assert_eq!(r.app.scroll, 40.0, "no jump");
    // From here on the centroid scrolls: each finger is half of it.
    feed_touch(&mut r, &mut touch, moved(1, x, y + 42.0));
    feed_touch(&mut r, &mut touch, moved(2, x + 60.0, y - 28.0));
    feed_touch(&mut r, &mut touch, moved(1, x, y + 44.0));
    feed_touch(&mut r, &mut touch, moved(2, x + 60.0, y - 26.0));
    assert_eq!(r.app.scroll, 44.0);
    assert_eq!(r.app.mono_px, zoom, "and it is not a pinch");
}

#[test]
fn one_finger_drags_splitters_edges_and_the_scrollbar_without_a_hold() {
    let (mut r, _) = touch_terminal();
    r.act(UiAction::SplitRight);
    r.frame();
    let line = r.app.layout().splitters[0].line;
    let from = (line.x, middle(line).1);
    swipe(&mut r, from, (-200.0, 0.0));
    assert_eq!(r.app.layout().splitters[0].line.x, line.x - 200.0);

    let edge = middle(r.app.layout().sidebar_edge.unwrap());
    let before = r.app.sidebar_w;
    swipe(&mut r, edge, (40.0, 0.0));
    assert!(r.app.sidebar_w > before, "the sidebar edge resizes");

    let (mut r, id) = touch_terminal();
    r.act(UiAction::ScrollTop);
    r.frame();
    let top = r.app.panes[&id].scrolled;
    let content = r.app.layout().panes[0].content;
    let cols = r.app.panes[&id].term.size().1;
    let bar = (
        content.x + f32::from(cols) * r.app.cell.0 - 3.0,
        content.y + 2.0,
    );
    swipe(&mut r, bar, (0.0, content.h));
    assert!(top > 0);
    assert_eq!(r.app.panes[&id].scrolled, 0, "the thumb went to the bottom");
}

#[test]
fn a_finger_that_starts_on_the_key_row_never_scrolls() {
    use crate::platform_touch::{TouchEvent, TouchRecognizer};
    let (mut r, id) = touch_terminal();
    assert!(r.app.touch_accessory_visible());
    let l = r.app.layout();
    let key = middle(l.bottom_band);
    let pane = middle(l.panes[0].content);
    let zoom = r.app.mono_px;
    // On a key, and on the bare band beside the keys.
    for from in [key, (l.bottom_band.x + 2.0, key.1)] {
        let fx = swipe(&mut r, from, (0.0, -300.0));
        assert!(sent_input(&fx).is_empty(), "nor does it press the key");
        assert_eq!(r.app.panes[&id].scrolled, 0);
    }
    // Nor does it make a pair with a finger on the terminal, either way round.
    for (first, second) in [(key, pane), (pane, key)] {
        let mut touch = TouchRecognizer::default();
        for (id, (x, y)) in [(1, first), (2, second)] {
            feed_touch(&mut r, &mut touch, TouchEvent::Start { id, x, y, at_ms: 0 });
        }
        for step in 1..=10u64 {
            for (id, (x, y)) in [(1, first), (2, second)] {
                let y = y - 10.0 * step as f32;
                let at_ms = step;
                feed_touch(&mut r, &mut touch, TouchEvent::Move { id, x, y, at_ms });
            }
        }
        assert_eq!(r.app.panes[&id].scrolled, 0);
        assert_eq!(r.app.mono_px, zoom);
    }
}

#[test]
fn touch_events_drive_tap_hold_cancellation_multitouch_and_pinch_actions() {
    use crate::platform_touch::{TouchEvent, TouchRecognizer};

    let mut r = Rig::new();
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    let mut touch = TouchRecognizer::default();
    let layout = r.app.layout();
    let before = r.app.mono_px;
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::Start {
            id: 1,
            x: layout.mast_sidebar.x + 10.0,
            y: layout.mast_sidebar.y + 10.0,
            at_ms: 0,
        },
    );
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::End {
            id: 1,
            x: layout.mast_sidebar.x + 10.0,
            y: layout.mast_sidebar.y + 10.0,
            at_ms: 20,
        },
    );
    assert!(r.app.layout().sidebar.is_none(), "tap toggles the sidebar");

    let mast = r.app.layout().mast_sidebar;
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::Start {
            id: 1,
            x: mast.x + 10.0,
            y: mast.y + 10.0,
            at_ms: 30,
        },
    );
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::End {
            id: 1,
            x: mast.x + 10.0,
            y: mast.y + 10.0,
            at_ms: 50,
        },
    );
    r.frame();
    let sidebar = r.app.layout().sidebar.expect("sidebar shown by touch");
    let (rows, _) = crate::layout::sidebar_rows(&r.app.rows, sidebar, r.app.scale);
    let row = rows[0];
    let point = (row.x + row.w / 2.0, row.y + row.h / 2.0);
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::Start {
            id: 2,
            x: point.0,
            y: point.1,
            at_ms: 100,
        },
    );
    let (events, _) = crate::platform_touch::gesture_events(
        touch
            .tick(100 + crate::ui::tokens::touch::LONG_PRESS_MS)
            .expect("long press deadline"),
    );
    for event in events {
        r.app.update(event);
    }
    assert!(
        r.app.menu.is_some(),
        "long press reaches the app context menu"
    );
    assert_eq!(
        touch.tick(100 + crate::ui::tokens::touch::LONG_PRESS_MS + 1),
        None
    );
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::End {
            id: 2,
            x: point.0,
            y: point.1,
            at_ms: 100 + crate::ui::tokens::touch::LONG_PRESS_MS,
        },
    );
    assert!(r.app.menu.is_some(), "release does not synthesize a tap");

    r.app.menu = None;
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::Start {
            id: 3,
            x: point.0,
            y: point.1,
            at_ms: 700,
        },
    );
    feed_touch(&mut r, &mut touch, TouchEvent::Cancel { id: 3 });
    assert!(r.app.menu.is_none(), "cancel has no activation side effect");

    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::Start {
            id: 4,
            x: point.0,
            y: point.1,
            at_ms: 800,
        },
    );
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::Start {
            id: 5,
            x: point.0 + 20.0,
            y: point.1,
            at_ms: 800,
        },
    );
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::End {
            id: 4,
            x: point.0,
            y: point.1,
            at_ms: 820,
        },
    );
    feed_touch(
        &mut r,
        &mut touch,
        TouchEvent::End {
            id: 5,
            x: point.0 + 20.0,
            y: point.1,
            at_ms: 820,
        },
    );
    assert!(
        r.app.menu.is_none(),
        "multi-contact sequence suppresses tap"
    );

    let mut pinch = TouchRecognizer::default();
    feed_touch(
        &mut r,
        &mut pinch,
        TouchEvent::Start {
            id: 6,
            x: 100.0,
            y: 100.0,
            at_ms: 900,
        },
    );
    feed_touch(
        &mut r,
        &mut pinch,
        TouchEvent::Start {
            id: 7,
            x: 120.0,
            y: 100.0,
            at_ms: 900,
        },
    );
    feed_touch(
        &mut r,
        &mut pinch,
        TouchEvent::Move {
            id: 6,
            x: 105.0,
            y: 100.0,
            at_ms: 910,
        },
    );
    feed_touch(
        &mut r,
        &mut pinch,
        TouchEvent::Move {
            id: 7,
            x: 115.0,
            y: 100.0,
            at_ms: 920,
        },
    );
    assert_ne!(r.app.mono_px, before, "pinch changes terminal text size");
}

#[test]
fn narrow_layout_touch_navigation_shows_terminal_sidebar_and_panel_one_at_a_time() {
    use crate::platform_touch::{TouchEvent, TouchRecognizer};
    let mut r = Rig::sized(1280, 800, 2.65);
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    let mut touch = TouchRecognizer::default();
    let tap = |r: &mut Rig, touch: &mut TouchRecognizer, rect: thegn_gfx::Rect, at_ms| {
        let x = rect.x + rect.w / 2.0;
        let y = rect.y + rect.h / 2.0;
        feed_touch(r, touch, TouchEvent::Start { id: 1, x, y, at_ms });
        feed_touch(
            r,
            touch,
            TouchEvent::End {
                id: 1,
                x,
                y,
                at_ms: at_ms + 10,
            },
        );
    };
    let l = r.app.layout();
    tap(&mut r, &mut touch, l.mast_sidebar, 0);
    let l = r.app.layout();
    assert!(l.sidebar.is_some() && l.center.w == 0.0 && l.panel.is_none());
    tap(&mut r, &mut touch, l.mast_panel, 20);
    let l = r.app.layout();
    assert!(l.panel.is_some() && l.sidebar.is_none() && l.center.w == 0.0);
    tap(&mut r, &mut touch, l.mast_sidebar, 40);
    let l = r.app.layout();
    assert!(l.sidebar.is_some() && l.panel.is_none() && l.center.w == 0.0);
    tap(&mut r, &mut touch, l.mast_sidebar, 60);
    let l = r.app.layout();
    assert!(l.sidebar.is_none() && l.panel.is_none() && l.center.w > 0.0);
}

fn mast_expanded(r: &Rig, hit: crate::hit::Hit) -> Option<bool> {
    let tree = crate::a11y::Tree::from_app(&r.app, &r.app.hit_map().lock().clone());
    tree.nodes()
        .find(|n| n.hit == Some(hit))
        .and_then(|n| n.states.expanded)
}

/// 1280x800 at scale 2.65 is 483 logical px: too narrow for sidebar + panes +
/// panel, so one zone shows at a time. A mouse- or touch-only user must reach
/// the sidebar from the masthead and get back to the panes the same way, and
/// the accessibility state must say what is on screen.
#[test]
fn a_narrow_window_reaches_the_sidebar_from_the_masthead_and_returns_to_the_pane() {
    use crate::hit::Hit;
    let mut r = Rig::sized(1280, 800, 2.65);
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.frame();
    assert!(r.app.is_narrow());
    let l = r.app.layout();
    assert!(l.sidebar.is_none() && l.panel.is_none() && l.center.w > 0.0);
    assert_eq!(
        mast_expanded(&r, Hit::MastSidebar),
        Some(false),
        "nothing is shown yet"
    );
    assert_eq!(mast_expanded(&r, Hit::MastPanel), Some(false));

    // One click on the masthead sidebar button brings the sidebar up.
    click_rect(&mut r, l.mast_sidebar);
    let l = r.app.layout();
    assert!(l.sidebar.is_some(), "the masthead button shows the sidebar");
    assert!(
        l.panes.is_empty() && l.center.w == 0.0,
        "one zone at a time"
    );
    assert_eq!(r.app.focus, crate::app::Focus::Sidebar);
    assert_eq!(mast_expanded(&r, Hit::MastSidebar), Some(true));
    assert_eq!(mast_expanded(&r, Hit::MastPanel), Some(false));

    // The same button returns to the panes.
    click_rect(&mut r, l.mast_sidebar);
    let l = r.app.layout();
    assert!(l.sidebar.is_none() && l.center.w > 0.0 && !l.panes.is_empty());
    assert_eq!(r.app.focus, crate::app::Focus::Center);
    assert_eq!(mast_expanded(&r, Hit::MastSidebar), Some(false));

    // The panel button works the same way, and the sidebar button leaves it
    // for the sidebar (never two zones).
    click_rect(&mut r, l.mast_panel);
    let l = r.app.layout();
    assert!(l.panel.is_some() && l.sidebar.is_none() && l.panes.is_empty());
    assert_eq!(mast_expanded(&r, Hit::MastPanel), Some(true));
    click_rect(&mut r, l.mast_sidebar);
    let l = r.app.layout();
    assert!(l.sidebar.is_some() && l.panel.is_none());
    assert_eq!(mast_expanded(&r, Hit::MastSidebar), Some(true));
    assert_eq!(mast_expanded(&r, Hit::MastPanel), Some(false));
}

/// The breakpoint follows the zones that are configured: with the panel
/// hidden, sidebar + panes (408 logical px) fit in 483, so the window stays
/// multi-zone and the masthead toggle is the plain show/hide.
#[test]
fn a_hidden_panel_keeps_a_window_that_fits_multi_zone() {
    use crate::hit::Hit;
    let mut r = Rig::sized(1280, 800, 2.65);
    r.act(UiAction::AttachSession("build-7f3a".into()));
    r.app.panel_visible = false;
    r.frame();
    assert!(!r.app.is_narrow(), "483 logical px fits sidebar + panes");
    let l = r.app.layout();
    assert!(l.sidebar.is_some(), "the sidebar stays beside the panes");
    assert!(l.center.w > 0.0 && !l.panes.is_empty());
    assert_eq!(mast_expanded(&r, Hit::MastSidebar), Some(true));
    // The toggle hides it, as in a wide window.
    click_rect(&mut r, l.mast_sidebar);
    let l = r.app.layout();
    assert!(l.sidebar.is_none() && !l.panes.is_empty());
    assert_eq!(mast_expanded(&r, Hit::MastSidebar), Some(false));
}
