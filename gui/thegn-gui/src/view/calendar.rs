//! The calendar overlay: a month grid, the selected day's agenda and the
//! world clocks, under the same status strip as the other read-only surfaces.
//!
//! Every date and time here is arithmetic on the client's UTC clock and the
//! zone offsets the daemon sent (see `surfaces::calendar`); the grid, agenda
//! and clocks share the body by `calendar::plan`, so a small window keeps the
//! selected week, its agenda and the clocks rather than a month it cannot read.

use thegn_gfx::Rect;

use super::readout::{row_region, section, status_strip};
use super::surface::frame;
use crate::app::App;
use crate::hit::Hit;
use crate::surfaces::calendar::{self, CalendarState};
use crate::surfaces::readout as ro;
use crate::surfaces::{SurfaceHit, geom::Geom};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, radius, size, space};

const HINT: &str = "h/j/k/l or arrows move · [ ] month · t today · Esc close";

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, state: &CalendarState, app: &App) {
    let roles = p.roles();
    let crumb = format!("{} {}", calendar::month_name(state.month), state.year);
    frame(p, g, "Calendar", Some(&crumb), HINT);
    if !state.available {
        p.empty_state(
            g.body,
            "The calendar is not available on this daemon",
            &["It needs a daemon that advertises calendar.v1."],
            roles.text_2,
        );
        return;
    }
    let view = app.calendar_view(state.year, state.month);
    let snap = app.calendar_stale(state.year, state.month);
    let (stale, since) = snap.unwrap_or((None, None));
    let refusal = state.refusal.as_deref();
    let mut status = ro::status_line(
        "Calendar data",
        stale,
        since,
        app.wall_now_ms(),
        refusal,
        view.is_some_and(|v| v.truncated),
    );
    if let Some(error) = view.and_then(|v| v.error.as_deref()) {
        status.push_str(&format!(" · {error}"));
    }
    let fresh = if view.is_none() && refusal.is_none() {
        ro::Freshness::Unknown
    } else {
        ro::freshness(stale, refusal.is_some())
    };
    let area = status_strip(p, g.body, fresh, &status, "calendar");
    if refusal.is_some() {
        p.empty_state(area, "The daemon refused this month", &[], roles.text_2);
        return;
    }
    let Some(view) = view else {
        p.empty_state(area, "Waiting for this month's calendar", &[], roles.text_2);
        return;
    };
    if stale == Some(true) {
        p.set_dim(size::STALE_DIM);
    }
    let now = app.wall_now_ms();
    let utc = now as i64;
    let sunday = calendar::sunday_first(Some(view));
    let total_rows = calendar::grid_rows(state.year, state.month, sunday, view.six_weeks);
    let selected_slot = calendar::selected_slot(state, sunday);
    let date_key = state.selected_date();
    let agenda = calendar::agenda(view, &date_key);
    let clocks: Vec<_> = view.clocks.iter().collect();
    let line = p.line(Type::Body);
    let plan = calendar::plan(
        area.h,
        line,
        total_rows,
        selected_slot / 7,
        if view.show_agenda {
            agenda.len().max(2).min(if view.agenda_rows == 0 {
                6
            } else {
                view.agenda_rows.max(2)
            })
        } else {
            0
        },
        clocks.len(),
    );
    let today = calendar::home_zone(view).date_at(utc);
    let cell_w = area.w / calendar::COLUMNS;

    // Weekday headings.
    let heading = p.style(Type::Label);
    let names = if sunday {
        ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"]
    } else {
        ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
    };
    for (i, name) in names.iter().enumerate() {
        p.text_fit(
            name,
            &heading,
            area.x + i as f32 * cell_w,
            area.y,
            line,
            cell_w,
            roles.text_3,
        );
    }
    let grid_y = area.y + line;

    // The grid.
    let hair = p.hair();
    let body = p.style(Type::Body);
    let today_style = p.bold(Type::Body);
    for r in 0..plan.rows {
        let row = plan.first_row + r;
        for c in 0..7 {
            let slot = row * 7 + c;
            let date = calendar::slot_date(state.year, state.month, sunday, slot);
            let key = calendar::date_key(date);
            let in_month = (date.0, date.1) == (state.year, state.month);
            let rect = Rect::new(
                area.x + c as f32 * cell_w,
                grid_y + r as f32 * plan.cell_h,
                cell_w,
                plan.cell_h,
            );
            let inner = Rect::new(
                rect.x + hair,
                rect.y + hair,
                (rect.w - 2.0 * hair).max(0.0),
                (rect.h - 2.0 * hair).max(0.0),
            );
            let picked = slot == selected_slot;
            if picked {
                p.rquad(inner, roles.selected, roles.accent, hair, radius::SM);
            } else if date == today {
                p.rquad(inner, roles.base, roles.accent, hair, radius::SM);
            }
            let id = p.id(&("calendar-day", slot));
            let marked = view.show_markers && calendar::has_events(view, &key);
            let spoken = format!(
                "{}{}{}",
                calendar::short_date(date),
                if date == today { ", today" } else { "" },
                if marked { ", has events" } else { "" }
            );
            p.name(id, &spoken);
            p.area(
                id,
                rect,
                Hit::Surface(SurfaceHit::Row(u16::try_from(slot).unwrap_or(u16::MAX))),
            );
            let color = if date == today {
                roles.accent_text
            } else if in_month {
                roles.text
            } else {
                roles.text_3
            };
            let style = if date == today { &today_style } else { &body };
            let pad = p.sp(space::SM);
            p.text_fit(
                &date.2.to_string(),
                style,
                rect.x + pad,
                rect.y,
                rect.h,
                (rect.w - 2.0 * pad).max(0.0),
                color,
            );
            if marked {
                // A dot just after the number: it belongs to this day.
                let d = p.px(size::DOT) * calendar::MARK;
                let shown = p.measure(&date.2.to_string(), style);
                let (dx, dy) = calendar::marker_center(rect.w, rect.h, pad, shown, d);
                p.dot(
                    rect.x + dx,
                    rect.y + dy,
                    d,
                    if in_month { roles.accent } else { roles.text_3 },
                );
            }
        }
    }
    let mut y = grid_y + plan.rows as f32 * plan.cell_h + line * calendar::GAP;

    // The agenda of the selected day.
    if plan.agenda_rows > 0 {
        let home = if view.home_zone.is_empty() {
            String::new()
        } else {
            format!(" · {}", view.home_zone)
        };
        let title = format!(
            "{}{home}",
            calendar::short_date((state.year, state.month, state.selected_day))
        );
        section(
            p,
            Rect::new(area.x, y, area.w, line),
            &title,
            Some(agenda.len()),
        );
        y += line;
        let row_h = line * calendar::ROW;
        let time_w = p.px(calendar::TIME_W).min(area.w * calendar::TIME_FRAC);
        let (time_style, text_style) = (p.style(Type::Label), p.style(Type::Body));
        if agenda.is_empty() {
            let note = if view.has_sources {
                "No events"
            } else {
                "No calendar sources are configured"
            };
            let band = Rect::new(area.x, y, area.w, row_h);
            row_region(p, &"calendar-empty", band, note);
            p.text_fit(
                note,
                &text_style,
                band.x,
                band.y,
                band.h,
                band.w,
                roles.text_3,
            );
            y += row_h;
        }
        for (i, event) in agenda.iter().take(plan.agenda_rows).enumerate() {
            let band = Rect::new(area.x, y, area.w, row_h);
            // The last line says how many more when there are two or more lines;
            // a one-line agenda shows the first event (the heading has the count).
            let last = plan.agenda_rows >= 2
                && i + 1 == plan.agenda_rows
                && agenda.len() > plan.agenda_rows;
            let more = agenda.len() - (plan.agenda_rows - 1);
            row_region(
                p,
                &("calendar-event", i),
                band,
                &if last {
                    format!("{more} more events")
                } else {
                    format!("{}, {}", event.time, event.title)
                },
            );
            if last {
                p.text_fit(
                    &format!("+{more} more"),
                    &text_style,
                    band.x,
                    band.y,
                    band.h,
                    band.w,
                    roles.text_3,
                );
            } else {
                let tone = if event.all_day {
                    roles.accent_text
                } else {
                    roles.text_2
                };
                p.text_fit(
                    &event.time,
                    &time_style,
                    band.x,
                    band.y,
                    band.h,
                    time_w,
                    tone,
                );
                p.text_fit(
                    &event.title,
                    &text_style,
                    band.x + time_w,
                    band.y,
                    band.h,
                    (band.w - time_w).max(0.0),
                    roles.text,
                );
            }
            y += row_h;
        }
        y += line * calendar::GAP;
    }

    // The world clocks, ticking from the client's clock.
    if plan.clock_rows > 0 {
        section(
            p,
            Rect::new(area.x, y, area.w, line),
            "World clocks",
            Some(clocks.len()),
        );
        y += line;
        let row_h = line * calendar::ROW;
        let text_style = p.style(Type::Body);
        for (i, clock) in clocks.iter().take(plan.clock_rows).enumerate() {
            let band = Rect::new(area.x, y, area.w, row_h);
            let text = calendar::clock_line(view, clock, utc);
            row_region(p, &("calendar-clock", i), band, &text);
            let color = if clock.is_home {
                roles.text
            } else {
                roles.text_2
            };
            p.text_fit(&text, &text_style, band.x, band.y, band.h, band.w, color);
            y += row_h;
        }
    }
}
