//! The checks overlay: the search field, the checks grouped by workflow on
//! the left, the selected check's log on the right, and a bar of
//! trigger/rerun/cancel buttons below.

use thegn_gfx::Rect;

use super::surface::{field, frame};
use crate::hit::Hit;
use crate::surfaces::{
    SurfaceHit,
    checks::{self, Check, CheckListRow, ChecksState, CiButton, CiEnv},
    geom::{self, Geom},
};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Roles, Tone, Type, size, space};
use crate::ui::widgets::{ButtonKind, Control};

const HINT: &str = "↑/↓ select · type to search the log · Alt+T trigger · Alt+R rerun · Alt+F failed · Alt+X cancel · Esc";

/// The tone of a check state word, or `None` for one without a verdict.
fn state_tone(state: &str, roles: &Roles) -> Option<Tone> {
    match state.to_ascii_lowercase().as_str() {
        "success" | "passed" | "completed" => Some(roles.success),
        "failure" | "failed" | "error" | "timed_out" | "cancelled" => Some(roles.error),
        "in_progress" | "running" | "queued" | "pending" | "waiting" => Some(roles.warn),
        _ => None,
    }
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, s: &ChecksState, control_v1: bool) {
    let roles = p.roles();
    let title = format!("Checks · {}", s.worktree);
    frame(p, g, &title, None, HINT);
    field(p, g, &s.search, "Search the log");

    let gap = p.sp(space::SM);
    let row_h = p.px(size::ROW_WORKTREE);
    let bar_h = p.px(size::CONTROL_H);
    let body = g.body;
    let bar = Rect::new(body.x, (body.y + body.h - bar_h).max(body.y), body.w, bar_h);
    let main_h = (bar.y - body.y - gap).max(0.0);
    let split = (body.x + body.w * size::CHECKS_LIST_FRAC).round();
    let left = Rect::new(body.x, body.y, (split - body.x - gap).max(0.0), main_h);
    let right = Rect::new(
        split + gap,
        body.y,
        (body.x + body.w - split - gap).max(0.0),
        main_h,
    );
    p.vline(split, body.y, main_h, roles.border);
    list(p, left, s, row_h);
    log(p, right, s);
    action_bar(p, bar, s, control_v1);
}

/// The checks, a heading per workflow, scrolled to keep the selection in view.
fn list(p: &mut Painter<'_>, area: Rect, s: &ChecksState, row_h: f32) {
    let roles = p.roles();
    let pad = p.sp(space::SM);
    let mut top = area.y;
    if let Some(reason) = &s.unavailable {
        let ty = p.style(Type::Caption);
        let line = p.line(Type::Caption);
        p.text_fit(reason, &ty, area.x, top, line, area.w, roles.warn.fg);
        top += line + p.sp(space::XS);
    }
    let rows = checks::grouped_rows(&s.checks);
    if rows.is_empty() {
        let ty = p.style(Type::Label);
        p.text_fit(
            "No checks",
            &ty,
            area.x + pad,
            top,
            row_h,
            area.w,
            roles.text_3,
        );
        return;
    }
    let list = Rect::new(area.x, top, area.w, (area.y + area.h - top).max(0.0));
    let capacity = geom::capacity(list, row_h);
    let selected_row = rows
        .iter()
        .position(|r| matches!(r, CheckListRow::Check { index, .. } if *index == s.selected))
        .unwrap_or(0);
    let start = selected_row.saturating_sub(capacity.saturating_sub(1));
    for (n, row) in rows.iter().skip(start).take(capacity).enumerate() {
        let r = Rect::new(list.x, list.y + n as f32 * row_h, list.w, row_h);
        match row {
            CheckListRow::Workflow(name) => {
                let ty = p.style(Type::Overline);
                p.text_fit(name, &ty, r.x + pad, r.y, r.h, r.w - pad, roles.text_3);
            }
            CheckListRow::Check { index, check } => check_row(p, r, *index, check, s),
        }
    }
}

fn check_row(p: &mut Painter<'_>, r: Rect, index: usize, check: &Check, s: &ChecksState) {
    let roles = p.roles();
    let selected = index == s.selected;
    let hit = Hit::Surface(SurfaceHit::Row(u16::try_from(index).unwrap_or(u16::MAX)));
    let control = Control::new(p.id(&("check", index)), r, hit).selected(selected);
    p.name(control.id, &format!("{}, {}", check.name, check.state));
    p.list_row(control, r, selected, false);
    let pad = p.sp(space::SM);
    let label = p.style(Type::Label);
    let tone = state_tone(&check.state, roles);
    let right = r.x + r.w - pad;
    // The verdict dot, then the duration at the right edge.
    let mut text_x = r.x + pad;
    if let Some(t) = tone {
        let d = p.px(size::DOT);
        p.dot(text_x + d / 2.0, r.y + r.h / 2.0, d, t.fill);
        text_x += d + pad;
    }
    let mut room_right = right;
    if let Some(n) = check.duration_seconds {
        let w = p.text_right(&format!("{n}s"), &label, right, r.y, r.h, roles.text_3);
        room_right -= w + pad;
    }
    let body = p.style(Type::Body);
    p.text_fit(
        &check.name,
        &body,
        text_x,
        r.y,
        r.h,
        (room_right - text_x).max(0.0),
        roles.text,
    );
}

/// The selected check's name and state, then its (searched) log lines.
fn log(p: &mut Painter<'_>, area: Rect, s: &ChecksState) {
    let roles = p.roles();
    let selected = s.checks.get(s.selected);
    let lines = s.lines();
    let head_h = p.px(size::ROW_WORKTREE);
    if let Some(check) = selected {
        let label = p.style(Type::Label);
        let shown = p.text_right(
            &check.state.replace('_', " "),
            &label,
            area.x + area.w,
            area.y,
            head_h,
            state_tone(&check.state, roles).map_or(roles.text_3, |t| t.fg),
        );
        p.text_fit(
            &check.name,
            &p.bold(Type::Body),
            area.x,
            area.y,
            head_h,
            (area.w - shown - p.sp(space::SM)).max(0.0),
            roles.text,
        );
    }
    let found = s.matching_lines();
    let mono = p.style(Type::Mono);
    let line_h = p.px(geom::DIFF_LINE_H).max(p.line(Type::Mono));
    let rows = Rect::new(area.x, area.y + head_h, area.w, (area.h - head_h).max(0.0));
    if selected.is_some_and(|c| c.log.is_none()) {
        let ty = p.style(Type::Label);
        p.text_fit(
            "No log for this check: the daemon sent no run or job id",
            &ty,
            rows.x,
            rows.y,
            line_h,
            rows.w,
            roles.text_3,
        );
        return;
    }
    if selected.is_some() && lines.is_empty() {
        let ty = p.style(Type::Label);
        p.text_fit(
            "Nothing logged yet",
            &ty,
            rows.x,
            rows.y,
            line_h,
            rows.w,
            roles.text_3,
        );
        return;
    }
    if found.is_empty() && !lines.is_empty() {
        let ty = p.style(Type::Label);
        p.text_fit(
            "No log line matches",
            &ty,
            rows.x,
            rows.y,
            line_h,
            rows.w,
            roles.text_3,
        );
        return;
    }
    let visible = geom::capacity(rows, line_h);
    let offset = s.log_scroll.min(found.len().saturating_sub(visible));
    let num_w = p.measure("00000", &mono);
    let gap = p.sp(space::SM);
    for (n, (line_no, text)) in found.iter().skip(offset).take(visible).enumerate() {
        let y = rows.y + n as f32 * line_h;
        p.text_right(
            &(line_no + 1).to_string(),
            &mono,
            rows.x + num_w,
            y,
            line_h,
            roles.text_off,
        );
        let x = rows.x + num_w + gap;
        p.text_fit(
            text,
            &mono,
            x,
            y,
            line_h,
            (rows.x + rows.w - x).max(0.0),
            roles.text_2,
        );
    }
}

/// Trigger, rerun and cancel for the selected check's run; each is
/// enabled exactly when [`checks::availability`] allows it, and the first
/// reason one is off is the caption beside them.
fn action_bar(p: &mut Painter<'_>, bar: Rect, s: &ChecksState, control_v1: bool) {
    let roles = p.roles();
    let selected = s.checks.get(s.selected);
    let gap = p.sp(space::SM);
    let label = p.style(Type::Label);
    let pad = p.sp(space::MD);
    let env = CiEnv {
        control_v1,
        busy: s.busy,
    };
    let mut x = bar.x;
    let mut reason: Option<String> = None;
    // Trigger goes last: a narrow bar drops it before the run controls, and
    // the caption explains a rerun or cancel before the trigger.
    for button in [
        CiButton::RerunAll,
        CiButton::RerunFailed,
        CiButton::Cancel,
        CiButton::Trigger,
    ] {
        let name = button.label();
        let w = p.measure(name, &label) + 2.0 * pad;
        if x + w > bar.x + bar.w {
            return;
        }
        let verdict = checks::availability(selected, button, env);
        let c = Control::new(
            p.id(&("check-action", button.code())),
            Rect::new(x, bar.y, w, bar.h),
            Hit::Surface(SurfaceHit::Action(button.code())),
        );
        p.button(c.enabled(verdict.is_ok()), name, ButtonKind::Outline);
        if reason.is_none() {
            reason = verdict.err();
        }
        x += w + gap;
    }
    if let Some(reason) = s
        .busy
        .map(|op| format!("{} in progress…", op.label()))
        .or(reason)
    {
        let ty = p.style(Type::Caption);
        p.text_fit(
            &reason,
            &ty,
            x + gap,
            bar.y,
            bar.h,
            (bar.x + bar.w - x - gap).max(0.0),
            if s.busy.is_some() {
                roles.info.fg
            } else {
                roles.text_3
            },
        );
    }
}
