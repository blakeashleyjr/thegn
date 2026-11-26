//! The command palette and the pairing confirmation: modal layers over a
//! scrim. Each has its own display list, so the panes underneath stay
//! incremental while one is open.

use thegn_gfx::ListId;

use super::{ids, ix_hash};
use crate::app::pair::{Choice, PairPrompt};
use crate::app::{App, PaletteItem};
use crate::hit::Hit;
use crate::layout::PaletteGeom;
use crate::theme::alpha;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Elevation, Type, opacity, radius, size, space, z};
use crate::ui::widgets::Control;
use crate::ui::zone::{BuildCx, Placement, Tracked, Zone};

fn open(a: &App) -> bool {
    a.palette.is_some() || a.pair.is_some() || a.overlay().is_some()
}

/// The modal scrim.
#[derive(Default)]
pub struct Scrim;

impl Zone for Scrim {
    fn list(&self) -> ListId {
        ids::SCRIM
    }

    fn name(&self) -> &'static str {
        "scrim"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        open(cx.app).then_some(Placement {
            z: z::SCRIM,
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

/// The palette box (or, when a pairing question is open, that modal).
pub struct PaletteBox {
    items: Tracked<Vec<PaletteItem>>,
    pair: Tracked<Option<PairPrompt>>,
}

impl Default for PaletteBox {
    fn default() -> Self {
        Self {
            items: Tracked::new(),
            pair: Tracked::new(),
        }
    }
}

/// How far below its place the modal still sits while it fades in, never so
/// far that the box leaves the window (a box hugging the bottom edge of a short
/// window must not hang below it, even for the first frame).
fn rise(cx: &BuildCx<'_>) -> f32 {
    let a = cx.app;
    let bottom = match (&a.pair, a.palette_geom()) {
        (Some(p), _) => p.geom(cx.layout.window, a.scale).panel,
        (None, Some(g)) => g.panel,
        (None, None) => return 0.0,
    };
    let room = (cx.layout.window.y + cx.layout.window.h - (bottom.y + bottom.h)).max(0.0);
    a.motion.palette_offset(cx.layout.scale).min(room)
}

fn is_palette_hit(h: Hit) -> bool {
    matches!(h, Hit::PaletteItem(_) | Hit::PaletteBox)
}

impl Zone for PaletteBox {
    fn list(&self) -> ListId {
        ids::PALETTE
    }

    fn name(&self) -> &'static str {
        "palette"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        open(cx.app).then_some(Placement {
            z: z::MODAL,
            clip: None,
            translate: [0.0, 0.0],
        })
    }

    fn motion_offset(&mut self, cx: &BuildCx<'_>) -> [f32; 2] {
        [0.0, rise(cx)]
    }

    fn opacity(&mut self, cx: &BuildCx<'_>) -> f32 {
        cx.app.motion.palette_opacity()
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let a = cx.app;
        h.rect(cx.layout.window).put(&self.pair.observe(&a.pair));
        if let Some(pal) = &a.palette {
            h.put(&pal.query)
                .put(&pal.caption)
                .put(&pal.pane_search.is_some())
                .put(&pal.input.selection())
                .put(&pal.input.caret())
                .put(&pal.selected)
                .put(&pal.top)
                .put(&self.items.observe(&pal.items));
            if let Some(g) = a.palette_geom() {
                h.rect(g.panel).rect(g.input).put(&g.items.len());
            }
            ix_hash(h, cx, is_palette_hit);
        }
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let a = cx.app;
        if let Some(prompt) = &a.pair {
            pair_modal(p, prompt, cx);
        } else if let (Some(pal), Some(g)) = (&a.palette, a.palette_geom()) {
            palette_modal(p, &g, pal);
        }
    }
}

fn palette_modal(p: &mut Painter<'_>, g: &PaletteGeom, pal: &crate::app::PaletteState) {
    let roles = p.roles();
    let hair = p.hair();
    p.shadow(g.panel, radius::LG, Elevation::E3);
    p.rquad(g.panel, roles.overlay, roles.border, hair, radius::LG);
    let bid = p.id("box");
    p.area(bid, g.panel, Hit::PaletteBox);
    let pad = p.sp(space::LG);
    let mut input_rect = crate::layout::inset(g.input, pad, 0.0, pad, 0.0);
    // The pane search says its scope and count beside the query.
    if let Some(caption) = &pal.caption {
        let cap = p.style(Type::MonoLabel);
        let right = input_rect.x + input_rect.w;
        let w = p.text_right(
            caption,
            &cap,
            right,
            input_rect.y,
            input_rect.h,
            roles.text_3,
        );
        input_rect.w = (input_rect.w - w - p.sp(space::MD)).max(0.0);
    }
    let placeholder = if pal.pane_search.is_some() {
        "Search the panes this window has shown…"
    } else {
        "Type a command, session or theme…"
    };
    p.text_input(input_rect, &pal.input, placeholder, true);
    p.hline(g.panel.x, g.input.y + g.input.h, g.panel.w, roles.border);
    let (body, mono) = (p.style(Type::Body), p.style(Type::MonoLabel));
    if pal.items.is_empty() {
        let row = p.px(size::PALETTE_ITEM_H);
        p.text(
            "No matches",
            &body,
            input_rect.x,
            g.input.y + g.input.h + p.sp(space::SM),
            row,
            roles.text_3,
        );
    }
    for (i, r) in g.items.iter().enumerate() {
        let idx = pal.top + i;
        let Some(item) = pal.items.get(idx) else {
            break;
        };
        let sel = idx == pal.selected;
        let id = p.id(&("item", idx));
        p.list_row(
            Control::new(id, *r, Hit::PaletteItem(i)).selected(sel),
            *r,
            false,
            false,
        );
        if sel {
            let bar = crate::layout::inset(*r, 0.0, p.sp(space::SM), 0.0, p.sp(space::SM));
            p.rounded(
                thegn_gfx::Rect::new(bar.x, bar.y, p.px(size::ACCENT_BAR) + p.hair(), bar.h),
                roles.accent,
                radius::XS,
            );
        }
        let mut right = r.x + r.w - p.sp(space::MD);
        if let Some(h) = &item.hint {
            let hw = p.text_right(h, &mono, right, r.y, r.h, roles.text_3);
            right -= hw + p.sp(space::MD);
        }
        let tx = r.x + p.sp(space::MD) + p.sp(space::XS);
        p.text_fit(
            &item.label,
            &body,
            tx,
            r.y,
            r.h,
            right - tx,
            if sel { roles.text } else { roles.text_2 },
        );
    }
}

fn pair_modal(p: &mut Painter<'_>, prompt: &PairPrompt, cx: &BuildCx<'_>) {
    let roles = p.roles();
    let g = prompt.geom(cx.layout.window, cx.app.scale);
    let hair = p.hair();
    p.shadow(g.panel, radius::LG, Elevation::E3);
    p.rquad(g.panel, roles.overlay, roles.warn.fill, hair, radius::LG);
    let (body, label, mono) = (
        p.style(Type::Body),
        p.style(Type::Label),
        p.style(Type::Mono),
    );
    let head = p.bold(Type::Title);
    // The text may scroll above the pinned buttons; lines scrolled partly out
    // of the viewport are skipped, never clipped, so no half-line misleads.
    if g.shows(&g.title) {
        p.text(
            "Pair with this daemon?",
            &head,
            g.title.x,
            g.title.y,
            g.title.h,
            roles.text,
        );
    }
    for (r, line) in g
        .origin
        .iter()
        .zip(prompt.origin_lines())
        .filter(|(r, _)| g.shows(r))
    {
        p.text(&line, &mono, r.x, r.y, r.h, roles.text);
    }
    for (r, w) in g
        .warnings
        .iter()
        .zip(&prompt.warnings)
        .filter(|(r, _)| g.shows(r))
    {
        p.text_fit(&format!("! {w}"), &label, r.x, r.y, r.h, r.w, roles.warn.fg);
    }
    if g.shows(&g.note) {
        p.text_fit(
            "Your keystrokes will go to this server. Only continue if you started this pairing.",
            &label,
            g.note.x,
            g.note.y,
            g.note.h,
            g.note.w,
            roles.text_2,
        );
    }
    if g.max_scroll > 0.0 {
        // A scrollable body says so, and says which way.
        let hint = match (g.scroll > 0.0, g.more_below()) {
            (true, true) => "▲▼ scroll for more",
            (false, true) => "▼ scroll for more",
            _ => "▲ scroll up",
        };
        let hw = p.measure(hint, &label);
        // In the gap between the viewport and the buttons, so it covers no text.
        let y = g.body.y + g.body.h;
        p.text(
            hint,
            &label,
            g.body.x + g.body.w - hw,
            y,
            (g.cancel.y - y).max(0.0),
            roles.accent_text,
        );
    }
    for (rect, choice, text) in [
        (g.cancel, Choice::Cancel, "Cancel (default)"),
        (g.accept, Choice::Pair, "Pair and remember"),
    ] {
        let focused = prompt.choice == choice;
        let hovered = prompt.hover == Some(choice);
        let fill = if focused {
            alpha(roles.accent, opacity::TINT)
        } else {
            roles.panel
        };
        let edge = if focused { roles.accent } else { roles.border };
        p.rquad(rect, fill, edge, hair, radius::MD);
        if hovered {
            p.rounded(rect, roles.hover, radius::MD);
        }
        let pad = p.sp(space::MD);
        p.text_center(
            text,
            &body,
            rect.x + pad,
            rect.w - 2.0 * pad,
            rect.y,
            rect.h,
            if focused { roles.text } else { roles.text_2 },
        );
    }
}
