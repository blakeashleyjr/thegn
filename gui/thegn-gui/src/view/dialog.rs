//! The sidebar's dialogs and its context menu: layers over the page.
//!
//! A dialog is a modal over a scrim (its own display lists, so the panes
//! underneath stay incremental); the context menu is a popup with no scrim.
//! Both are painted from the geometry their models compute (`app::dialog`,
//! `app::menu`), which is also what the pointer is hit-tested against, and
//! every colour and size is a token.

use thegn_gfx::{ListId, Rect, Rgba};

use super::{ids, ix_hash};
use crate::app::dialog::{Dialog, Field, Focus, Role};
use crate::app::menu::Menu;
use crate::hit::Hit;
use crate::layout::inset;
use crate::ui::hash::InputHasher;
use crate::ui::painter::{Painter, Sense};
use crate::ui::tokens::{Elevation, Type, radius, size, space, z};
use crate::ui::widgets::{ButtonKind, Control};
use crate::ui::zone::{BuildCx, Placement, Tracked, Zone};

/// The dialog's scrim.
#[derive(Default)]
pub struct DialogScrim;

impl Zone for DialogScrim {
    fn list(&self) -> ListId {
        ids::DIALOG_SCRIM
    }

    fn name(&self) -> &'static str {
        "dialog scrim"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        // Above a surface and below the dialog: a dialog asked from inside a
        // surface dims that surface too.
        cx.app.dialog.is_some().then_some(Placement {
            z: z::DIALOG_SCRIM,
            clip: None,
            translate: [0.0, 0.0],
        })
    }

    fn opacity(&mut self, cx: &BuildCx<'_>) -> f32 {
        cx.app.motion.palette_opacity()
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        h.rect(cx.layout.window);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let scrim = p.roles().scrim;
        p.fill(cx.layout.window, scrim);
    }
}

/// The dialog box.
pub struct DialogBox {
    dialog: Tracked<Option<Dialog>>,
}

impl Default for DialogBox {
    fn default() -> Self {
        Self {
            dialog: Tracked::new(),
        }
    }
}

impl Zone for DialogBox {
    fn list(&self) -> ListId {
        ids::DIALOG
    }

    fn name(&self) -> &'static str {
        "dialog"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.app.dialog.as_ref().map(|d| Placement {
            z: z::DIALOG,
            clip: Some(d.geom(cx.layout.window, cx.app.scale).clip),
            translate: [0.0, 0.0],
        })
    }

    fn opacity(&mut self, cx: &BuildCx<'_>) -> f32 {
        cx.app.motion.palette_opacity()
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        h.rect(cx.layout.window)
            .put(&self.dialog.observe(&cx.app.dialog));
        ix_hash(h, cx, Hit::is_overlay);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        if let Some(d) = &cx.app.dialog {
            paint_dialog(p, d, cx.layout.window, cx.app.scale);
        }
    }
}

fn paint_dialog(p: &mut Painter<'_>, d: &Dialog, window: Rect, scale: f32) {
    let roles = p.roles();
    let hair = p.hair();
    let g = d.geom(window, scale);
    p.shadow(g.panel, radius::LG, Elevation::E3);
    p.rquad(g.panel, roles.overlay, roles.border, hair, radius::LG);
    let bid = p.id("box");
    p.area(bid, g.panel, Hit::DialogBox);
    let (body, label, head) = (
        p.style(Type::Body),
        p.style(Type::Label),
        p.bold(Type::Title),
    );
    p.text_fit(
        &d.title, &head, g.title.x, g.title.y, g.title.h, g.title.w, roles.text,
    );
    for (r, line) in g.lines.iter().zip(&g.text) {
        p.text_fit(line, &body, r.x, r.y, r.h, r.w, roles.text_2);
    }
    for (i, (field, (name, ctl))) in d.fields.iter().zip(&g.fields).enumerate() {
        let id = p.id(&("field", i));
        let focused = d.focus == Focus::Field(i);
        match field {
            Field::Text {
                label: text,
                input,
                placeholder,
                enabled,
            } => {
                p.text_fit(text, &label, name.x, name.y, name.h, name.w, roles.text_3);
                p.interactive(
                    id,
                    *ctl,
                    Hit::DialogField(i),
                    Sense {
                        enabled: *enabled,
                        focusable: true,
                    },
                );
                let edge = if focused { roles.accent } else { roles.border };
                p.rquad(*ctl, roles.raised, edge, hair, radius::MD);
                let pad = p.sp(space::MD);
                p.text_input(
                    inset(*ctl, pad, 0.0, pad, 0.0),
                    input,
                    placeholder,
                    focused && *enabled,
                );
            }
            Field::Choice {
                label: text,
                options,
                index,
            } => {
                p.text_fit(text, &label, name.x, name.y, name.h, name.w, roles.text_3);
                let r = p.interactive(id, *ctl, Hit::DialogField(i), Sense::CONTROL);
                let edge = if focused { roles.accent } else { roles.border };
                p.rquad(*ctl, roles.raised, edge, hair, radius::MD);
                p.state_wash(&r, radius::MD);
                let pad = p.sp(space::MD);
                let value = options.get(*index).map_or("", String::as_str);
                p.text_center(
                    &format!("‹   {value}   ›"),
                    &body,
                    ctl.x + pad,
                    ctl.w - 2.0 * pad,
                    ctl.y,
                    ctl.h,
                    roles.text,
                );
            }
            Field::Toggle { label: text, on } => {
                let tw = p.px(size::TOGGLE_W);
                let gap = p.sp(space::MD);
                p.text_fit(
                    text,
                    &body,
                    ctl.x,
                    ctl.y,
                    ctl.h,
                    ctl.w - tw - gap,
                    roles.text_2,
                );
                let track = Rect::new(ctl.x + ctl.w - tw, ctl.y, tw, ctl.h);
                p.toggle(Control::new(id, track, Hit::DialogField(i)), *on);
            }
        }
    }
    if let (Some(pick), Some(list)) = (&d.pick, &g.list) {
        p.rquad(list.area, roles.raised, roles.border_soft, hair, radius::MD);
        if pick.items.is_empty() {
            p.text_center(
                "No matches",
                &body,
                list.area.x,
                list.area.w,
                list.area.y,
                list.area.h.min(p.px(size::PALETTE_ITEM_H)),
                roles.text_3,
            );
        }
        let mono = p.style(Type::MonoLabel);
        for (r, rect) in list.rows.iter().enumerate() {
            let idx = list.first + r;
            let Some(item) = pick.items.get(idx) else {
                break;
            };
            let sel = idx == pick.selected;
            let rid = p.id(&("item", idx));
            p.list_row(
                Control::new(rid, *rect, Hit::DialogItem(r)).selected(sel),
                *rect,
                d.focus == Focus::List,
                false,
            );
            let pad = p.sp(space::MD);
            let mut right = rect.x + rect.w - pad;
            if !item.hint.is_empty() {
                let hw = p.text_right(&item.hint, &mono, right, rect.y, rect.h, roles.text_3);
                right -= hw + pad;
            }
            let tx = rect.x + pad;
            p.text_fit(
                &item.label,
                &body,
                tx,
                rect.y,
                rect.h,
                right - tx,
                if sel { roles.text } else { roles.text_2 },
            );
        }
    }
    if let Some(e) = &d.error {
        p.text_fit(
            e,
            &label,
            g.status.x,
            g.status.y,
            g.status.h,
            g.status.w,
            roles.error.fg,
        );
    } else if let Some(b) = &d.busy {
        p.text_fit(
            b,
            &label,
            g.status.x,
            g.status.y,
            g.status.h,
            g.status.w,
            roles.accent_text,
        );
    }
    for (i, (b, rect)) in d.buttons.iter().zip(&g.buttons).enumerate() {
        let c = Control::new(p.id(&("button", i)), *rect, Hit::DialogButton(i)).enabled(b.enabled);
        match b.role {
            Role::Primary => {
                p.button(c, &b.label, ButtonKind::Filled);
            }
            Role::Plain => {
                p.button(c, &b.label, ButtonKind::Outline);
            }
            Role::Danger => danger_button(p, c, &b.label),
        }
    }
}

/// A destructive answer: the error tone, outlined, never the accent.
fn danger_button(p: &mut Painter<'_>, c: Control, label: &str) {
    let r = p.interactive(c.id, c.rect, c.hit, c.sense);
    let tone = p.roles().error;
    let hair = p.hair();
    let (fill, line, text) = if r.enabled {
        (tone.bg, tone.line, tone.fg)
    } else {
        (Rgba::TRANSPARENT, p.roles().border, p.roles().text_off)
    };
    p.rquad(c.rect, fill, line, hair, radius::MD);
    p.state_wash(&r, radius::MD);
    let ty = p.style(Type::Label);
    let pad = p.sp(space::SM);
    p.text_center(
        label,
        &ty,
        c.rect.x + pad,
        c.rect.w - 2.0 * pad,
        c.rect.y,
        c.rect.h,
        text,
    );
    if r.focused {
        p.focus_ring(c.rect, radius::MD);
    }
}

/// The row context menu.
pub struct MenuBox {
    menu: Tracked<Option<Menu>>,
}

impl Default for MenuBox {
    fn default() -> Self {
        Self {
            menu: Tracked::new(),
        }
    }
}

impl Zone for MenuBox {
    fn list(&self) -> ListId {
        ids::MENU
    }

    fn name(&self) -> &'static str {
        "context menu"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.app.menu.is_some().then_some(Placement {
            z: z::MENU,
            clip: None,
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        h.rect(cx.layout.window)
            .put(&self.menu.observe(&cx.app.menu));
        ix_hash(h, cx, Hit::is_overlay);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some(m) = &cx.app.menu else { return };
        let roles = p.roles();
        let hair = p.hair();
        let g = m.geom(cx.layout.window, cx.app.scale);
        p.shadow(g.panel, radius::MD, Elevation::E3);
        p.rquad(g.panel, roles.overlay, roles.border, hair, radius::MD);
        let bid = p.id("box");
        p.area(bid, g.panel, Hit::MenuBox);
        let (body, mono) = (p.style(Type::Body), p.style(Type::MonoLabel));
        let pad = p.sp(space::MD);
        for (i, (item, rect)) in m.items.iter().zip(&g.rows).enumerate() {
            if item.gap_before {
                p.hline(
                    rect.x + pad,
                    rect.y - p.sp(space::XS),
                    rect.w - 2.0 * pad,
                    roles.border_soft,
                );
            }
            let sel = m.selected == Some(i);
            let id = p.id(&("item", i));
            let c = Control::new(id, *rect, Hit::MenuItem(i))
                .enabled(item.enabled)
                .selected(sel);
            p.list_row(c, *rect, true, false);
            let (fg, quiet) = match (item.enabled, item.danger) {
                (false, _) => (roles.text_off, roles.text_off),
                (true, true) => (roles.error.fg, roles.text_3),
                (true, false) => (if sel { roles.text } else { roles.text_2 }, roles.text_3),
            };
            let tx = rect.x + pad;
            let mut right = rect.x + rect.w - pad;
            let note = if item.enabled {
                item.hint.as_deref()
            } else {
                item.reason.as_deref()
            };
            if let Some(n) = note {
                // The label is never hidden by its note: the note gives way.
                let room = (right - tx - p.measure(&item.label, &body) - pad).max(0.0);
                let w = p.measure(n, &mono).min(room);
                if w > 0.0 {
                    p.text_fit(n, &mono, right - w, rect.y, rect.h, w, quiet);
                    right -= w + pad;
                }
            }
            p.text_fit(&item.label, &body, tx, rect.y, rect.h, right - tx, fg);
        }
    }
}
