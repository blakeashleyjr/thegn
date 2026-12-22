//! The usage overlay: a status strip, then sections for the model-proxy spend
//! and each account's rate-limit windows as meters against their limit.
//!
//! Colour is spent on meaning: the bar and figure of a window turn amber and
//! red at the same thresholds as the status bar's usage chip, and nothing is
//! accent-coloured. Every meter has a text alternative (see
//! `usage::window_spoken`). Rows are laid out from `usage::rows`, so the
//! scroll the key handler clamps is the scroll drawn.

use thegn_gfx::Rect;

use super::readout::{row_region, section, shows, status_strip};
use super::surface::frame;
use crate::net::facts::UsageFacts;
use crate::surfaces::geom::Geom;
use crate::surfaces::readout::{self, Freshness};
use crate::surfaces::usage::{self, Level, Row};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, radius, size, space};

const HINT: &str = "↑/↓ scroll · Read only · Esc close";

/// What the overlay is told besides the geometry.
pub(super) struct UsageView<'a> {
    pub facts: Option<&'a UsageFacts>,
    pub status: &'a str,
    pub refused: bool,
    pub stale: bool,
    pub fresh: Freshness,
    pub scroll: u32,
    pub now_ms: u64,
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, v: &UsageView<'_>) {
    let roles = p.roles();
    frame(p, g, "Usage", None, HINT);
    let view = status_strip(p, g.body, v.fresh, v.status, "usage");
    let Some(facts) = v.facts else {
        let msg = if v.refused {
            "The daemon refused the usage topic"
        } else {
            "Waiting for the usage topic"
        };
        p.empty_state(view, msg, &[], roles.text_2);
        return;
    };
    if v.stale {
        // The figures below are the last known, not a live reading: dimmer.
        p.set_dim(size::STALE_DIM);
    }
    let rows = usage::rows(facts);
    let scale = p.tokens().scale.max(f32::EPSILON);
    let total_px: f32 = rows.iter().map(|r| p.px(r.height())).sum();
    let offset =
        (readout::clamp_scroll(i64::from(v.scroll), usage::content_h(&rows), view.h / scale)
            as f32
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
        let band = Rect::new(view.x, y, (view.w - gutter).max(0.0), h);
        if shows(view, y, h) {
            paint_row(p, row, band, facts, v.now_ms);
        }
        y += h;
    }
    p.scrollbar(view, total_px, offset, true);
}

fn paint_row(p: &mut Painter<'_>, row: &Row, band: Rect, facts: &UsageFacts, now_ms: u64) {
    let roles = p.roles();
    let (label, caption) = (p.style(Type::Label), p.style(Type::Caption));
    let pad = p.sp(space::MD);
    match row {
        Row::Gap => {}
        Row::Section(title, count) => section(p, band, title, *count),
        Row::Message(text) => {
            p.empty_state(band, text, &[], roles.text_3);
        }
        Row::Spend => spend(p, band, facts),
        Row::Account(i) => {
            let account = &facts.accounts[*i];
            let heading = usage::heading(account);
            let plan = account.plan.as_deref().filter(|s| !s.is_empty());
            let spoken = plan.map_or(format!("{heading}, account"), |pl| {
                format!("{heading}, {pl} plan")
            });
            row_region(p, &("usage-account", i), band, &spoken);
            let mut right = band.x + band.w;
            if let Some(pl) = plan {
                let label = pl.to_uppercase();
                let w = p.chip_width(&label, false);
                let chip_h = p.px(size::CHIP_H);
                let chip = Rect::new(
                    right - w,
                    band.y + ((band.h - chip_h) / 2.0).floor(),
                    w,
                    chip_h,
                );
                p.chip_box(chip, &label, roles.info, false, false);
                right -= w + p.sp(space::SM);
            }
            let bold = p.bold(Type::Body);
            let mut x = band.x;
            if !account.label.is_empty() {
                x += p.text_fit(
                    &format!("{} · ", account.provider),
                    &bold,
                    x,
                    band.y,
                    band.h,
                    (right - x).max(0.0),
                    roles.text_3,
                );
                p.text_fit(
                    &account.label,
                    &bold,
                    x,
                    band.y,
                    band.h,
                    (right - x).max(0.0),
                    roles.text,
                );
            } else {
                p.text_fit(
                    &account.provider,
                    &bold,
                    x,
                    band.y,
                    band.h,
                    (right - x).max(0.0),
                    roles.text,
                );
            }
        }
        Row::Note(i) => {
            let note = usage::account_status(&facts.accounts[*i]).unwrap_or_default();
            row_region(p, &("usage-account-status", i), band, &note);
            p.text_fit(
                &note,
                &caption,
                band.x + pad,
                band.y,
                band.h,
                (band.w - pad).max(0.0),
                roles.text_3,
            );
        }
        Row::Window(i, j) => {
            let account = &facts.accounts[*i];
            let w = &account.windows[*j];
            row_region(
                p,
                &("usage-window", i, j),
                band,
                &usage::window_spoken(account, w, now_ms),
            );
            meter(p, band, w, now_ms, &label, &caption);
        }
    }
}

/// The spend card: the seven-day total, large, with its figures beside it.
fn spend(p: &mut Painter<'_>, band: Rect, facts: &UsageFacts) {
    let roles = p.roles();
    let hair = p.hair();
    let gap = p.sp(space::SM);
    let inset = p.sp(space::XS);
    let card = Rect::new(
        band.x,
        band.y + inset,
        band.w,
        (band.h - 2.0 * inset).max(0.0),
    );
    p.rquad(card, roles.raised, roles.border_soft, hair, radius::MD);
    let pad = p.sp(space::MD);
    let figures = usage::spend_figures(facts);
    let spoken = match &figures {
        Some((total, notes)) => format!(
            "Model proxy spend, last 7 days: {total}, {}",
            notes.join(", ")
        ),
        None => "Model proxy spend is unavailable".to_string(),
    };
    row_region(p, &"usage-spend", card, &spoken);
    let (over, heading_ty, caption) = (
        p.style(Type::Overline),
        p.bold(Type::Heading),
        p.style(Type::Caption),
    );
    let (over_h, heading_h) = (p.line(Type::Overline), p.line(Type::Heading));
    let top = card.y + ((card.h - over_h - heading_h) / 2.0).max(0.0).floor();
    match figures {
        Some((total, notes)) => {
            p.text_fit(
                "TOTAL SPEND",
                &over,
                card.x + pad,
                top,
                over_h,
                (card.w - 2.0 * pad).max(0.0),
                roles.text_3,
            );
            let total_w = p.text_fit(
                &total,
                &heading_ty,
                card.x + pad,
                top + over_h,
                heading_h,
                (card.w - 2.0 * pad).max(0.0),
                roles.text,
            );
            if card.w >= p.px(size::SPEND_NOTES_MIN_W) && !notes.is_empty() {
                // The rest of the figures, right-aligned in the card, one per line.
                let line = p.line(Type::Caption);
                let block = line * notes.len() as f32;
                let mut y = card.y + ((card.h - block) / 2.0).max(0.0).floor();
                let right = card.x + card.w - pad;
                let room = (right - (card.x + pad + total_w + gap)).max(0.0);
                for n in &notes {
                    let w = p.measure(n, &caption).min(room);
                    p.text_fit(n, &caption, right - w, y, line, w, roles.text_2);
                    y += line;
                }
            }
        }
        None => {
            let ty = p.style(Type::Body);
            p.text_fit(
                "Model proxy spend is unavailable",
                &ty,
                card.x + pad,
                card.y,
                card.h,
                (card.w - 2.0 * pad).max(0.0),
                roles.text_3,
            );
        }
    }
}

/// One window: its label, a bar filled to `used_percent`, the figure, and
/// when it resets.
fn meter(
    p: &mut Painter<'_>,
    band: Rect,
    w: &crate::net::facts::UsageWindow,
    now_ms: u64,
    label_ty: &thegn_gfx::TextStyle,
    caption: &thegn_gfx::TextStyle,
) {
    let roles = p.roles();
    let indent = p.sp(space::MD);
    let gap = p.sp(space::SM);
    let label_w = p.px(size::METER_LABEL_W);
    let pct_w = p.px(size::METER_PCT_W);
    let reset_w = if band.w >= p.px(size::METER_RESET_MIN_W) {
        p.px(size::METER_RESET_W)
    } else {
        0.0
    };
    let x0 = band.x + indent;
    p.text_fit(
        &w.label,
        label_ty,
        x0,
        band.y,
        band.h,
        label_w,
        roles.text_2,
    );
    let right = band.x + band.w;
    let reset_x = right - reset_w;
    let pct_right = if reset_w > 0.0 { reset_x - gap } else { right };
    let level = usage::level(w.used_percent);
    let tone = match level {
        Level::Ok => roles.success,
        Level::Warn => roles.warn,
        Level::Critical => roles.error,
    };
    let pct = usage::percent_text(w.used_percent);
    let mono = p.style(Type::MonoLabel);
    let pct_color = if level == Level::Ok {
        roles.text
    } else {
        tone.fg
    };
    p.text_fit(
        &pct,
        &mono,
        pct_right - pct_w,
        band.y,
        band.h,
        pct_w,
        pct_color,
    );
    if reset_w > 0.0
        && let Some(r) = usage::reset_label(w.resets_at, now_ms)
    {
        let rw = p.measure(&r, caption).min(reset_w);
        p.text_fit(&r, caption, right - rw, band.y, band.h, rw, roles.text_3);
    }
    let bar_x = x0 + label_w;
    let bar_w = (pct_right - pct_w - gap - bar_x).max(0.0);
    let bar_h = p.px(size::METER_H);
    let track = Rect::new(
        bar_x,
        band.y + ((band.h - bar_h) / 2.0).floor(),
        bar_w,
        bar_h,
    );
    p.rounded(track, roles.border_soft, radius::FULL);
    let fill_w = (track.w * usage::fill_fraction(w.used_percent)).round();
    if fill_w > 0.0 {
        // A sliver would round to nothing: any use at all shows.
        let fill = Rect::new(track.x, track.y, fill_w.max(track.h), track.h);
        p.rounded(fill, tone.fill, radius::FULL);
    }
}
