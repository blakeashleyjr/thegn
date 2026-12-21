//! The theme builder overlay: the controls (base preset, name, save, reset),
//! one status line, and a row per colour role.
//!
//! A row is a swatch, the role's name, its hex value (an editable field on the
//! selected row, with lighter and darker buttons beside it) and how legible the
//! role is against the surfaces it is drawn on, with the AA verdict. The whole
//! app behind and around the box is drawn in the draft theme while it is
//! edited, so the box itself is a live sample of what is being made.

use thegn_gfx::Rect;

use super::search_global::{FieldSpec, input_field};
use super::surface::frame;
use crate::app::App;
use crate::app::theme_builder_ops::code;
use crate::hit::Hit;
use crate::surfaces::SurfaceHit;
use crate::surfaces::geom::{self, Geom};
use crate::surfaces::theme_builder::{Builder, Field, Need, layout, need, readout};
use crate::theme::{Role, hex};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, radius, size, space};
use crate::ui::widgets::{ButtonKind, Control};

const HINT: &str = "\u{2191}/\u{2193} role \u{b7} type #rrggbb \u{b7} Alt+\u{2191}/\u{2193} lighter/darker \u{b7} Alt+\u{2190}/\u{2192} base \u{b7} Tab name \u{b7} Ctrl+S save \u{b7} Ctrl+R reset \u{b7} Esc cancel";

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, b: &Builder, _app: &App) {
    let crumb = if b.dirty() {
        format!("{} (edited)", b.base)
    } else {
        b.base.clone()
    };
    frame(p, g, "Theme builder", Some(&crumb), HINT);
    let scale = p.tokens().scale.max(f32::EPSILON);
    let (controls, status, list) = geom::builder_areas(g.body, scale);
    controls_row(p, controls, b);
    status_line(p, status, b);
    role_rows(p, list, b);
}

/// Base preset, name field, Save and Reset. In a narrow box only the name and
/// Save are drawn; the base and Reset stay on their keys.
fn controls_row(p: &mut Painter<'_>, row: Rect, b: &Builder) {
    let roles = p.roles();
    let gap = p.sp(space::SM);
    let pad = p.sp(space::MD);
    let label = p.style(Type::Label);
    let wide = row.w >= p.px(layout::WIDE);
    let save_w = p.measure("Save", &label) + 2.0 * pad;
    let reset_w = p.measure("Reset", &label) + 2.0 * pad;
    let mut x = row.x;
    let mut right = row.x + row.w;
    let name_ok = b.name_problem().is_none();

    let save = Rect::new(right - save_w, row.y, save_w, row.h);
    let id = p.id("builder-save");
    p.name(
        id,
        if name_ok {
            "Save theme"
        } else {
            "Save theme (give it a name first)"
        },
    );
    p.button(
        Control::new(id, save, Hit::Surface(SurfaceHit::Action(code::SAVE))).enabled(name_ok),
        "Save",
        ButtonKind::Filled,
    );
    right = save.x - gap;
    if wide {
        let reset = Rect::new(right - reset_w, row.y, reset_w, row.h);
        let id = p.id("builder-reset");
        p.name(id, "Reset to the base theme");
        p.button(
            Control::new(id, reset, Hit::Surface(SurfaceHit::Action(code::RESET))),
            "Reset",
            ButtonKind::Outline,
        );
        right = reset.x - gap;

        // ‹ base ›
        let side = row.h;
        let base_w = (p.measure(&b.base, &label) + 2.0 * pad)
            .clamp(p.px(layout::BASE_MIN), p.px(layout::BASE_MAX));
        let prev = Rect::new(x, row.y, side, row.h);
        let id = p.id("builder-base-prev");
        p.name(id, "Previous base theme");
        p.button(
            Control::new(id, prev, Hit::Surface(SurfaceHit::Action(code::BASE_PREV))),
            "\u{2039}",
            ButtonKind::Outline,
        );
        let chip = Rect::new(prev.x + prev.w + gap, row.y, base_w, row.h);
        let cid = p.id("builder-base");
        p.name(cid, &format!("Base theme: {}", b.base));
        p.area(cid, chip, Hit::Surface(SurfaceHit::Panel));
        p.rquad(chip, roles.base, roles.border, p.hair(), radius::MD);
        p.text_fit(
            &b.base,
            &label,
            chip.x + pad,
            chip.y,
            chip.h,
            (chip.w - 2.0 * pad).max(0.0),
            roles.text,
        );
        let next = Rect::new(chip.x + chip.w + gap, row.y, side, row.h);
        let id = p.id("builder-base-next");
        p.name(id, "Next base theme");
        p.button(
            Control::new(id, next, Hit::Surface(SurfaceHit::Action(code::BASE_NEXT))),
            "\u{203a}",
            ButtonKind::Outline,
        );
        x = next.x + next.w + gap;
    }
    let field = Rect::new(x, row.y, (right - x).max(0.0), row.h);
    let invalid = !b.name.text().is_empty() && b.name_problem().is_some();
    input_field(
        p,
        field,
        &b.name,
        FieldSpec {
            name: "Theme name",
            placeholder: "Name to save as (a-z 0-9 - _)",
            focused: b.focus == Field::Name,
            invalid,
        },
        Hit::Surface(SurfaceHit::Action(code::NAME)),
    );
}

/// The notice, or else how the selected role reads.
fn status_line(p: &mut Painter<'_>, band: Rect, b: &Builder) {
    let roles = p.roles();
    let caption = p.style(Type::Label);
    let name_problem = (b.focus == Field::Name && !b.name.text().is_empty())
        .then(|| b.name_problem())
        .flatten();
    let (text, color) = match &b.notice {
        _ if name_problem.is_some() => (name_problem.unwrap_or_default(), roles.error.fg),
        Some(n) if n.problem => (n.text.clone(), roles.error.fg),
        Some(n) => (n.text.clone(), roles.success.fg),
        None => {
            let r = b.readout();
            (
                r.sentence(b.role()),
                if r.pass() {
                    roles.text_2
                } else {
                    roles.warn.fg
                },
            )
        }
    };
    let id = p.id("builder-status");
    p.area(id, band, Hit::Surface(SurfaceHit::Panel));
    p.name(id, &text);
    p.text_fit(&text, &caption, band.x, band.y, band.h, band.w, color);
}

/// One row per role, scrolled by `b.top`.
fn role_rows(p: &mut Painter<'_>, list: Rect, b: &Builder) {
    let roles = p.roles();
    let row_h = p.px(geom::BUILDER_ROW_H);
    let visible = geom::capacity(list, row_h);
    let total = Role::ALL.len();
    let gutter = if visible < total {
        p.px(size::SCROLLBAR) + p.sp(space::SM)
    } else {
        0.0
    };
    let (body, label_style) = (p.style(Type::Body), p.style(Type::Label));
    let pad = p.sp(space::MD);
    let gap = p.sp(space::SM);
    let top = b.top.min(total.saturating_sub(visible));
    for (k, rect) in geom::rows(
        Rect::new(list.x, list.y, (list.w - gutter).max(0.0), list.h),
        row_h,
        top,
        total,
    )
    .iter()
    .enumerate()
    {
        let i = top + k;
        let role = Role::ALL[i];
        let color = role.get(&b.draft);
        let r = readout(&b.draft, role);
        let selected = i == b.selected;
        let id = p.id(&("builder-role", i));
        p.name(
            id,
            &format!("{}, {}, {}", role.label(), hex(color), r.label()),
        );
        p.list_row(
            Control::new(
                id,
                *rect,
                Hit::Surface(SurfaceHit::Row(u16::try_from(i).unwrap_or(u16::MAX))),
            )
            .selected(selected),
            *rect,
            true,
            false,
        );

        // The swatch: the colour itself; for text roles, "Aa" in the colour on
        // the page background, so the contrast figure can be seen.
        let side = (rect.h - 2.0 * p.sp(space::XS)).max(0.0);
        let tile = Rect::new(
            rect.x + pad,
            rect.y + (rect.h - side) / 2.0,
            (side * layout::SWATCH_ASPECT).round(),
            side,
        );
        match need(role) {
            Need::Text => {
                p.rquad(tile, b.draft.bg0, roles.border, p.hair(), radius::SM);
                p.text_center("Aa", &label_style, tile.x, tile.w, tile.y, tile.h, color);
            }
            Need::NonText => p.rquad(tile, color, roles.border, p.hair(), radius::SM),
            Need::Surface => {
                p.rquad(tile, color, roles.border, p.hair(), radius::SM);
                p.text_center(
                    "Aa",
                    &label_style,
                    tile.x,
                    tile.w,
                    tile.y,
                    tile.h,
                    b.draft.text,
                );
            }
        }

        let inner = (rect.w - 2.0 * pad - tile.w - gap - gap - gap).max(0.0);
        let label_w = inner * layout::LABEL_FRAC;
        let hex_w = inner * layout::HEX_FRAC;
        let contrast_w = inner - label_w - hex_w;
        let x_label = tile.x + tile.w + gap;
        p.text_fit(
            role.label(),
            &body,
            x_label,
            rect.y,
            rect.h,
            label_w,
            if selected { roles.text } else { roles.text_2 },
        );

        let x_hex = x_label + label_w + gap;
        if selected {
            let btn = (rect.h - p.sp(space::XS)).round();
            let buttons = hex_w >= p.px(layout::NUDGE_ROOM);
            let field_w = if buttons {
                hex_w - 2.0 * btn - 2.0 * gap
            } else {
                hex_w
            };
            let field = Rect::new(
                x_hex,
                rect.y + p.sp(space::XXS),
                field_w.max(0.0),
                rect.h - 2.0 * p.sp(space::XXS),
            );
            input_field(
                p,
                field,
                &b.hex,
                FieldSpec {
                    name: "Hex value",
                    placeholder: "#rrggbb",
                    focused: b.focus == Field::Hex,
                    invalid: !b.hex_valid(),
                },
                Hit::Surface(SurfaceHit::Search),
            );
            if buttons {
                for (n, (glyph, act, name)) in [
                    ("\u{2212}", code::DARKER, "Darker"),
                    ("+", code::LIGHTER, "Lighter"),
                ]
                .into_iter()
                .enumerate()
                {
                    let at = Rect::new(
                        field.x + field.w + gap + n as f32 * (btn + gap),
                        rect.y + (rect.h - btn) / 2.0,
                        btn,
                        btn,
                    );
                    let bid = p.id(&("builder-nudge", n));
                    p.name(bid, name);
                    p.button(
                        Control::new(bid, at, Hit::Surface(SurfaceHit::Action(act))),
                        glyph,
                        ButtonKind::Outline,
                    );
                }
            }
        } else {
            p.text_fit(
                &hex(color),
                &body,
                x_hex,
                rect.y,
                rect.h,
                hex_w,
                roles.text_3,
            );
        }

        let tone = if r.pass() {
            roles.success.fg
        } else {
            roles.error.fg
        };
        let verdict = if contrast_w >= p.px(layout::VERDICT_ROOM) {
            r.label()
        } else {
            format!(
                "{} {}",
                r.ratio_label(),
                if r.pass() { "\u{2713}" } else { "\u{2717}" }
            )
        };
        let x_contrast = x_hex + hex_w + gap;
        let w = p.measure(&verdict, &label_style).min(contrast_w);
        p.text_fit(
            &verdict,
            &label_style,
            (x_contrast + contrast_w - w).max(x_contrast),
            rect.y,
            rect.h,
            contrast_w,
            tone,
        );
    }
    p.scrollbar(
        list,
        p.px(geom::BUILDER_ROW_H) * total as f32,
        p.px(geom::BUILDER_ROW_H) * top as f32,
        true,
    );
}
