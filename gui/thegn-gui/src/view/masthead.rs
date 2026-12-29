//! The masthead: logo, connection state, counts, banner, and the palette /
//! sidebar / panel controls.

use thegn_gfx::{ListId, Rect};

use super::{ids, ix_hash};
use crate::actions::{IN_BROWSER, UiAction, browser_safe, primary_hint};
use crate::app::App;
use crate::hit::Hit;
use crate::net::ConnState;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Tone, Type, icon, radius, size, space, z};
use crate::ui::widgets::{ButtonKind, Control, Icon};
use crate::ui::zone::{BuildCx, Placement, Zone};

/// The masthead zone.
#[derive(Default)]
pub struct Masthead;

fn owns(h: Hit) -> bool {
    matches!(
        h,
        Hit::MastPalette
            | Hit::MastSidebar
            | Hit::MastPanel
            | Hit::MastTerminal
            | Hit::MastTui
            | Hit::Surface(crate::surfaces::SurfaceHit::AppKeys)
    )
}

/// The connection chip's label and tone.
fn conn_chip(p: &Painter<'_>, c: &ConnState) -> (&'static str, Tone) {
    let r = p.roles();
    match c {
        ConnState::Connected => ("connected", r.success),
        ConnState::Connecting => ("connecting", r.warn),
        ConnState::Reconnecting(_) => ("reconnecting", r.warn),
        ConnState::Failed(_) => ("offline", r.error),
        ConnState::Demo => ("demo", r.purple),
        ConnState::AwaitingApproval => ("awaiting approval", r.warn),
    }
}

/// The chord the "Commands" chip advertises: one that **works where the
/// keyboard is now**. With an interactive pane focused, bindings that yield to
/// the program (F1, Ctrl+Space) go to it instead, so the chip shows the leader
/// sequence; elsewhere the first binding for this target (browser-safe first in
/// a browser). Empty when nothing is bound.
pub(crate) fn palette_hint(app: &App) -> String {
    let km = app.bindings();
    let typing = app.typing() && !km.app_first;
    let mut usable: Vec<_> = km
        .bindings()
        .iter()
        .filter(|b| b.mode.is_none() && b.action == UiAction::OpenPalette && !(typing && b.yields))
        .collect();
    if IN_BROWSER {
        usable.sort_by_key(|b| !browser_safe(b));
    }
    usable
        .first()
        .map(|b| b.label(&km.leader))
        .unwrap_or_else(|| primary_hint(km, &UiAction::OpenPalette))
}

fn hash_conn(h: &mut InputHasher, c: &ConnState) {
    match c {
        ConnState::Connected => h.put(&0u8),
        ConnState::Connecting => h.put(&1u8),
        ConnState::Reconnecting(s) => h.put(&2u8).put(s),
        ConnState::Failed(s) => h.put(&3u8).put(s),
        ConnState::Demo => h.put(&4u8),
        ConnState::AwaitingApproval => h.put(&5u8),
    };
}

impl Zone for Masthead {
    fn list(&self) -> ListId {
        ids::MASTHEAD
    }

    fn name(&self) -> &'static str {
        "masthead"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        Some(Placement {
            z: z::CHROME,
            clip: Some(cx.layout.masthead),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let (l, a) = (cx.layout, cx.app);
        h.rect(l.masthead)
            .rect(l.mast_palette)
            .rect(l.mast_sidebar)
            .rect(l.mast_panel)
            .rect(l.mast_tui)
            .rect(l.mast_terminal);
        hash_conn(h, &a.conn);
        // What is on screen, not the stored preference: a narrow window shows
        // one zone at a time, so the toggle states follow the layout.
        h.put(&a.sidebar_visible)
            .put(&a.panel_visible)
            .put(&l.sidebar.is_some())
            .put(&l.panel.is_some())
            .put(&a.live_sessions())
            .put(&a.worktrees.len());
        h.put(&a.banner)
            .put(&a.origin)
            .put(&a.server)
            .put(&palette_hint(a))
            .put(&a.bindings().app_first);
        ix_hash(h, cx, owns);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let (l, app) = (cx.layout, cx.app);
        let r = l.masthead;
        let roles = p.roles();
        let hair = p.hair();
        p.fill(r, roles.bar);
        p.hline(r.x, r.y + r.h - hair, r.w, roles.border);
        let id = p.id("masthead");
        p.area(id, r, Hit::Masthead);

        // Logo mark and name.
        let (body, bold_body, label) = (
            p.style(Type::Body),
            p.bold(Type::Body),
            p.style(Type::Label),
        );
        let m = p.px(icon::MD);
        let logo = Rect::new(p.sp(space::LG), (r.y + (r.h - m) / 2.0).round(), m, m);
        p.rounded(logo, roles.accent, radius::SM);
        let core = p.sp(space::XS);
        p.rounded(
            Rect::new(
                logo.x + core,
                logo.y + core,
                logo.w - 2.0 * core,
                logo.h - 2.0 * core,
            ),
            roles.bar,
            radius::XS,
        );
        let mut x = logo.x + logo.w + p.sp(space::SM);
        x += p.text("thegn", &bold_body, x, r.y, r.h, roles.text);
        x += p.sp(space::LG);

        // Everything on the left lives left of the right-hand controls; an item
        // that does not fit there is dropped, not drawn under them. Priority:
        // name, connection chip, daemon origin, banner / identity, counts last.
        // The leftmost right-hand control: the TUI button when it is shown.
        let controls_left = if l.mast_terminal.w > 0.0 {
            l.mast_terminal.x
        } else if l.mast_tui.w > 0.0 {
            l.mast_tui.x
        } else {
            l.mast_sidebar.x
        };
        let end = controls_left - p.sp(space::MD);

        // Connection chip.
        let (text, tone) = conn_chip(p, &app.conn);
        let chip_h = p.px(size::CHIP_H);
        let chip = Rect::new(
            x,
            (r.y + (r.h - chip_h) / 2.0).round(),
            p.chip_width(text, true),
            chip_h,
        );
        if chip.x + chip.w <= end {
            p.chip_box(chip, text, tone, true, false);
            x = chip.x + chip.w + p.sp(space::MD);
        }

        // "App keys first" is on: where F1 and the palette chords go. A chip that
        // is a switch: a click turns it off.
        if app.bindings().app_first {
            let label_text = "APP KEYS";
            let w = p.chip_width(label_text, true);
            let rect = Rect::new(x, (r.y + (r.h - chip_h) / 2.0).round(), w, chip_h);
            if rect.x + rect.w <= end {
                let id = p.id("appkeys");
                p.chip(
                    Control::new(id, rect, Hit::Surface(crate::surfaces::SurfaceHit::AppKeys)),
                    label_text,
                    roles.info,
                    true,
                );
                x = rect.x + rect.w + p.sp(space::MD);
            }
        }

        // The counts hug the controls, but only when they leave a middle.
        let counts = format!(
            "{} live · {} worktrees",
            app.live_sessions(),
            app.worktrees.len()
        );
        let cw = p.measure(&counts, &body);
        let counts_x = end - cw;
        let show_counts = counts_x >= x + p.px(size::MAST_MIN_MIDDLE);
        let region_end = if show_counts {
            counts_x - p.sp(space::LG)
        } else {
            end
        };

        // The daemon this client talks to, always visible when there is room
        // (and never replaced by a banner): it is where the user's keystrokes go.
        if let Some(origin) = &app.origin {
            let max = (region_end - x).max(0.0).floor();
            if max >= p.px(size::MAST_MIN_TEXT) {
                x += p.text_fit(origin, &body, x, r.y, r.h, max, roles.text_2) + p.sp(space::LG);
            }
        }

        // Right: the palette chip (a binding that works on this target) and
        // the sidebar / panel toggles.
        let hint = palette_hint(app);
        let pr = l.mast_palette;
        let full = format!("Commands  {hint}");
        let pad = p.sp(space::SM);
        let label_text = if p.measure(&full, &label) <= pr.w - 2.0 * pad {
            full
        } else {
            hint
        };
        let pid = p.id("palette");
        p.button(
            Control::new(pid, pr, Hit::MastPalette),
            &label_text,
            ButtonKind::Outline,
        );
        if l.mast_tui.w > 0.0 {
            let tid = p.id("tui");
            p.button(
                Control::new(tid, l.mast_tui, Hit::MastTui),
                "TUI",
                ButtonKind::Ghost,
            );
        }
        if l.mast_terminal.w > 0.0 {
            // A narrow window shows one zone: this is the visible way back to
            // the panes from the sidebar or the details (the toggles above
            // return too, but a button named for the panes says where to go).
            let id = p.id("terminal-zone");
            p.button(
                Control::new(id, l.mast_terminal, Hit::MastTerminal),
                "Term",
                if l.sidebar.is_none() && l.panel.is_none() {
                    ButtonKind::Filled
                } else {
                    ButtonKind::Ghost
                },
            );
        }
        for (rect, key, hit, on, ic) in [
            (
                l.mast_sidebar,
                "sidebar",
                Hit::MastSidebar,
                l.sidebar.is_some(),
                Icon::SidebarToggle {
                    on: l.sidebar.is_some(),
                },
            ),
            (
                l.mast_panel,
                "panel",
                Hit::MastPanel,
                l.panel.is_some(),
                Icon::PanelToggle {
                    on: l.panel.is_some(),
                },
            ),
        ] {
            let base = if on { roles.text_2 } else { roles.text_3 };
            let cid = p.id(key);
            p.icon_button(Control::new(cid, rect, hit).selected(on), ic, base);
        }

        if show_counts {
            p.text(&counts, &body, counts_x, r.y, r.h, roles.text_2);
        }

        // Middle: a banner when there is one, else the daemon identity.
        let max = (region_end - x).max(0.0).floor();
        if max < p.px(size::MAST_MIN_TEXT) {
            return;
        }
        if let Some(b) = &app.banner {
            let bw = (p.measure(b, &label) + 2.0 * p.sp(space::MD))
                .ceil()
                .min(max);
            let bh = p.px(size::CHIP_H);
            let br = Rect::new(x, (r.y + (r.h - bh) / 2.0).round(), bw, bh);
            p.rquad(br, roles.warn.bg, roles.warn.line, hair, radius::MD);
            p.text_fit(
                b,
                &label,
                br.x + p.sp(space::MD),
                br.y,
                br.h,
                br.w - 2.0 * p.sp(space::MD),
                roles.warn.fg,
            );
        } else if let Some(server) = &app.server {
            p.text_fit(
                &format!("daemon {server}"),
                &body,
                x,
                r.y,
                r.h,
                max,
                roles.text_3,
            );
        }
    }
}
