//! Resize handles: the split borders between panes and the side panels'
//! edges. They straddle zones, so they live in their own list above the
//! panes, where their regions win the hit test.

use thegn_gfx::{ListId, Rect};

use super::{ids, ix_hash};
use crate::hit::Hit;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::z;
use crate::ui::widgets::Control;
use crate::ui::zone::{BuildCx, Placement, Zone};

/// The handles zone.
#[derive(Default)]
pub struct Handles;

fn owns(h: Hit) -> bool {
    matches!(h, Hit::Splitter(_) | Hit::SidebarEdge | Hit::PanelEdge)
}

/// The hairline centred in a vertical edge's hit rectangle.
fn edge_line(edge: Rect, hair: f32) -> Rect {
    Rect::new(
        (edge.x + (edge.w - hair) / 2.0).floor(),
        edge.y,
        hair,
        edge.h,
    )
}

impl Zone for Handles {
    fn list(&self) -> ListId {
        ids::HANDLES
    }

    fn name(&self) -> &'static str {
        "handles"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        let l = cx.layout;
        (!l.splitters.is_empty() || l.sidebar_edge.is_some() || l.panel_edge.is_some()).then_some(
            Placement {
                z: z::PANE_TOP + 1,
                clip: None,
                translate: [0.0, 0.0],
            },
        )
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let l = cx.layout;
        h.opt_rect(l.sidebar_edge)
            .opt_rect(l.panel_edge)
            .rect(l.center);
        for s in &l.splitters {
            h.rect(s.hit).rect(s.line);
        }
        ix_hash(h, cx, owns);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let l = cx.layout;
        for (i, sp) in l.splitters.iter().enumerate() {
            let hit = Hit::Splitter(i);
            let id = p.id(&("split", i));
            let dragging = cx.ix.pressed == hit;
            p.split_handle(Control::new(id, sp.hit, hit), sp.line, dragging, l.center);
        }
        let hair = p.hair();
        for (edge, hit, key) in [
            (l.sidebar_edge, Hit::SidebarEdge, "sidebar edge"),
            (l.panel_edge, Hit::PanelEdge, "panel edge"),
        ] {
            if let Some(e) = edge {
                let id = p.id(key);
                let dragging = cx.ix.pressed == hit;
                p.split_handle(Control::new(id, e, hit), edge_line(e, hair), dragging, e);
            }
        }
    }
}
