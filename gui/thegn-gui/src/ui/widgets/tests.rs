use thegn_gfx::Rect;

use super::*;
use crate::ui::painter::Interaction;
use crate::ui::testkit::Harness;
use crate::ui::tokens::{Tone, opacity, size};

const R: Rect = Rect::new(100.0, 100.0, 20.0, 20.0);

fn control(p: &Painter<'_>, hit: Hit) -> Control {
    Control::new(p.id("c"), R, hit)
}

/// Paint an icon button under `ix` and report (hover washes, focus rings, regions).
fn icon_button_under(ix: Interaction, enabled: bool) -> (Harness, Response) {
    let mut h = Harness::new(1.0);
    h.ix = ix;
    let r = h.paint(|p| {
        let c = control(p, Hit::NewTab).enabled(enabled);
        let base = p.roles().text_2;
        p.icon_button(c, Icon::Plus, base)
    });
    (h, r)
}

#[test]
fn an_icon_button_has_rest_hover_pressed_focus_and_disabled_looks() {
    let roles = Harness::new(1.0).tokens.roles.clone();
    let (rest, r0) = icon_button_under(Interaction::default(), true);
    assert!(!r0.hovered && !r0.pressed && !r0.focused && r0.enabled);
    assert_eq!(
        rest.quads_of(roles.hover) + rest.quads_of(roles.pressed),
        0,
        "no wash at rest"
    );

    let hover = Interaction {
        hover: Hit::NewTab,
        ..Interaction::default()
    };
    let (h, r1) = icon_button_under(hover, true);
    assert!(r1.hovered && !r1.pressed);
    assert_eq!(h.quads_of(roles.hover), 1, "a hover wash");

    let pressed = Interaction {
        hover: Hit::NewTab,
        pressed: Hit::NewTab,
        ..Interaction::default()
    };
    let (h, r2) = icon_button_under(pressed, true);
    assert!(r2.pressed);
    assert_eq!(
        (h.quads_of(roles.pressed), h.quads_of(roles.hover)),
        (1, 0),
        "pressed replaces hover"
    );

    let focused = Interaction {
        focus: Hit::NewTab,
        ..Interaction::default()
    };
    let (h, r3) = icon_button_under(focused, true);
    assert!(r3.focused);
    assert_eq!(h.quads_of(roles.focus_ring), 1, "a focus ring");

    // Disabled: inert, no wash even under the pointer, no ring, transparent to hits.
    let (h, r4) = icon_button_under(
        Interaction {
            hover: Hit::NewTab,
            focus: Hit::NewTab,
            ..Interaction::default()
        },
        false,
    );
    assert!(!r4.enabled && !r4.hovered && !r4.focused);
    assert_eq!(h.quads_of(roles.hover) + h.quads_of(roles.focus_ring), 0);
    assert!(!h.regions[0].enabled);
    // Its glyph is drawn in the disabled colour.
    let (h_on, _) = icon_button_under(Interaction::default(), true);
    assert_ne!(
        h.list.quads(),
        h_on.list.quads(),
        "disabled differs from enabled"
    );
}

#[test]
fn a_button_is_filled_outlined_or_ghost_and_labels_in_the_disabled_colour_when_inert() {
    let mut h = Harness::new(1.0);
    let roles = h.tokens.roles.clone();
    let rect = Rect::new(10.0, 10.0, 120.0, 28.0);
    for (kind, fill_expected) in [
        (ButtonKind::Filled, roles.accent),
        (ButtonKind::Outline, roles.panel),
    ] {
        h.paint(|p| {
            let c = Control::new(p.id("b"), rect, Hit::MastPalette);
            p.button(c, "Commands", kind);
        });
        assert!(
            h.list.quads().iter().any(|q| q.fill == fill_expected),
            "{kind:?}"
        );
        assert!(!h.list.glyphs().is_empty());
    }
    h.paint(|p| {
        let c = Control::new(p.id("b"), rect, Hit::MastPalette).enabled(false);
        p.button(c, "Commands", ButtonKind::Ghost);
    });
    assert!(
        h.list.glyphs().iter().all(|g| g.color == roles.text_off),
        "disabled label uses the disabled role"
    );
    assert!(!h.regions[0].enabled);
}

#[test]
fn a_chip_tints_in_its_tone_and_only_an_interactive_chip_registers() {
    let mut h = Harness::new(1.0);
    let tone: Tone = h.tokens.roles.success;
    let rect = Rect::new(0.0, 0.0, 100.0, 20.0);
    h.paint(|p| p.chip_box(rect, "connected", tone, true, false));
    assert!(h.regions.is_empty(), "passive");
    assert!(h.list.quads().iter().any(|q| q.fill == tone.bg));
    assert!(h.list.glyphs().iter().all(|g| g.color == tone.fg));
    h.paint(|p| {
        let c = Control::new(p.id("chip"), rect, Hit::PaneMode(1));
        p.chip(c, "OBSERVER", tone, false);
    });
    assert_eq!(h.regions.len(), 1);
    // The width helper is what the painter needs.
    let w = h.paint(|p| p.chip_width("connected", true));
    assert!(w > 40.0 && w == w.ceil());
}

#[test]
fn a_toggle_moves_its_knob_and_fills_with_the_accent_when_on() {
    let mut h = Harness::new(1.0);
    let roles = h.tokens.roles.clone();
    let rect = Rect::new(10.0, 10.0, 32.0, 16.0);
    let knob_x = |h: &Harness| {
        h.list
            .quads()
            .iter()
            .filter(|q| q.fill == roles.on_accent || q.fill == roles.text_2)
            .map(|q| q.rect[0])
            .next()
            .unwrap()
    };
    h.paint(|p| p.toggle(Control::new(p.id("t"), rect, Hit::NewTab), false));
    let off_x = knob_x(&h);
    assert!(
        h.list.quads().iter().all(|q| q.fill != roles.accent),
        "off is not accent"
    );
    h.paint(|p| p.toggle(Control::new(p.id("t"), rect, Hit::NewTab), true));
    let on_x = knob_x(&h);
    assert!(
        h.list.quads().iter().any(|q| q.fill == roles.accent),
        "on is accent"
    );
    assert!(
        on_x > off_x + 8.0,
        "the knob slides right: {off_x} -> {on_x}"
    );
}

#[test]
fn a_selected_row_tints_and_an_unselected_one_only_washes_on_hover() {
    let mut h = Harness::new(1.0);
    let roles = h.tokens.roles.clone();
    let row = Rect::new(0.0, 0.0, 200.0, 28.0);
    let band = Rect::new(4.0, 1.0, 192.0, 26.0);
    let sel = h.paint(|p| {
        p.list_row(
            Control::new(p.id("r"), row, Hit::SidebarRow(0)).selected(true),
            band,
            true,
            false,
        )
    });
    assert!(sel.enabled && h.list.quads().iter().any(|q| q.fill == roles.selected));
    assert!(
        h.list.quads().iter().any(|q| q.border.0[3] > 0.0),
        "a focused list outlines its selection"
    );
    h.paint(|p| {
        p.list_row(
            Control::new(p.id("r"), row, Hit::SidebarRow(0)).selected(true),
            band,
            false,
            false,
        )
    });
    assert!(
        h.list.quads().iter().all(|q| q.border.0[3] == 0.0),
        "an unfocused list does not"
    );
    h.paint(|p| {
        p.list_row(
            Control::new(p.id("r"), row, Hit::SidebarRow(0)),
            band,
            true,
            false,
        )
    });
    assert!(h.list.quads().is_empty(), "an idle row paints nothing");
    h.paint(|p| {
        p.list_row(
            Control::new(p.id("r"), row, Hit::SidebarRow(0)),
            band,
            true,
            true,
        )
    });
    assert_eq!(
        h.quads_of(roles.hover),
        1,
        "`hot` (a child is hovered) washes the row"
    );
    h.ix = Interaction {
        hover: Hit::SidebarRow(0),
        pressed: Hit::SidebarRow(0),
        ..Interaction::default()
    };
    h.paint(|p| {
        p.list_row(
            Control::new(p.id("r"), row, Hit::SidebarRow(0)),
            band,
            true,
            false,
        )
    });
    assert_eq!(h.quads_of(roles.pressed), 1);
}

#[test]
fn a_tab_merges_into_the_surface_when_active_and_washes_when_hovered() {
    let mut h = Harness::new(1.0);
    let roles = h.tokens.roles.clone();
    let rect = Rect::new(0.0, 0.0, 160.0, 36.0);
    h.paint(|p| {
        p.tab_shell(
            Control::new(p.id("t"), rect, Hit::Tab(0)).selected(true),
            true,
        )
    });
    assert!(
        h.list.quads().iter().any(|q| q.fill == roles.base),
        "the active tab is the content surface"
    );
    assert!(
        h.list.quads().iter().any(|q| q.fill == roles.accent),
        "with an accent bar"
    );
    h.paint(|p| p.tab_shell(Control::new(p.id("t"), rect, Hit::Tab(0)), false));
    assert!(
        h.list
            .quads()
            .iter()
            .all(|q| q.fill != roles.accent && q.fill != roles.base)
    );
    h.ix.hover = Hit::Tab(0);
    h.paint(|p| p.tab_shell(Control::new(p.id("t"), rect, Hit::Tab(0)), false));
    assert_eq!(h.quads_of(roles.hover), 1);
}

#[test]
fn a_split_handle_is_an_exact_region_and_shows_a_line_only_when_hot() {
    let mut h = Harness::new(1.0);
    let roles = h.tokens.roles.clone();
    let hit_rect = Rect::new(400.0, 0.0, 8.0, 600.0);
    let line = Rect::new(403.0, 0.0, 1.0, 600.0);
    let within = Rect::new(0.0, 0.0, 800.0, 600.0);
    h.paint(|p| {
        p.split_handle(
            Control::new(p.id("s"), hit_rect, Hit::Splitter(0)),
            line,
            false,
            within,
        )
    });
    assert_eq!(
        h.regions[0].rect, hit_rect,
        "thin on purpose: not grown to the minimum target"
    );
    assert_eq!(h.quads_of(roles.accent), 0);
    h.ix.hover = Hit::Splitter(0);
    h.paint(|p| {
        p.split_handle(
            Control::new(p.id("s"), hit_rect, Hit::Splitter(0)),
            line,
            false,
            within,
        )
    });
    assert_eq!(h.quads_of(roles.accent), 1);
    h.ix.hover = Hit::None;
    h.paint(|p| {
        p.split_handle(
            Control::new(p.id("s"), hit_rect, Hit::Splitter(0)),
            line,
            true,
            within,
        )
    });
    assert_eq!(
        h.quads_of(roles.accent),
        1,
        "dragging shows it even when the pointer left"
    );
}

#[test]
fn a_scrollbar_only_appears_when_it_overflows_and_is_visible_and_tracks_the_offset() {
    let mut h = Harness::new(1.0);
    let track = Rect::new(0.0, 0.0, 200.0, 400.0);
    h.paint(|p| p.scrollbar(track, 300.0, 0.0, true));
    assert!(h.list.quads().is_empty(), "content fits: no bar");
    h.paint(|p| p.scrollbar(track, 1200.0, 0.0, false));
    assert!(
        h.list.quads().is_empty(),
        "hidden until hovered or scrolled"
    );
    h.paint(|p| p.scrollbar(track, 1200.0, 0.0, true));
    let top = h.list.quads()[0];
    h.paint(|p| p.scrollbar(track, 1200.0, 800.0, true));
    let bottom = h.list.quads()[0];
    assert!(bottom.rect[1] > top.rect[1]);
    assert!(
        (bottom.rect[1] + bottom.rect[3] - 400.0).abs() <= 1.0,
        "at max scroll the thumb reaches the end"
    );
    assert!(
        top.rect[3] >= size::MIN_HIT,
        "the thumb never shrinks below a grabbable size"
    );
}

#[test]
fn a_section_header_draws_its_title_and_right_aligned_count() {
    let mut h = Harness::new(1.0);
    h.paint(|p| {
        let c = p.roles().text_3;
        p.section_header("WORKTREES", Some("7"), 10.0, 0.0, 200.0, 36.0, c);
    });
    assert!(h.list.glyphs().len() >= 2);
    let max_x = h
        .list
        .glyphs()
        .iter()
        .map(|g| g.rect[0] + g.rect[2])
        .fold(0.0, f32::max);
    assert!(
        max_x <= 210.5 && max_x > 190.0,
        "the count hugs the right edge: {max_x}"
    );
}

#[test]
fn icons_draw_inside_their_rectangle() {
    let mut h = Harness::new(2.0);
    let r = Rect::new(100.0, 100.0, 40.0, 40.0);
    for ic in [
        Icon::Close,
        Icon::Plus,
        Icon::More,
        Icon::SplitRight,
        Icon::SplitDown,
        Icon::Fit { on: true },
        Icon::Fit { on: false },
        Icon::SidebarToggle { on: true },
        Icon::PanelToggle { on: false },
        Icon::ChevronRight,
        Icon::ChevronDown,
    ] {
        h.paint(|p| {
            let c = p.roles().text;
            p.icon(ic, r, c);
        });
        assert!(
            !h.list.quads().is_empty() || !h.list.glyphs().is_empty(),
            "{ic:?} draws something"
        );
        for q in h.quad_rects() {
            assert!(
                q.x >= r.x - 1.0
                    && q.y >= r.y - 1.0
                    && q.x + q.w <= r.x + r.w + 1.0
                    && q.y + q.h <= r.y + r.h + 1.0,
                "{ic:?}: {q:?}"
            );
        }
    }
}

/// The reported bug: the "+" rendered as a speck (a fixed 5 px mark in a 16 px
/// box). It is now two vector quads spanning most of the icon box.
#[test]
fn the_plus_spans_most_of_its_icon_box_as_vector_quads() {
    for scale in [1.0, 2.0, 3.0] {
        let mut h = Harness::new(scale);
        let r = Rect::new(100.0, 100.0, 24.0 * scale, 24.0 * scale);
        h.paint(|p| {
            let c = p.roles().text;
            p.icon(Icon::Plus, r, c);
        });
        assert!(h.list.glyphs().is_empty(), "no font glyph");
        let quads = h.quad_rects();
        assert_eq!(quads.len(), 2, "a horizontal and a vertical bar");
        let box_w = icon::MD * scale;
        let widest = quads.iter().map(|q| q.w.max(q.h)).fold(0.0, f32::max);
        assert!(
            widest >= box_w * 0.55,
            "scale {scale}: the mark is {widest}px in a {box_w}px box"
        );
    }
}

#[test]
fn a_badge_and_the_empty_state_use_the_tokens() {
    let mut h = Harness::new(1.0);
    let tone = h.tokens.roles.info;
    let b = h.paint(|p| {
        let ty = p.style(Type::Label);
        let w = p.badge_width("scrolled · 4 lines", &ty);
        let b = p.badge("scrolled · 4 lines", &ty, 10.0, 0.0, 28.0, tone);
        assert_eq!(b.w, w);
        b
    });
    assert_eq!(b.h, size::CHIP_H);
    h.paint(|p| {
        let c = p.roles().text_2;
        p.empty_state(
            Rect::new(0.0, 0.0, 300.0, 200.0),
            "No worktrees",
            &["Create one to get started"],
            c,
        );
    });
    assert!(h.list.glyphs().len() > 10);
    let _ = opacity::TINT;
}
