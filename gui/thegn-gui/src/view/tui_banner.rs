//! TUI mode's one-line banner: "Starting thegn…", "Reconnecting to the
//! daemon…". Drawn over the window's last row, above the TUI's pane, so the
//! PTY keeps the whole window (a banner that took a row would resize the TUI
//! twice per reconnect). Absent while the TUI is up and nothing needs saying.

use thegn_gfx::{ListId, Rect};

use crate::layout::STATUS_H;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, space, z};
use crate::ui::zone::{BuildCx, Placement, Zone};

/// The banner's display list. Not part of [`super::ids::ALL`]: it exists only
/// in TUI mode, and the engine drops its list when the zone has no placement.
pub const TUI_BANNER: ListId = ListId::Zone(23);

/// The banner strip: the window's bottom row, one status-bar high.
fn strip(cx: &BuildCx<'_>) -> Rect {
    let w = cx.layout.window;
    let h = (STATUS_H * cx.layout.scale).round().min(w.h);
    Rect::new(w.x, w.y + w.h - h, w.w, h)
}

/// The zone.
#[derive(Default)]
pub struct TuiBanner;

impl Zone for TuiBanner {
    fn list(&self) -> ListId {
        TUI_BANNER
    }

    fn name(&self) -> &'static str {
        "tui banner"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.app.tui_banner()?;
        Some(Placement {
            z: z::TOAST,
            clip: Some(strip(cx)),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        h.rect(strip(cx)).put(&cx.app.tui_banner());
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some(text) = cx.app.tui_banner() else {
            return;
        };
        let r = strip(cx);
        let roles = p.roles();
        p.fill(r, roles.bar);
        p.hline(r.x, r.y, r.w, roles.border);
        let label = p.style(Type::Label);
        let x = r.x + p.sp(space::SM);
        p.text_fit(
            &text,
            &label,
            x,
            r.y,
            r.h,
            (r.w - 2.0 * p.sp(space::SM)).max(0.0),
            roles.warn.fg,
        );
    }
}
