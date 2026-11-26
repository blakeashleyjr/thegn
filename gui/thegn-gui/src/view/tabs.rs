//! The tab bar.

use thegn_gfx::ListId;

use super::{ids, ix_hash};
use crate::hit::Hit;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, size, space, z};
use crate::ui::widgets::{Control, Icon};
use crate::ui::zone::{BuildCx, Placement, Zone};

/// The tab bar zone.
#[derive(Default)]
pub struct TabBar;

fn owns(h: Hit) -> bool {
    matches!(h, Hit::Tab(_) | Hit::TabClose(_) | Hit::NewTab)
}

impl Zone for TabBar {
    fn list(&self) -> ListId {
        ids::TABBAR
    }

    fn name(&self) -> &'static str {
        "tab bar"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        Some(Placement {
            z: z::CHROME,
            clip: Some(cx.layout.tabbar),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let (l, a) = (cx.layout, cx.app);
        h.rect(l.tabbar)
            .rect(l.new_tab)
            .put(&a.active)
            .put(&a.tabs.len());
        for (i, g) in l.tabs.iter().enumerate() {
            h.rect(g.rect).rect(g.close);
            if let Some(tab) = a.tabs.get(i) {
                let pane = a.panes.get(&tab.focus);
                h.put(&pane.map(|p| (p.interactive, &p.label, &p.title)))
                    .put(&tab.tree.pane_ids().len());
                h.put(
                    &tab.tree
                        .pane_ids()
                        .iter()
                        .any(|id| a.panes.get(id).is_some_and(|p| p.attention)),
                );
            }
        }
        ix_hash(h, cx, owns);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let (l, app) = (cx.layout, cx.app);
        let roles = p.roles();
        let r = l.tabbar;
        p.fill(r, roles.bar);
        p.hline(r.x, r.y + r.h - p.hair(), r.w, roles.border);
        let id = p.id("bar");
        p.area(id, r, Hit::TabBar);
        let body = p.style(Type::Body);
        for (i, g) in l.tabs.iter().enumerate() {
            let Some(tab) = app.tabs.get(i) else { break };
            let active = i == app.active;
            let hot = p.is_hover(Hit::Tab(i)) || p.is_hover(Hit::TabClose(i));
            let tid = p.id(&("tab", i));
            let resp = p.tab_shell(
                Control::new(tid, g.rect, Hit::Tab(i)).selected(active),
                active,
            );
            let hot = hot || resp.hovered;
            let pane = app.panes.get(&tab.focus);
            let mode = pane.map_or(roles.text_off, |pn| {
                if pn.interactive {
                    roles.teal.fill
                } else {
                    roles.warn.fill
                }
            });
            let x = g.rect.x + p.sp(space::MD);
            p.dot(
                x + p.px(size::DOT) / 2.0,
                g.rect.y + g.rect.h / 2.0,
                p.px(size::DOT),
                mode,
            );
            let n = tab.tree.pane_ids().len();
            // A pane that rang (or notified) out of sight rings the tab's dot.
            if tab
                .tree
                .pane_ids()
                .iter()
                .any(|id| app.panes.get(id).is_some_and(|pn| pn.attention))
            {
                p.ring(
                    x + p.px(size::DOT) / 2.0,
                    g.rect.y + g.rect.h / 2.0,
                    p.px(size::DOT) + p.sp(space::XS),
                    roles.warn.fill,
                );
            }
            let title = match pane {
                Some(pn) if n > 1 => format!("{}  +{}", pn.display_title(), n - 1),
                Some(pn) => pn.display_title().to_string(),
                None => "tab".into(),
            };
            let show_close = active || hot;
            let tx = x + p.px(size::DOT) + p.sp(space::SM);
            let max = g.close.x - tx - p.sp(space::XS);
            let color = if active { roles.text } else { roles.text_2 };
            p.text_fit(
                &title,
                &body,
                tx,
                g.rect.y,
                g.rect.h,
                if show_close { max } else { max + g.close.w },
                color,
            );
            let cid = tid.child("close");
            if show_close {
                p.icon_button(
                    Control::new(cid, g.close, Hit::TabClose(i)),
                    Icon::Close,
                    roles.text_3,
                );
            } else {
                p.interactive(
                    cid,
                    g.close,
                    Hit::TabClose(i),
                    crate::ui::painter::Sense {
                        enabled: true,
                        focusable: false,
                    },
                );
            }
        }
        let nid = p.id("new");
        p.icon_button(
            Control::new(nid, l.new_tab, Hit::NewTab),
            Icon::Plus,
            roles.text_3,
        );
    }
}
