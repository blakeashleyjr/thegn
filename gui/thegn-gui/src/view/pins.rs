//! Client-local pinned panes and strip selection.

use thegn_gfx::{ListId, Rect};

use super::{ids, ix_hash};
use crate::app::Focus;
use crate::hit::Hit;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, space, z};
use crate::ui::zone::{BuildCx, Placement, Zone};

#[derive(Default)]
pub struct PinStrip;

fn owns(hit: Hit) -> bool {
    matches!(hit, Hit::PinPane(_))
}

impl Zone for PinStrip {
    fn list(&self) -> ListId {
        ids::PIN_STRIP
    }

    fn name(&self) -> &'static str {
        "pin strip"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.layout.pin_strip.map(|clip| Placement {
            z: z::CHROME,
            clip: Some(clip),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let state = cx.app.session_pin_strip();
        h.rect(cx.layout.pin_strip.unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0)))
            .put(&state.panes)
            .put(&state.selected)
            .put(&(cx.app.focus == Focus::Center));
        for pane in &cx.layout.pin_panes {
            h.put(&pane.id).rect(pane.outer).rect(pane.content);
            if let Some(p) = cx.app.panes.get(&pane.id) {
                h.put(&p.label).put(&p.title).put(&p.interactive);
            }
        }
        ix_hash(h, cx, owns);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some(strip) = cx.layout.pin_strip else {
            return;
        };
        let state = cx.app.session_pin_strip();
        let roles = p.roles();
        let label = p.style(Type::Label);
        p.fill(strip, roles.base);
        for geom in &cx.layout.pin_panes {
            let selected = state.selected == Some(geom.id);
            let background = if selected { roles.selected } else { roles.bar };
            p.fill(geom.outer, roles.base);
            p.fill(geom.header, background);
            let hit = Hit::PinPane(geom.id);
            let id = p.id(&("pin", geom.id));
            p.area(id.child("header"), geom.header, hit);
            p.area(id.child("terminal"), geom.content, Hit::Pane(geom.id));
            let title = cx
                .app
                .panes
                .get(&geom.id)
                .map(|pane| pane.display_title().to_string())
                .unwrap_or_else(|| format!("pane {}", geom.id));
            p.text_fit(
                &title,
                &label,
                geom.header.x + p.sp(space::SM),
                geom.header.y,
                geom.header.h,
                (geom.header.w - 2.0 * p.sp(space::SM)).max(0.0),
                if selected { roles.text } else { roles.text_2 },
            );
            if selected {
                p.rquad(
                    geom.outer,
                    thegn_gfx::Rgba::TRANSPARENT,
                    roles.accent,
                    p.hair(),
                    0.0,
                );
            }
        }
    }
}
