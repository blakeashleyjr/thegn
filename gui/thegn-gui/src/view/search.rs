//! The focused pane's incremental scrollback search box.

use thegn_gfx::ListId;

use crate::app::search;
use crate::hit::Hit;
use crate::surfaces::SurfaceHit;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Elevation, Type, radius, space, z};
use crate::ui::zone::{BuildCx, Placement, Zone};

/// The small query box painted inside the pane being searched.
#[derive(Default)]
pub struct PaneOverlay;

impl Zone for PaneOverlay {
    fn list(&self) -> ListId {
        ListId::Zone(24)
    }

    fn name(&self) -> &'static str {
        "pane search"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        let state = cx.app.search()?;
        let pane = cx.layout.panes.iter().find(|pane| pane.id == state.pane)?;
        Some(Placement {
            z: z::PANE_TOP,
            clip: Some(pane.content),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let Some(state) = cx.app.search() else { return };
        let Some(pane) = cx.layout.panes.iter().find(|pane| pane.id == state.pane) else {
            return;
        };
        h.rect(search::search_box(pane.content, cx.layout.scale))
            .put(&state.input.text())
            .put(&state.input.caret())
            .put(&state.input.selection())
            .put(&state.label())
            .put(&state.error);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some(state) = cx.app.search() else { return };
        let Some(pane) = cx.layout.panes.iter().find(|pane| pane.id == state.pane) else {
            return;
        };
        let r = search::search_box(pane.content, cx.layout.scale);
        let roles = p.roles();
        p.shadow(r, radius::MD, Elevation::E2);
        p.rquad(r, roles.overlay, roles.border, p.hair(), radius::MD);
        let id = p.id("pane-search-input");
        p.name(id, &format!("Search this pane, {}", state.input.text()));
        p.area(id, r, Hit::Surface(SurfaceHit::Search));
        p.text_input(r, &state.input, "Search this pane…", true);
        if !state.label().is_empty() {
            let label = p.style(Type::Label);
            p.text_right(
                &state.label(),
                &label,
                r.x + r.w - p.sp(space::SM),
                r.y,
                r.h,
                state
                    .error
                    .as_ref()
                    .map_or(roles.text_2, |_| roles.error.fg),
            );
        }
    }
}
