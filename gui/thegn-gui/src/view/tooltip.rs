//! Tooltips for icon-only buttons: a non-capturing layer above everything.
//!
//! The app arms a one-shot dwell timer when the pointer rests on a button
//! (`App::tooltip`); this zone draws the bubble next to the element's painted
//! rectangle, which it finds in the hit map.

use thegn_gfx::{ListId, Rect};

use super::ids;
use crate::actions::{UiAction, primary_hint};
use crate::hit::{Hit, PaneButton};
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Elevation, Type, radius, size, space, z};
use crate::ui::zone::{BuildCx, Placement, Zone};

/// The tooltip zone.
#[derive(Default)]
pub struct Tooltip;

/// A tooltip's text, with its key hint when the action has one.
fn label(cx: &BuildCx<'_>, hit: Hit) -> Option<String> {
    let km = cx.app.bindings();
    let with = |name: &str, a: UiAction| {
        let k = primary_hint(km, &a);
        if k.is_empty() {
            name.to_string()
        } else {
            format!("{name}  {k}")
        }
    };
    Some(match hit {
        Hit::MastSidebar => with("Toggle sidebar", UiAction::ToggleSidebar),
        Hit::MastPanel => with("Toggle panel", UiAction::TogglePanel),
        Hit::MastTerminal => with("Terminal zone", UiAction::FocusCenter),
        Hit::MastTui => with("TUI mode", UiAction::EnterTuiMode),
        Hit::NewTab => with("New session", UiAction::NewSession),
        Hit::TabClose(_) => "Close tab".to_string(),
        Hit::Surface(crate::surfaces::SurfaceHit::AppKeys) => with(
            "App keys first is on: click to turn it off",
            UiAction::ToggleAppKeys,
        ),
        Hit::SidebarPlus(_) => "New session in this worktree".to_string(),
        Hit::PaneButton(_, PaneButton::Fit) => "Fit the grid to the pane".to_string(),
        Hit::PaneButton(_, PaneButton::SplitRight) => with("Split right", UiAction::SplitRight),
        Hit::PaneButton(_, PaneButton::SplitDown) => with("Split down", UiAction::SplitDown),
        Hit::PaneButton(_, PaneButton::Close) => with("Close pane", UiAction::ClosePane),
        Hit::PaneButton(_, PaneButton::Overflow) => {
            with("More pane actions", UiAction::OpenPalette)
        }
        _ => return None,
    })
}

impl Zone for Tooltip {
    fn list(&self) -> ListId {
        ids::TOOLTIP
    }

    fn name(&self) -> &'static str {
        "tooltip"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        let (hit, _) = cx.tooltip?;
        label(cx, hit)?;
        Some(Placement {
            z: z::TOOLTIP,
            clip: None,
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        if let Some((hit, anchor)) = cx.tooltip {
            h.put(&hit)
                .rect(anchor)
                .rect(cx.layout.window)
                .put(&label(cx, hit));
        }
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some((hit, anchor)) = cx.tooltip else {
            return;
        };
        let Some(text) = label(cx, hit) else { return };
        let roles = p.roles();
        let ty = p.style(Type::Label);
        let pad = p.sp(space::SM);
        let max_w = p.px(size::TOOLTIP_MAX_W);
        let w = (p.measure(&text, &ty) + 2.0 * pad).min(max_w).ceil();
        let h = p.line(Type::Label) + 2.0 * p.sp(space::XS);
        let win = cx.layout.window;
        let gap = p.sp(space::XS);
        let below = anchor.y + anchor.h + gap;
        let y = if below + h <= win.y + win.h {
            below
        } else {
            (anchor.y - gap - h).max(win.y)
        };
        let x = (anchor.x + (anchor.w - w) / 2.0)
            .round()
            .clamp(win.x + pad, win.x + (win.w - w - pad).max(pad));
        let r = Rect::new(x, y.round(), w, h);
        p.shadow(r, radius::SM, Elevation::E2);
        let hair = p.hair();
        p.rquad(r, roles.overlay, roles.border, hair, radius::SM);
        p.text_fit(&text, &ty, r.x + pad, r.y, r.h, r.w - 2.0 * pad, roles.text);
    }
}
