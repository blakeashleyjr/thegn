//! The pipeline board: the daemon's dispatch roster, one column per stage.
//!
//! Read only. A status strip says how fresh the roster is; each run is a
//! two-line card (the issue and its status, then the worktree, the agent and
//! how long it has been going). In a window too narrow for columns the stages
//! stack under headings instead. The elapsed time is the client's own
//! arithmetic on the dispatch time; see `surfaces::pipeline`.

use thegn_gfx::Rect;

use super::readout::{section, shows, status_strip};
use super::surface::frame;
use crate::app::App;
use crate::app::overlay_data::UNREADABLE_TEXT;
use crate::hit::Hit;
use crate::surfaces::pipeline::{self, Class};
use crate::surfaces::readout as ro;
use crate::surfaces::{SurfaceHit, geom::Geom};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Tone, Type, radius, size, space};
use crate::ui::widgets::Control;

const HINT: &str = "↑/↓ select · Enter go to worktree · Read only · Esc close";

fn tone(p: &Painter<'_>, class: Class) -> Tone {
    let roles = p.roles();
    match class {
        Class::Active => roles.info,
        Class::Waiting => roles.warn,
        Class::Queued => roles.teal,
        Class::Quiet => roles.purple,
        Class::Good => roles.success,
        Class::Bad => roles.error,
    }
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, a: &App, state: &pipeline::PipelineState) {
    let roles = p.roles();
    frame(p, g, "Pipeline board", None, HINT);
    if !a.daemon_features.pipeline_v1 {
        p.empty_state(
            g.body,
            "Pipeline is not available on this daemon",
            &["It needs a daemon that advertises pipeline.v1."],
            roles.text_2,
        );
        return;
    }
    let refusal = a.topic_refusal("pipeline");
    let snap = a.pipeline_snapshot();
    let truncated = snap.data.as_ref().is_some_and(|v| v.truncated);
    let status = ro::status_line(
        "Pipeline data",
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
        "pipeline",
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
            "The daemon refused the pipeline topic",
            &["Pair again with --allow-topic pipeline."],
            roles.text_2,
        );
        return;
    }
    let Some(view) = snap.data else {
        if a.topic_unreadable("pipeline") {
            p.empty_state(area, UNREADABLE_TEXT, &["The daemon sent a shape of the pipeline topic this app does not understand yet."], roles.text_2);
        } else {
            p.empty_state(area, "Waiting for the pipeline topic", &[], roles.text_2);
        }
        return;
    };
    if view.rows.is_empty() {
        p.empty_state(
            area,
            "No pipeline runs",
            &["Runs appear when an issue is dispatched to an agent."],
            roles.text_2,
        );
        return;
    }
    if snap.stale == Some(true) {
        // The runs below are the last known, not a live roster: dimmer.
        p.set_dim(size::STALE_DIM);
    }
    let scale = p.tokens().scale.max(f32::EPSILON);
    let stages = pipeline::stages(&view);
    let board = pipeline::board_mode(area.w / scale, stages.len());
    let row_h = p.px(crate::surfaces::geom::TWO_LINE_ROW_H);
    let head_h = p.px(pipeline::STAGE_HEADER_H);
    let content = pipeline::content_h(&view, board);
    let viewport = pipeline::viewport_h(area.h / scale, board);
    let offset =
        (ro::clamp_scroll(i64::from(state.scroll), content, viewport) as f32 * scale).round();
    let now = a.wall_now_ms();
    let selected_row = pipeline::ordered_rows(&view);
    // The rectangle rows scroll within (columns keep their headings fixed).
    let rows_area = if board {
        Rect::new(area.x, area.y + head_h, area.w, (area.h - head_h).max(0.0))
    } else {
        area
    };
    let gutter = if p.px(content) > rows_area.h {
        p.px(size::SCROLLBAR) + p.sp(space::SM)
    } else {
        0.0
    };
    let gap = p.sp(space::MD);
    let usable_w = (area.w - gutter).max(0.0);
    let col_w = if board {
        ((usable_w - gap * (stages.len() - 1) as f32) / stages.len() as f32).max(0.0)
    } else {
        usable_w
    };
    let mut index = 0usize;
    let mut y_stack = area.y - offset;
    for (col, stage) in stages.iter().enumerate() {
        let rows: Vec<&thegn_proto::view::PipelineRowView> =
            view.rows.iter().filter(|r| &r.stage == stage).collect();
        let x = if board {
            area.x + col as f32 * (col_w + gap)
        } else {
            area.x
        };
        if board {
            // A lane: its own quiet background from the heading to the bottom.
            p.rquad(
                Rect::new(x, area.y, col_w, (area.h - p.sp(space::XS)).max(0.0)),
                roles.base,
                roles.border_soft,
                p.hair(),
                radius::MD,
            );
            let inset = p.sp(space::SM);
            section(
                p,
                Rect::new(x + inset, area.y, (col_w - 2.0 * inset).max(0.0), head_h),
                stage,
                Some(rows.len()),
            );
        } else {
            let band = Rect::new(x, y_stack, col_w, head_h);
            if shows(area, band.y, band.h) {
                section(p, band, stage, Some(rows.len()));
            }
            y_stack += head_h;
        }
        for (i, row) in rows.iter().enumerate() {
            let y = if board {
                rows_area.y + i as f32 * row_h - offset
            } else {
                y_stack
            };
            if !board {
                y_stack += row_h;
            }
            let this = index;
            index += 1;
            debug_assert!(selected_row.get(this).is_some_and(|r| r.id == row.id));
            if !shows(rows_area, y, row_h) {
                continue;
            }
            let inset = if board { p.sp(space::XS) } else { 0.0 };
            card(
                p,
                Rect::new(x + inset, y, (col_w - 2.0 * inset).max(0.0), row_h),
                row,
                this,
                this == state.selected,
                now,
            );
        }
    }
    p.scrollbar(rows_area, p.px(content), offset, true);
}

/// One run: the issue and its status chip, then where and for how long.
fn card(
    p: &mut Painter<'_>,
    rect: Rect,
    row: &thegn_proto::view::PipelineRowView,
    index: usize,
    selected: bool,
    now_ms: u64,
) {
    let roles = p.roles();
    let id = p.id(&("pipeline-card", index));
    let label = pipeline::status_label(&row.status);
    let elapsed = pipeline::elapsed_label(row, now_ms);
    let issue = if row.issue.is_empty() {
        format!("run {}", row.id)
    } else {
        row.issue.clone()
    };
    let detail = [row.worktree.as_str(), row.agent.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .chain(elapsed.clone())
        .collect::<Vec<_>>()
        .join(" · ");
    p.name(id, &format!("{issue}, {label}, {detail}"));
    let idx = u16::try_from(index).unwrap_or(u16::MAX);
    p.list_row(
        Control::new(id, rect, Hit::Surface(SurfaceHit::Row(idx))).selected(selected),
        rect,
        true,
        false,
    );
    let pad = p.sp(space::MD);
    let (title, caption) = (p.bold(Type::Body), p.style(Type::Caption));
    let half = rect.h / 2.0;
    let mut right = rect.x + rect.w - pad;
    let chip_w = p.chip_width(&label, true);
    // A chip that would crowd the issue is dropped; the caption still has the
    // status in the accessibility name above.
    if chip_w <= (rect.w - 2.0 * pad) * 0.5 {
        let chip_h = p.px(size::CHIP_H);
        let chip = Rect::new(
            right - chip_w,
            rect.y + ((half - chip_h) / 2.0).max(0.0),
            chip_w,
            chip_h.min(half),
        );
        p.chip_box(
            chip,
            &label,
            tone(p, pipeline::class(&row.status)),
            true,
            false,
        );
        right -= chip_w + p.sp(space::SM);
    }
    p.text_fit(
        &issue,
        &title,
        rect.x + pad,
        rect.y,
        half,
        (right - rect.x - pad).max(0.0),
        roles.text,
    );
    p.text_fit(
        &detail,
        &caption,
        rect.x + pad,
        rect.y + half,
        half,
        (rect.w - 2.0 * pad).max(0.0),
        roles.text_2,
    );
}
