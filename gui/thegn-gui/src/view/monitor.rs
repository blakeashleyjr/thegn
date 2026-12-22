//! The monitor overlay: a status strip, the scrape targets as a table (status
//! dot, name, status, samples, last seen) with their details under them, and
//! this client's frame figures as a compact block of tiles.
//!
//! Rows come from `monitor::rows`, so the scroll the key handler clamps is
//! the scroll drawn. Targets are toned by health (and the dot is not the only
//! cue: the status is also a word); the frame cost shows a dash until there
//! are enough frames to be a statistic.

use thegn_gfx::Rect;

use super::readout::{row_region, section, shows, status_strip};
use super::surface::frame;
use crate::net::facts::{Health, MetricsFacts};
use crate::surfaces::geom::Geom;
use crate::surfaces::monitor::{self, Row, Signal};
use crate::surfaces::readout::{self, Freshness};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Tone, Type, radius, size, space};

const HINT: &str = "↑/↓ scroll · Read only · Esc close";

/// What the overlay is told besides the geometry.
pub(super) struct MonitorView<'a> {
    pub facts: Option<&'a MetricsFacts>,
    pub status: &'a str,
    pub refused: bool,
    pub stale: bool,
    pub stale_since_ms: Option<u64>,
    pub fresh: Freshness,
    pub scroll: u32,
    pub now_ms: u64,
    pub client: &'a crate::view::StatusFacts,
}

/// The tone of a target's health.
fn health_tone(p: &Painter<'_>, h: Health) -> Tone {
    let roles = p.roles();
    match monitor::health_signal(h) {
        Signal::Healthy => roles.success,
        Signal::Delayed => roles.warn,
        Signal::Failed => roles.error,
    }
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, v: &MonitorView<'_>) {
    frame(p, g, "Monitor", None, HINT);
    let view = status_strip(p, g.body, v.fresh, v.status, "monitor");
    let scale = p.tokens().scale.max(f32::EPSILON);
    let cols = monitor::tile_cols(view.w / scale);
    let rows = monitor::rows(v.facts, v.refused, cols);
    if v.stale {
        // The targets are the last known, not a live reading: dimmer. The
        // client's own block below is always live.
        p.set_dim(size::STALE_DIM);
    }
    let total_px: f32 = rows.iter().map(|r| p.px(r.height())).sum();
    let offset = (readout::clamp_scroll(
        i64::from(v.scroll),
        monitor::content_h(&rows),
        view.h / scale,
    ) as f32
        * scale)
        .round();
    // Room for the scrollbar when there is one: rows never run under its thumb.
    let gutter = if total_px > view.h {
        p.px(size::SCROLLBAR) + p.sp(space::SM)
    } else {
        0.0
    };
    let mut y = view.y - offset;
    for row in &rows {
        let h = p.px(row.height());
        if matches!(row, Row::Section("This client · frame stats", _)) {
            p.set_dim(1.0);
        }
        let band = Rect::new(view.x, y, (view.w - gutter).max(0.0), h);
        if shows(view, y, h) {
            paint_row(p, row, band, v);
        }
        y += h;
    }
    p.scrollbar(view, total_px, offset, true);
}

fn paint_row(p: &mut Painter<'_>, row: &Row, band: Rect, v: &MonitorView<'_>) {
    let roles = p.roles();
    let (body, caption, mono) = (
        p.style(Type::Body),
        p.style(Type::Caption),
        p.style(Type::MonoLabel),
    );
    let pad = p.sp(space::MD);
    let facts = v.facts;
    match row {
        Row::Gap => {}
        Row::Section(title, count) => section(p, band, title, *count),
        Row::Message(text) => {
            p.empty_state(band, text, &[], roles.text_3);
        }
        Row::TableHead => {
            let cols = table_cols(p, band);
            let ty = p.style(Type::Overline);
            for (x, w, text, right) in [
                (cols.name_x, cols.name_w, "TARGET", false),
                (cols.status_x, cols.status_w, "STATUS", false),
                (cols.samples_x, cols.samples_w, "SAMPLES", true),
                (cols.seen_x, cols.seen_w, "LAST SEEN", true),
            ] {
                if w > 0.0 {
                    let tw = p.measure(text, &ty).min(w);
                    let tx = if right { x + w - tw } else { x };
                    p.text_fit(text, &ty, tx, band.y, band.h, w, roles.text_3);
                }
            }
        }
        Row::Target(i) => {
            let Some(t) = facts.and_then(|m| m.targets.get(*i)) else {
                return;
            };
            let cols = table_cols(p, band);
            let tone = health_tone(p, t.health);
            let word = monitor::health_word(t.health);
            let seen = monitor::last_seen(t.health, v.stale_since_ms, v.stale, v.now_ms);
            row_region(
                p,
                &("metric-target", i),
                band,
                &match &t.error {
                    Some(e) => format!(
                        "{}, {word}, {} samples, last seen {seen}, {e}",
                        t.name, t.samples
                    ),
                    None => format!(
                        "{}, {word}, {} samples, last seen {seen}",
                        t.name, t.samples
                    ),
                },
            );
            let d = p.px(size::DOT);
            p.dot(band.x + d / 2.0, band.y + band.h / 2.0, d, tone.fill);
            let bold = p.bold(Type::Body);
            p.text_fit(
                &t.name,
                &bold,
                cols.name_x,
                band.y,
                band.h,
                cols.name_w,
                roles.text,
            );
            p.text_fit(
                word,
                &body,
                cols.status_x,
                band.y,
                band.h,
                cols.status_w,
                tone.fg,
            );
            if cols.samples_w > 0.0 {
                let s = t.samples.to_string();
                let sw = p.measure(&s, &mono).min(cols.samples_w);
                p.text_fit(
                    &s,
                    &mono,
                    cols.samples_x + cols.samples_w - sw,
                    band.y,
                    band.h,
                    sw,
                    roles.text_2,
                );
            }
            if cols.seen_w > 0.0 {
                let sw = p.measure(&seen, &caption).min(cols.seen_w);
                p.text_fit(
                    &seen,
                    &caption,
                    cols.seen_x + cols.seen_w - sw,
                    band.y,
                    band.h,
                    sw,
                    roles.text_3,
                );
            }
            p.hline(
                band.x,
                band.y + band.h - p.hair(),
                band.w,
                roles.border_soft,
            );
        }
        Row::Source(i) => {
            let Some(t) = facts.and_then(|m| m.targets.get(*i)) else {
                return;
            };
            let indent = pad + p.px(size::DOT);
            p.text_fit(
                &t.source,
                &mono,
                band.x + indent,
                band.y,
                band.h,
                (band.w - indent).max(0.0),
                roles.text_3,
            );
        }
        Row::Error(i) => {
            let Some(t) = facts.and_then(|m| m.targets.get(*i)) else {
                return;
            };
            let indent = pad + p.px(size::DOT);
            if let Some(e) = &t.error {
                p.text_fit(
                    e,
                    &caption,
                    band.x + indent,
                    band.y,
                    band.h,
                    (band.w - indent).max(0.0),
                    roles.warn.fg,
                );
            }
        }
        Row::Sample(i, j) => {
            let Some(m) = facts
                .and_then(|m| m.targets.get(*i))
                .and_then(|t| t.measurements.get(*j))
            else {
                return;
            };
            let indent = pad + p.px(size::DOT);
            let text = monitor::measurement_label(m);
            p.text_fit(
                &text,
                &mono,
                band.x + indent,
                band.y,
                band.h,
                (band.w - indent).max(0.0),
                roles.text_2,
            );
        }
        Row::MoreSamples(_, n) => {
            let indent = pad + p.px(size::DOT);
            p.text_fit(
                &format!("+{n} more"),
                &caption,
                band.x + indent,
                band.y,
                band.h,
                (band.w - indent).max(0.0),
                roles.text_3,
            );
        }
        Row::Truncated => {
            p.text_fit(
                "Metrics snapshot is truncated",
                &caption,
                band.x,
                band.y,
                band.h,
                band.w,
                roles.warn.fg,
            );
        }
        Row::Tiles(first, cols) => tiles(p, band, *first, *cols, v.client),
        Row::Footnote => {
            let text = monitor::cost_footnote(v.client.cpu_samples);
            let lines = p.wrap(&text, &caption, band.w, 2);
            let lh = p.line(Type::Caption);
            let mut y = band.y + p.sp(space::XS);
            for l in &lines {
                p.text_fit(l, &caption, band.x, y, lh, band.w, roles.text_3);
                y += lh;
            }
        }
    }
}

/// The table's columns for a row band: name takes what the others leave.
struct Cols {
    name_x: f32,
    name_w: f32,
    status_x: f32,
    status_w: f32,
    samples_x: f32,
    samples_w: f32,
    seen_x: f32,
    seen_w: f32,
}

fn table_cols(p: &Painter<'_>, band: Rect) -> Cols {
    let gap = p.sp(space::SM);
    let dot = p.px(size::DOT) + p.sp(space::SM);
    let seen_w = if band.w >= p.px(size::TABLE_SEEN_MIN_W) {
        p.px(size::TABLE_SEEN_W)
    } else {
        0.0
    };
    let samples_w = if band.w >= p.px(size::TABLE_SAMPLES_MIN_W) {
        p.px(size::TABLE_SAMPLES_W)
    } else {
        0.0
    };
    let status_w = p.px(size::TABLE_STATUS_W);
    let right = band.x + band.w;
    let seen_x = right - seen_w;
    let samples_x = seen_x - if seen_w > 0.0 { gap } else { 0.0 } - samples_w;
    let status_x = samples_x - if samples_w > 0.0 { gap } else { 0.0 } - status_w;
    let name_x = band.x + dot;
    Cols {
        name_x,
        name_w: (status_x - gap - name_x).max(0.0),
        status_x,
        status_w,
        samples_x,
        samples_w,
        seen_x,
        seen_w,
    }
}

/// One row of the client's stat tiles.
fn tiles(p: &mut Painter<'_>, band: Rect, first: usize, cols: usize, c: &crate::view::StatusFacts) {
    let roles = p.roles();
    let hair = p.hair();
    let gap = p.sp(space::SM);
    let cost = monitor::frame_cost(c.cpu_p50_ms, c.cpu_p99_ms, c.cpu_samples);
    let over = |ms: f64| ms > monitor::FRAME_BUDGET_MS;
    let stats: [(&str, String, bool); monitor::TILES] = [
        ("Presented", c.presented.to_string(), false),
        ("Skipped", c.skipped.to_string(), false),
        (
            "Frame cost p50",
            monitor::cost_text(cost.map(|x| x.0)),
            cost.is_some_and(|x| over(x.0)),
        ),
        (
            "Frame cost p99",
            monitor::cost_text(cost.map(|x| x.1)),
            cost.is_some_and(|x| over(x.1)),
        ),
        ("Draw calls · last", c.last_draws.to_string(), false),
        (
            "Upload · last",
            crate::view::human_bytes(c.last_bytes),
            false,
        ),
    ];
    let cols = cols.max(1);
    let tile_w = ((band.w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
    let tile_h = (band.h - p.sp(space::XS)).max(0.0);
    let (cap, val) = (p.style(Type::Caption), p.bold(Type::Body));
    let (cap_h, val_h) = (p.line(Type::Caption), p.line(Type::Body));
    for k in 0..cols {
        let Some((name, value, warn)) = stats.get(first + k) else {
            break;
        };
        let tile = Rect::new(band.x + k as f32 * (tile_w + gap), band.y, tile_w, tile_h);
        p.rquad(tile, roles.raised, roles.border_soft, hair, radius::MD);
        row_region(
            p,
            &("client-stat", first + k),
            tile,
            &format!("{name}: {value}"),
        );
        let pad = p.sp(space::MD);
        let top = tile.y + ((tile.h - cap_h - val_h) / 2.0).max(0.0).floor();
        let inner = (tile.w - 2.0 * pad).max(0.0);
        p.text_fit(name, &cap, tile.x + pad, top, cap_h, inner, roles.text_3);
        p.text_fit(
            value,
            &val,
            tile.x + pad,
            top + cap_h,
            val_h,
            inner,
            if *warn { roles.warn.fg } else { roles.text },
        );
    }
}
