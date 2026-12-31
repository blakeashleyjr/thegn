//! Soft-keyboard accessory row for touch focused interactive panes.

use thegn_gfx::{ListId, Rect};

use super::{ids, ix_hash};
use crate::hit::Hit;
use crate::layout::Layout;
use crate::surfaces::{SurfaceHit, TouchKey};
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Elevation, radius, size, space, z};
use crate::ui::widgets::{ButtonKind, Control};
use crate::ui::zone::{BuildCx, Placement, Zone};

#[derive(Default)]
pub struct TouchAccessory;

const KEYS: [(TouchKey, &str); 8] = [
    (TouchKey::Escape, "Esc"),
    (TouchKey::Control, "Ctrl"),
    (TouchKey::Tab, "Tab"),
    (TouchKey::Left, "←"),
    (TouchKey::Down, "↓"),
    (TouchKey::Up, "↑"),
    (TouchKey::Right, "→"),
    (TouchKey::Paste, "Paste"),
];

/// The way to the palette while the masthead and its palette button are hidden.
const MORE: (TouchKey, &str) = (TouchKey::More, "More");

/// The keys shown under `layout`.
fn keys(layout: &Layout) -> impl Iterator<Item = (TouchKey, &'static str)> {
    let more = (layout.masthead.h <= 0.0).then_some(MORE);
    KEYS.into_iter().chain(more)
}

fn owns(hit: Hit) -> bool {
    matches!(hit, Hit::Surface(SurfaceHit::TouchKey(_)))
}

impl Zone for TouchAccessory {
    fn list(&self) -> ListId {
        ids::TOUCH_ACCESSORY
    }
    fn name(&self) -> &'static str {
        "touch accessory row"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.app.touch_accessory_visible().then_some(Placement {
            z: z::TOAST,
            clip: Some(cx.layout.window),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        h.rect(cx.layout.window)
            .rect(cx.layout.bottom_band)
            .put(&(cx.layout.masthead.h <= 0.0))
            .put(&cx.app.touch_accessory_visible())
            .put(&cx.app.touch_control);
        ix_hash(h, cx, owns);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        if !cx.app.touch_accessory_visible() {
            return;
        }
        let gap = p.sp(space::XS);
        let mut widths: Vec<f32> = keys(cx.layout)
            .map(|(key, _)| {
                p.px(
                    if matches!(key, TouchKey::Control | TouchKey::Paste | TouchKey::More) {
                        size::TOUCH_MOD_W
                    } else {
                        size::TOUCH_KEY_W
                    },
                )
            })
            .collect();
        let gaps = gap * (widths.len().saturating_sub(1) as f32);
        // The row sits in the band the layout kept free above the status bar.
        // In a band too narrow for the keys at their natural width (a very
        // small window) the keys shrink together rather than run off the edge.
        let band = cx.layout.bottom_band;
        let room = (band.w - 2.0 * p.sp(space::SM) - gaps).max(0.0);
        let natural = widths.iter().sum::<f32>();
        if natural > room && natural > 0.0 {
            let k = room / natural;
            for w in &mut widths {
                *w = (*w * k).floor();
            }
        }
        let total = widths.iter().sum::<f32>() + gaps;
        let row_h = p.px(size::TOUCH_ROW_H);
        let x0 = band.x + (band.w - total).max(0.0) / 2.0;
        let y = band.y + (band.h - row_h).max(0.0) / 2.0;
        let row = Rect::new(
            x0 - p.sp(space::SM),
            y,
            total + p.sp(space::SM) * 2.0,
            row_h,
        );
        p.shadow(row, radius::MD, Elevation::E2);
        let bg = p.roles().overlay;
        p.rounded(row, bg, radius::MD);
        let mut x = x0;
        for (index, ((key, label), width)) in keys(cx.layout).zip(widths).enumerate() {
            let rect = Rect::new(x, y, width, row_h);
            let shown = if key == TouchKey::Control && cx.app.touch_control {
                "Ctrl*"
            } else {
                label
            };
            let id = p.id(&("touch-key", index));
            p.button(
                Control::new(id, rect, Hit::Surface(SurfaceHit::TouchKey(key))),
                shown,
                ButtonKind::Outline,
            );
            x += width + gap;
        }
    }
}
