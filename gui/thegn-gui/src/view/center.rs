//! The center: pane headers and toolbars, the empty state, and the focus
//! ring above the panes.

use thegn_gfx::{ListId, Rect, Rgba};

use super::{empty, ids, ix_hash};
use crate::app::Focus;
use crate::hit::{Hit, PaneButton};
use crate::layout::HeaderShed;
use crate::net::PaneStatus;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, opacity, radius, space, z};
use crate::ui::widgets::{Control, Icon};
use crate::ui::zone::{BuildCx, Placement, Zone};

fn owns_center(h: Hit) -> bool {
    matches!(h, Hit::PaneMode(_) | Hit::PaneButton(..))
}

fn hash_status(h: &mut InputHasher, s: &PaneStatus) {
    match s {
        PaneStatus::Connecting => h.put(&0u8),
        PaneStatus::Attached { cols, rows } => h.put(&1u8).put(cols).put(rows),
        PaneStatus::Reconnecting(m) => h.put(&2u8).put(m),
        PaneStatus::Exited(c) => h.put(&3u8).put(c),
        PaneStatus::Error(m) => h.put(&4u8).put(m),
    };
}

/// Trailing statuses keep the PTY's last geometry so the observer outline shows.
fn with_size(s: PaneStatus, (rows, cols): (u16, u16)) -> PaneStatus {
    match s {
        PaneStatus::Attached { .. } | PaneStatus::Exited(Some(_)) | PaneStatus::Reconnecting(_) => {
            PaneStatus::Attached { cols, rows }
        }
        other => other,
    }
}

/// Pane headers, toolbars and the empty state.
#[derive(Default)]
pub struct Center;

impl Zone for Center {
    fn list(&self) -> ListId {
        ids::CENTER
    }

    fn name(&self) -> &'static str {
        "center"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        Some(Placement {
            z: z::CHROME,
            clip: Some(cx.layout.center),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let (l, a) = (cx.layout, cx.app);
        h.rect(l.center).put(&l.panes.len()).f32(cx.base_px);
        h.put(&a.tab().map(|t| t.focus))
            .put(&(a.focus == Focus::Center))
            .put(&a.palette.is_some())
            .put(&a.sync_panes);
        h.f32(a.cell.0).f32(a.cell.1);
        if l.panes.is_empty() {
            for (k, v) in empty::lines(cx) {
                h.put(&k).put(v);
            }
        }
        for g in &l.panes {
            h.put(&g.id)
                .rect(g.outer)
                .rect(g.header)
                .rect(g.content)
                .rect(g.mode)
                .rect(g.overflow)
                .put(&g.shed);
            for b in &g.buttons {
                h.rect(*b);
            }
            if let Some(pane) = a.panes.get(&g.id) {
                h.put(&pane.interactive)
                    .put(&pane.fit_grid)
                    .put(&pane.scrolled)
                    .put(&pane.label)
                    .put(&pane.title)
                    .put(&pane.bell_until.is_some());
                hash_status(h, &pane.status);
                h.put(&pane.term.size());
            }
            if let Some(d) = cx.panes.get(&g.id) {
                h.f32(d.px).f32(d.cell.0).f32(d.cell.1);
            }
        }
        ix_hash(h, cx, owns_center);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let (l, app) = (cx.layout, cx.app);
        let roles = p.roles();
        let r = l.center;
        p.fill(r, roles.base);
        let cid = p.id("center");
        p.area(cid, r, Hit::Center);
        if l.panes.is_empty() {
            empty::draw(p, cx, r);
        }
        let multi = l.panes.len() > 1;
        let label = p.style(Type::Label);
        for g in &l.panes {
            let Some(pane) = app.panes.get(&g.id) else {
                continue;
            };
            let focused = app.tab().is_some_and(|tab| tab.focus == g.id);
            let oid = p.id(&("pane", g.id));
            p.area(oid, g.outer, Hit::Pane(g.id));
            let hdr = g.header;
            let fill = if focused && multi {
                roles.selected
            } else {
                roles.bar
            };
            p.fill(hdr, fill);
            // The bell flashes the header for a moment (see `BELL_FLASH`).
            if pane.bell_until.is_some() {
                p.fill(hdr, roles.warn.bg);
            }
            p.hline(hdr.x, hdr.y + hdr.h - p.hair(), hdr.w, roles.border_soft);
            let hid = oid.child("header");
            p.area(hid, hdr, Hit::PaneHeader(g.id));
            let (mode, tone) = if pane.interactive {
                ("INTERACTIVE", roles.teal)
            } else {
                ("OBSERVER", roles.warn)
            };
            if g.mode.w > 0.0 {
                p.chip(
                    Control::new(oid.child("mode"), g.mode, Hit::PaneMode(g.id)),
                    mode,
                    tone,
                    false,
                );
            }

            // Toolbar: fit (observers), split right, split down, close.
            let drawn = cx.panes.get(&g.id).copied();
            let (px, cell) = drawn.map_or((cx.base_px, app.cell), |d| (d.px, d.cell));
            let fitting = !pane.interactive && pane.fit_grid;
            for (i, b) in g.buttons.iter().enumerate().filter(|(_, b)| b.w > 0.0) {
                let which = PaneButton::ALL[i];
                let ic = match which {
                    PaneButton::Fit => Icon::Fit { on: fitting },
                    PaneButton::SplitRight => Icon::SplitRight,
                    PaneButton::SplitDown => Icon::SplitDown,
                    PaneButton::Close => Icon::Close,
                    // Not one of the four: the header's collapsed form, drawn below.
                    PaneButton::Overflow => Icon::More,
                };
                let enabled = !(which == PaneButton::Fit && pane.interactive);
                let c = Control::new(oid.child(&("btn", i)), *b, Hit::PaneButton(g.id, which))
                    .enabled(enabled);
                let base = if fitting && which == PaneButton::Fit {
                    roles.accent_text
                } else {
                    roles.text_3
                };
                p.icon_button(c, ic, base);
            }
            if g.overflow.w > 0.0 {
                // Narrow header: the four buttons collapsed into one that opens the palette's pane actions.
                let c = Control::new(
                    oid.child("more"),
                    g.overflow,
                    Hit::PaneButton(g.id, PaneButton::Overflow),
                );
                p.icon_button(c, Icon::More, roles.text_3);
            }
            // What is left of the right-hand controls is the title's (and, wide enough, the status').
            let first_control = [g.overflow]
                .into_iter()
                .chain(g.buttons)
                .filter(|b| b.w > 0.0)
                .map(|b| b.x)
                .fold(hdr.x + hdr.w - p.sp(space::SM), f32::min);
            let mut room = Rect::new(
                hdr.x,
                hdr.y,
                (first_control - p.sp(space::XS) - hdr.x).max(0.0),
                hdr.h,
            );
            let after_chip = if g.mode.w > 0.0 {
                g.mode.x + g.mode.w + p.sp(space::SM)
            } else {
                hdr.x + p.sp(space::SM)
            };
            if app.sync_panes && pane.interactive {
                let text = "SYNC";
                let w = p.badge_width(text, &label);
                let x = (room.x + room.w - w - p.sp(space::XS)).max(after_chip);
                let b = p.badge(text, &label, x, room.y, room.h, roles.warn);
                room.w = (b.x - p.sp(space::XS) - room.x).max(0.0);
            }
            // The status text and the "scrolled" badge are the first thing to go
            // once the controls need the room (see `HeaderShed`); the title keeps
            // whatever remains and elides.
            let show_status = g.shed == HeaderShed::Full;
            // "scrolled · N lines" while the local view is back in history.
            if pane.scrolled > 0 && show_status {
                let text = format!("scrolled · {} lines", pane.scrolled);
                let w = p.badge_width(&text, &label);
                let x = (room.x + room.w - w - p.sp(space::XS)).max(after_chip);
                let b = p.badge(&text, &label, x, room.y, room.h, roles.info);
                room.w = (b.x - p.sp(space::XS) - room.x).max(0.0);
            }
            let mut status = pane.status.label();
            if fitting && px < cx.base_px {
                status = format!("{status} · fit {:.0}%", 100.0 * px / cx.base_px);
            }
            let sw = p.measure(&status, &label);
            let status_color = match pane.status {
                PaneStatus::Attached { .. } => roles.text_3,
                PaneStatus::Exited(_) => roles.text_off,
                PaneStatus::Error(_) => roles.error.fg,
                _ => roles.warn.fg,
            };
            let sx = if show_status {
                (room.x + room.w - sw - p.sp(space::SM)).max(after_chip)
            } else {
                room.x + room.w
            };
            if show_status {
                p.text_fit(
                    &status,
                    &label,
                    sx,
                    room.y,
                    room.h,
                    room.x + room.w - sx - p.sp(space::SM),
                    status_color,
                );
            }
            let label_color = if focused { roles.text } else { roles.text_2 };
            p.text_fit(
                pane.display_title(),
                &label,
                after_chip,
                room.y,
                room.h,
                sx - after_chip - p.sp(space::SM),
                label_color,
            );

            // An observer's PTY keeps its own size: outline it inside the pane.
            if !pane.interactive
                && let PaneStatus::Attached { cols, rows } =
                    with_size(pane.status.clone(), pane.term.size())
            {
                let (w, hh) = (
                    (f32::from(cols) * cell.0).round(),
                    (f32::from(rows) * cell.1).round(),
                );
                if w < g.content.w - 1.0 || hh < g.content.h - 1.0 {
                    let c = g.content;
                    let o = p.sp(space::XXS);
                    let b = Rect::new(
                        c.x - o,
                        c.y - o,
                        w.min(c.w) + 2.0 * o,
                        hh.min(c.h) + 2.0 * o,
                    );
                    let line = p.roles().border;
                    p.outline(b, line, radius::SM);
                }
            }
        }
        for sp in &l.splitters {
            p.fill(sp.line, roles.border);
        }
    }
}

/// The focus ring above the panes.
#[derive(Default)]
pub struct CenterTop;

impl Zone for CenterTop {
    fn list(&self) -> ListId {
        ids::CENTER_TOP
    }

    fn name(&self) -> &'static str {
        "center top"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        Some(Placement {
            z: z::PANE_TOP,
            clip: Some(cx.layout.center),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let (l, a) = (cx.layout, cx.app);
        h.rect(l.center)
            .put(&l.panes.len())
            .put(&(a.focus == Focus::Center))
            .put(&a.palette.is_some())
            .put(&a.window_focused);
        if let Some(tab) = a.tab()
            && let Some(g) = l.panes.iter().find(|g| g.id == tab.focus)
        {
            h.put(&g.id).rect(g.outer);
        }
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let (l, app) = (cx.layout, cx.app);
        let roles = p.roles();
        if let Some(tab) = app.tab()
            && let Some(g) = l.panes.iter().find(|g| g.id == tab.focus)
            && (l.panes.len() > 1 || app.focus == Focus::Center)
        {
            let live = app.focus == Focus::Center && app.palette.is_none();
            let (c, w) = if live {
                (roles.accent, p.tokens().focus_w())
            } else {
                (
                    crate::theme::alpha(roles.accent, opacity::OUTLINE),
                    p.hair(),
                )
            };
            p.rquad(g.outer, Rgba::TRANSPARENT, c, w, radius::NONE);
        }
    }
}
