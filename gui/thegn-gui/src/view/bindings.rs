//! The searchable account, bundle and identity picker.
//!
//! Every choice is a two-line row: its name over a caption saying what its
//! state means. The row height is the two-line metric
//! ([`geom::TWO_LINE_ROW_H`]), the same number the key handler pages by, and
//! the geometry guard (`tests/geometry.rs`) holds the text inside it.

use thegn_gfx::Rect;

use super::surface::{field, frame};
use crate::hit::Hit;
use crate::surfaces::bindings::{BindingsState, DetailTone};
use crate::surfaces::{SurfaceHit, geom, geom::Geom};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, space};
use crate::ui::widgets::Control;

/// `wall_ms` is the app's injected wall clock; the view never reads one.
pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, s: &BindingsState, wall_ms: u64) {
    let Some(mode) = s.mode else { return };
    let roles = p.roles();
    frame(p, g, mode.title(), None, mode.hint());
    field(p, g, &s.filter, "Filter choices…");
    let search_id = p.id("search");
    p.name(search_id, &format!("Filter, {}", s.filter.text()));

    let scale = p.tokens().scale;
    let has_verification = s
        .data
        .as_ref()
        .is_some_and(|data| data.verification.is_some());
    let confirmation = s.confirmation_detail();
    let (error_band, list) = geom::bindings_list(
        g.body,
        scale,
        s.error.is_some() || has_verification || confirmation.is_some(),
        confirmation.is_some(),
    );
    let now_ms = i64::try_from(wall_ms).unwrap_or(i64::MAX);
    let verification = s.verification_detail(now_ms);
    if confirmation.is_some() {
        // The identity and scope about to be acted on outrank everything else
        // on this line until the choice is confirmed or withdrawn.
        let ty = p.style(Type::Caption);
        let req = s.confirm.as_ref();
        let action = req.map_or("action", |req| req.action.label());
        let target = req.map_or_else(String::new, |req| {
            format!("{} / {} · client {}", req.provider, req.account, req.client)
        });
        let owner = req.map_or_else(String::new, |req| format!("Owner: {}", req.owner));
        let scope = req.map_or_else(String::new, |req| {
            let capabilities = if req.capabilities.is_empty() {
                String::new()
            } else {
                format!(" [{}]", req.capabilities.join(", "))
            };
            format!("Permission: {}{capabilities}", req.scope)
        });
        let line_h = p.line(Type::Caption);
        for (index, line) in [
            format!("Confirm {action}: {target}"),
            owner,
            scope,
            "Press Enter again to authorize · Esc cancels".to_owned(),
        ]
        .iter()
        .enumerate()
        {
            p.text_fit(
                line,
                &ty,
                error_band.x,
                error_band.y + index as f32 * line_h,
                line_h,
                error_band.w,
                roles.warn.fg,
            );
        }
    } else if let Some((detail, tone)) = &verification {
        let ty = p.style(Type::Caption);
        p.text_fit(
            detail,
            &ty,
            error_band.x,
            error_band.y,
            error_band.h,
            error_band.w,
            match tone {
                crate::surfaces::bindings::DetailTone::Warn => roles.warn.fg,
                crate::surfaces::bindings::DetailTone::Quiet => roles.success.fg,
            },
        );
    } else if let Some(err) = &s.error {
        let ty = p.style(Type::Caption);
        p.text_fit(
            err,
            &ty,
            error_band.x,
            error_band.y,
            error_band.h,
            error_band.w,
            roles.warn.fg,
        );
    }
    let rows = s.choices();
    if rows.is_empty() {
        let (title, line) = if s.data.is_none() && s.error.is_none() {
            (
                "Loading choices…",
                "Asking the daemon for this worktree's bindings.",
            )
        } else if s.data.as_ref().is_some_and(|data| {
            s.mode == Some(crate::surfaces::bindings::PickerMode::Connections)
                && data.connections.is_empty()
        }) {
            (
                "No account access controls",
                "This daemon has no Connections inventory.",
            )
        } else if s.filter.text().is_empty() {
            (
                "No choices available",
                "No accounts or access controls are configured.",
            )
        } else {
            (
                "No matching choices",
                "Clear the filter to see every choice.",
            )
        };
        p.empty_state(list, title, &[line], roles.text_2);
        return;
    }

    let row_h = p.px(geom::TWO_LINE_ROW_H);
    let (title_ty, caption_ty) = (p.style(Type::Body), p.style(Type::Caption));
    let (title_h, caption_h) = (p.line(Type::Body), p.line(Type::Caption));
    // The two lines, centred in the row as one block.
    let lead = ((row_h - title_h - caption_h) / 2.0).max(0.0).floor();
    let pad = p.sp(space::MD);
    for (k, choice) in rows.iter().enumerate().skip(s.top) {
        let y = list.y + (k - s.top) as f32 * row_h;
        if y + row_h > list.y + list.h {
            break;
        }
        let rect = Rect::new(list.x, y, list.w, row_h);
        let id = p.id(&("binding-choice", k));
        let disabled = choice.disabled_reason.is_some() || s.busy;
        let (detail, tone) = choice.detail();
        let provider = choice.provider.as_deref().unwrap_or("");
        let spoken_state = if choice.active {
            "active"
        } else {
            detail.as_str()
        };
        p.name(
            id,
            &format!(
                "{}{}{}, {}, {}",
                provider,
                if provider.is_empty() { "" } else { " " },
                choice.name,
                spoken_state,
                if s.busy { "applying" } else { "ready" }
            ),
        );
        p.list_row(
            Control::new(id, rect, Hit::Surface(SurfaceHit::Row(k as u16)))
                .enabled(!disabled)
                .selected(k == s.selected),
            rect,
            true,
            false,
        );

        // The active choice wears a chip at the right edge; the title gives
        // way to it, never the other way round.
        let mut right = rect.x + rect.w - pad;
        if choice.active {
            let w = p.chip_width("Active", true);
            let chip_h = p.px(crate::ui::tokens::size::CHIP_H);
            let chip = Rect::new(
                right - w,
                rect.y + ((row_h - chip_h) / 2.0).floor(),
                w,
                chip_h,
            );
            p.chip_box(chip, "Active", roles.success, true, false);
            right -= w + p.sp(space::SM);
        }
        let x = rect.x + pad;
        let name_color = if disabled { roles.text_3 } else { roles.text };
        let mut tx = x;
        if !provider.is_empty() {
            tx += p.text_fit(
                &format!("{provider} · "),
                &title_ty,
                tx,
                rect.y + lead,
                title_h,
                (right - tx).max(0.0),
                roles.text_3,
            );
        }
        p.text_fit(
            &choice.name,
            &title_ty,
            tx,
            rect.y + lead,
            title_h,
            (right - tx).max(0.0),
            name_color,
        );
        p.text_fit(
            &detail,
            &caption_ty,
            x,
            rect.y + lead + title_h,
            caption_h,
            (right - x).max(0.0),
            match tone {
                DetailTone::Warn => roles.warn.fg,
                DetailTone::Quiet => roles.text_3,
            },
        );
        p.hline(
            rect.x + pad,
            rect.y + rect.h - p.hair(),
            rect.w - 2.0 * pad,
            roles.border_soft,
        );
    }
}
