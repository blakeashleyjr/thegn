//! The shares overlay: live ingress shares and automatic port forwards.
//!
//! Read only. A status strip says how fresh the list is; each entry is a
//! two-line row (what is shared, then its URL, owner and expiry). The URL band
//! is its own click target: it opens the address (after the usual link vetting).

use thegn_gfx::Rect;

use super::readout::{shows, status_strip};
use super::surface::frame;
use crate::app::App;
use crate::app::overlay_data::UNREADABLE_TEXT;
use crate::hit::Hit;
use crate::surfaces::readout as ro;
use crate::surfaces::{SurfaceHit, geom::Geom, shares};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, size, space};
use crate::ui::widgets::Control;

const HINT: &str = "↑/↓ select · Enter copy URL · o open URL · Read only · Esc close";

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, a: &App, state: &shares::SharesState) {
    let roles = p.roles();
    frame(p, g, "Shares", None, HINT);
    if !a.daemon_features.shares_v1 {
        p.empty_state(
            g.body,
            "Shares are not available on this daemon",
            &["It needs a daemon that advertises shares.v1."],
            roles.text_2,
        );
        return;
    }
    let refusal = a.topic_refusal("shares");
    let snap = a.shares_snapshot();
    let truncated = snap.data.as_ref().is_some_and(|v| v.truncated);
    let status = ro::status_line(
        "Shares data",
        snap.stale,
        snap.stale_since_ms,
        a.wall_now_ms(),
        refusal.as_deref(),
        truncated,
    );
    let strip_below = status_strip(
        p,
        g.body,
        ro::freshness(snap.stale, refusal.is_some()),
        &status,
        "shares",
    );
    let gap_below = p.sp(space::XS);
    let area = Rect::new(
        strip_below.x,
        strip_below.y + gap_below,
        strip_below.w,
        (strip_below.h - gap_below).max(0.0),
    );
    if refusal.is_some() {
        p.empty_state(
            area,
            "The daemon refused the shares topic",
            &["Pair again with --allow-topic shares."],
            roles.text_2,
        );
        return;
    }
    let Some(view) = snap.data else {
        if a.topic_unreadable("shares") {
            p.empty_state(
                area,
                UNREADABLE_TEXT,
                &["The daemon sent a shape of the shares topic this app does not understand yet."],
                roles.text_2,
            );
        } else {
            p.empty_state(area, "Waiting for the shares topic", &[], roles.text_2);
        }
        return;
    };
    if shares::empty(&view) {
        p.empty_state(
            area,
            "No active shares or forwards",
            &["A share or an automatic port forward appears here while it is open."],
            roles.text_2,
        );
        return;
    }
    if snap.stale == Some(true) {
        p.set_dim(size::STALE_DIM);
    }
    let scale = p.tokens().scale.max(f32::EPSILON);
    let row_h = p.px(crate::surfaces::geom::TWO_LINE_ROW_H);
    let content = view.items.len() as f32 * crate::surfaces::geom::TWO_LINE_ROW_H;
    let offset =
        (ro::clamp_scroll(i64::from(state.scroll), content, area.h / scale) as f32 * scale).round();
    let gutter = if p.px(content) > area.h {
        p.px(size::SCROLLBAR) + p.sp(space::SM)
    } else {
        0.0
    };
    let (body, caption) = (p.bold(Type::Body), p.style(Type::Caption));
    let pad = p.sp(space::MD);
    let now = a.wall_now_ms();
    for (i, item) in view.items.iter().enumerate() {
        let y = area.y + i as f32 * row_h - offset;
        if !shows(area, y, row_h) {
            continue;
        }
        let rect = Rect::new(area.x, y, (area.w - gutter).max(0.0), row_h);
        let idx = u16::try_from(i).unwrap_or(u16::MAX);
        let id = p.id(&("share-row", i));
        let drawn = item.url.as_deref().map(crate::app::links::drawable);
        let url = drawn.as_deref();
        let expiry = shares::expiry(item.expires_at_ms, now);
        let title = format!("{} · {}", item.kind, item.target);
        let rest = [format!("owner {}", worktree_name(&item.worktree))]
            .into_iter()
            .chain(expiry)
            .collect::<Vec<_>>()
            .join(" \u{b7} ");
        let detail = format!("{} \u{b7} {rest}", url.unwrap_or("no browser URL"));
        p.name(id, &format!("{title}, {detail}"));
        p.list_row(
            Control::new(id, rect, Hit::Surface(SurfaceHit::Row(idx)))
                .selected(i == state.selected),
            rect,
            true,
            false,
        );
        let half = rect.h / 2.0;
        p.text_fit(
            &title,
            &body,
            rect.x + pad,
            rect.y,
            half,
            (rect.w - 2.0 * pad).max(0.0),
            roles.text,
        );
        let band = Rect::new(rect.x, rect.y + half, rect.w, half);
        if url.is_some() {
            // The address is its own target: a click opens it.
            let link = p.id(&("share-url", i));
            p.area(link, band, Hit::Surface(SurfaceHit::Link(idx)));
            p.name(
                link,
                &format!("Open share URL: {}", url.unwrap_or_default()),
            );
        }
        // The address is the accent-coloured part; owner and expiry are context.
        let inner = (rect.w - 2.0 * pad).max(0.0);
        let mut x = rect.x + pad;
        if let Some(url) = url {
            x += p.text_fit(url, &caption, x, band.y, half, inner, roles.accent_text);
            p.text_fit(
                &format!(" \u{b7} {rest}"),
                &caption,
                x,
                band.y,
                half,
                (rect.x + rect.w - pad - x).max(0.0),
                roles.text_3,
            );
        } else {
            p.text_fit(&detail, &caption, x, band.y, half, inner, roles.text_3);
        }
    }
    p.scrollbar(area, p.px(content), offset, true);
}

/// The last path component, which is how a worktree is called.
fn worktree_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}
