//! The queues overlay: three read-only columns (merge queue, pull request
//! queue, issues), each a heading with a count and two-line rows.

use thegn_gfx::Rect;

use super::surface::frame;
use crate::hit::Hit;
use crate::surfaces::{
    SurfaceHit,
    geom::{self, Geom},
    queues::QueuesState,
};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, size, space};

const HINT: &str = "Read only · Esc close";

/// One row: a title line and a muted detail line.
struct Item {
    title: String,
    detail: String,
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, s: &QueuesState) {
    let roles = p.roles();
    frame(p, g, "Queues and issues", None, HINT);
    let gap = p.sp(space::LG);
    let mut body = g.body;
    // Air under the header rule.
    let air = p.sp(space::SM);
    body.y += air;
    body.h = (body.h - air).max(0.0);
    if let Some(reason) = &s.unavailable {
        let ty = p.style(Type::Body);
        let h = p.line(Type::Body) + p.sp(space::SM);
        p.text_fit(reason, &ty, body.x, body.y, h, body.w, roles.warn.fg);
        body.y += h;
        body.h = (body.h - h).max(0.0);
    }
    let queue = |rows: &[crate::surfaces::queues::QueueRow]| -> Vec<Item> {
        rows.iter()
            .map(|r| Item {
                title: if r.id.is_empty() {
                    r.title.clone()
                } else {
                    format!("{} · {}", r.id, r.title)
                },
                detail: r
                    .detail
                    .as_ref()
                    .map_or_else(|| r.state.clone(), |d| format!("{} · {d}", r.state)),
            })
            .collect()
    };
    let issues: Vec<Item> = s
        .issues
        .iter()
        .map(|i| Item {
            title: if i.id.is_empty() {
                i.title.clone()
            } else {
                format!("{} · {}", i.id, i.title)
            },
            detail: i
                .assignee
                .as_ref()
                .map_or_else(|| i.status.clone(), |a| format!("{} · {a}", i.status)),
        })
        .collect();
    let columns = [
        (
            "Merge queue",
            queue(&s.merge_queue),
            "Nothing is queued to merge",
        ),
        (
            "PR queue",
            queue(&s.pr_queue),
            if s.pr_queue_configured == Some(false) {
                "PR queue is not configured"
            } else if s.pr_queue_configured == Some(true) {
                "No pull requests are queued"
            } else {
                "Unavailable: this daemon does not expose pr_queue.list"
            },
        ),
        ("Issues", issues, "No issues"),
    ];
    let w = ((body.w - gap * (columns.len() as f32 - 1.0)) / size::QUEUE_COLUMNS).floor();
    for (n, (title, items, empty)) in columns.iter().enumerate() {
        let x = body.x + n as f32 * (w + gap);
        let area = Rect::new(x, body.y, w, body.h);
        if n > 0 {
            p.vline(x - gap / 2.0, body.y, body.h, roles.border_soft);
        }
        column(p, area, title, items, empty);
    }
}

fn column(p: &mut Painter<'_>, area: Rect, title: &str, items: &[Item], empty: &str) {
    let roles = p.roles();
    let head_h = p.line(Type::Overline) + p.sp(space::SM);
    let count = items.len().to_string();
    p.section_header(
        title,
        Some(&count),
        area.x,
        area.y,
        area.w,
        head_h,
        roles.accent,
    );
    p.hline(area.x, area.y + head_h, area.w, roles.border);
    let pad = p.sp(space::XS);
    let row_h = p.line(Type::Body) + p.line(Type::Caption) + 2.0 * pad;
    let rows = Rect::new(
        area.x,
        area.y + head_h + pad,
        area.w,
        (area.h - head_h - pad).max(0.0),
    );
    if items.is_empty() {
        let ty = p.style(Type::Label);
        let line = p.line(Type::Label);
        p.text_fit(
            empty,
            &ty,
            rows.x,
            rows.y + p.sp(space::SM),
            line,
            rows.w,
            roles.text_3,
        );
        return;
    }
    let (body, caption) = (p.style(Type::Body), p.style(Type::Caption));
    for (i, item) in items.iter().take(geom::capacity(rows, row_h)).enumerate() {
        let r = Rect::new(rows.x, rows.y + i as f32 * row_h, rows.w, row_h);
        let item_id = p.id(&(title, i));
        p.area(item_id, r, Hit::Surface(SurfaceHit::Panel));
        p.name(item_id, &format!("{}, {}", item.title, item.detail));
        let line = p.line(Type::Body);
        p.text_fit(&item.title, &body, r.x, r.y + pad, line, r.w, roles.text);
        p.text_fit(
            &item.detail,
            &caption,
            r.x,
            r.y + pad + line,
            p.line(Type::Caption),
            r.w,
            roles.text_3,
        );
        p.hline(r.x, r.y + r.h, r.w, roles.border_soft);
    }
}
