//! The worktree drawer's frame: its header and focus ring. The terminal grid
//! inside is an ordinary pane list, drawn like any other pane's.

use thegn_gfx::{ListId, Rgba};

use super::ix_hash;
use crate::app::Focus;
use crate::app::drawer_ops::DRAWER_PANE;
use crate::hit::Hit;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, space, z};
use crate::ui::zone::{BuildCx, Placement, Zone};

/// The drawer frame's display list. Not part of [`super::ids::ALL`]: it exists
/// only while a drawer is open, and the engine drops its list when the zone has
/// no placement.
pub const DRAWER: ListId = ListId::Zone(64);

fn owns(hit: Hit) -> bool {
    matches!(hit, Hit::PaneHeader(DRAWER_PANE))
}

/// The zone.
#[derive(Default)]
pub struct Drawer;

impl Zone for Drawer {
    fn list(&self) -> ListId {
        DRAWER
    }

    fn name(&self) -> &'static str {
        "drawer"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.layout.drawer.map(|g| Placement {
            z: z::CHROME,
            clip: Some(g.outer),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let Some(g) = cx.layout.drawer else { return };
        h.put(&g.id).rect(g.outer).rect(g.header).rect(g.content);
        h.put(&cx.app.drawer_title())
            .put(&(cx.app.focus == Focus::Center))
            .put(&(cx.app.input_target_id() == Some(DRAWER_PANE)));
        ix_hash(h, cx, owns);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some(g) = cx.layout.drawer else { return };
        let roles = p.roles();
        let focused =
            cx.app.focus == Focus::Center && cx.app.input_target_id() == Some(DRAWER_PANE);
        p.fill(g.outer, roles.base);
        p.fill(g.header, if focused { roles.selected } else { roles.bar });
        p.hline(
            g.header.x,
            g.header.y + g.header.h - p.hair(),
            g.header.w,
            roles.border_soft,
        );
        let id = p.id("drawer");
        p.area(id, g.outer, Hit::Pane(DRAWER_PANE));
        p.area(id.child("header"), g.header, Hit::PaneHeader(DRAWER_PANE));
        let label = p.style(Type::Label);
        let pad = p.sp(space::SM);
        p.text_fit(
            &cx.app.drawer_title(),
            &label,
            g.header.x + pad,
            g.header.y,
            g.header.h,
            (g.header.w - 2.0 * pad).max(0.0),
            if focused { roles.text } else { roles.text_2 },
        );
        // A rule above it says where the panes end; a ring says who has the keys.
        p.hline(g.outer.x, g.outer.y, g.outer.w, roles.border);
        if focused {
            p.rquad(g.outer, Rgba::TRANSPARENT, roles.accent, p.hair(), 0.0);
        }
    }
}
