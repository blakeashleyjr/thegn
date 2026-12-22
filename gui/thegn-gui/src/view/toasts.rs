//! The toast stack: short messages in the bottom-right corner, above the
//! status bar, each with a level stripe, its text, a repeat count and a close
//! button. A non-capturing layer: the page below stays live around it.
//!
//! The stack's entrance fade is the list's opacity (a per-list uniform, never
//! a build input), so a fade rebuilds nothing; the stack is built only when a
//! toast arrives, repeats, is dismissed or expires.

use thegn_gfx::{ListId, Rect};

use super::{ids, ix_hash};
use crate::hit::Hit;
use crate::surfaces::SurfaceHit;
use crate::surfaces::geom;
use crate::surfaces::toast::{Level, Toast};
use crate::ui::hash::InputHasher;
use crate::ui::painter::{Painter, Sense};
use crate::ui::tokens::{Elevation, Tone, Type, radius, size, space, z};
use crate::ui::widgets::{Control, Icon};
use crate::ui::zone::{BuildCx, Placement, Zone};

fn owns(h: Hit) -> bool {
    matches!(
        h,
        Hit::Surface(SurfaceHit::Toast(_) | SurfaceHit::ToastClose(_))
    )
}

fn tone(p: &Painter<'_>, l: Level) -> Tone {
    let r = p.roles();
    match l {
        Level::Info => r.info,
        Level::Success => r.success,
        Level::Warn => r.warn,
        Level::Error => r.error,
    }
}

/// The toast zone.
#[derive(Default)]
pub struct Toasts;

/// Lines of text a toast shows at most.
const MAX_LINES: usize = 3;

impl Zone for Toasts {
    fn list(&self) -> ListId {
        ids::TOASTS
    }

    fn name(&self) -> &'static str {
        "toasts"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        (!cx.app.surfaces.toasts.is_empty()).then_some(Placement {
            z: z::TOAST,
            clip: None,
            translate: [0.0, 0.0],
        })
    }

    fn opacity(&mut self, cx: &BuildCx<'_>) -> f32 {
        cx.app.surfaces.toasts.opacity()
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let items: Vec<(u64, u32, Level, &str)> = cx
            .app
            .surfaces
            .toasts
            .items()
            .iter()
            .map(|t| (t.id, t.count, t.level, t.text.as_str()))
            .collect();
        h.rect(cx.layout.window)
            .rect(cx.layout.status)
            .rect(cx.layout.bottom_band)
            .put(&cx.layout.scale.to_bits())
            .put(&items);
        ix_hash(h, cx, owns);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let items: &[Toast] = cx.app.surfaces.toasts.items();
        let roles = p.roles();
        let hair = p.hair();
        let (body, over) = (p.style(Type::Body), p.style(Type::Overline));
        let pad = p.sp(space::MD);
        let close = p.px(size::ICON_BUTTON);
        // The text width every toast wraps to: the stack's width less its padding and button.
        let probe = geom::toast_rects(
            cx.layout.window,
            cx.layout.scale,
            cx.layout.status.h + cx.layout.bottom_band.h,
            &[0.0],
        );
        let width = probe.first().map_or(0.0, |r| r.w);
        let text_w = (width - 2.0 * pad - close - p.sp(space::SM)).max(1.0);
        let line_h = p.line(Type::Body);
        let head_h = p.line(Type::Overline);
        let lines: Vec<Vec<String>> = items
            .iter()
            .map(|t| p.wrap(&t.text, &body, text_w, MAX_LINES))
            .collect();
        let heights: Vec<f32> = lines
            .iter()
            .map(|l| 2.0 * pad + head_h + l.len().max(1) as f32 * line_h)
            .collect();
        let rects = geom::toast_rects(
            cx.layout.window,
            cx.layout.scale,
            cx.layout.status.h + cx.layout.bottom_band.h,
            &heights,
        );
        for (i, ((t, r), text)) in items.iter().zip(&rects).zip(&lines).enumerate() {
            if r.is_empty() {
                continue;
            }
            let tn = tone(p, t.level);
            p.shadow(*r, radius::MD, Elevation::E2);
            p.rquad(*r, roles.overlay, tn.line, hair, radius::MD);
            let hit = Hit::Surface(SurfaceHit::Toast(u16::try_from(i).unwrap_or(u16::MAX)));
            let id = p.id(&("toast", t.id));
            p.interactive(id, *r, hit, Sense::AREA);
            // The level stripe.
            let bar = Rect::new(
                r.x,
                r.y + p.sp(space::XS),
                p.px(size::ACCENT_BAR),
                r.h - 2.0 * p.sp(space::XS),
            );
            p.rounded(bar, tn.fill, radius::XS);
            let x = r.x + pad;
            let mut head = t.level.word().to_uppercase();
            if t.count > 1 {
                head = format!("{head}  \u{d7}{}", t.count);
            }
            p.text(&head, &over, x, r.y + pad, head_h, tn.fg);
            let mut y = r.y + pad + head_h;
            for l in text {
                p.text_fit(l, &body, x, y, line_h, text_w, roles.text);
                y += line_h;
            }
            let cr = Rect::new(
                r.x + r.w - close - p.sp(space::XS),
                r.y + p.sp(space::XS),
                close,
                close,
            );
            let cid = p.id(&("toast-close", t.id));
            let close_hit =
                Hit::Surface(SurfaceHit::ToastClose(u16::try_from(i).unwrap_or(u16::MAX)));
            p.icon_button(Control::new(cid, cr, close_hit), Icon::Close, roles.text_3);
        }
    }
}
