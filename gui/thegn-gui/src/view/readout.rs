//! Painting shared by the usage and monitor overlays: the status strip, the
//! section headings and the scrolling column.

use thegn_gfx::Rect;

use crate::hit::Hit;
use crate::surfaces::SurfaceHit;
use crate::surfaces::readout::{Freshness, STRIP_H};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Tone, Type, space};

/// The chip's tone for a freshness.
pub(super) fn tone(p: &Painter<'_>, f: Freshness) -> Tone {
    let roles = p.roles();
    match f {
        Freshness::Live => roles.success,
        Freshness::Stale => roles.warn,
        Freshness::Refused => roles.error,
        Freshness::Unknown => roles.info,
    }
}

/// The fixed strip above the scrolling body: a chip with the freshness word
/// and the full status sentence beside it. Returns the body's viewport (the
/// rest of `body`). The sentence is named for a screen reader.
pub(super) fn status_strip(
    p: &mut Painter<'_>,
    body: Rect,
    fresh: Freshness,
    status: &str,
    key: &str,
) -> Rect {
    let roles = p.roles();
    let strip_h = p.px(STRIP_H).min(body.h);
    let strip = Rect::new(body.x, body.y, body.w, strip_h);
    let chip_h = p.px(crate::ui::tokens::size::CHIP_H);
    let w = p.chip_width(fresh.word(), true);
    let chip = Rect::new(
        strip.x,
        strip.y + ((strip.h - chip_h) / 2.0).floor(),
        w,
        chip_h,
    );
    p.chip_box(chip, fresh.word(), tone(p, fresh), true, false);
    let x = chip.x + chip.w + p.sp(space::SM);
    let id = p.id(&(key, "status"));
    p.area(id, strip, Hit::Surface(SurfaceHit::Panel));
    p.name(id, &format!("{}: {status}", fresh.word()));
    let ty = p.style(Type::Label);
    let color = match fresh {
        Freshness::Refused | Freshness::Stale => roles.warn.fg,
        _ => roles.text_2,
    };
    p.text_fit(
        status,
        &ty,
        x,
        strip.y,
        strip.h,
        (strip.x + strip.w - x).max(0.0),
        color,
    );
    p.hline(
        strip.x,
        strip.y + strip.h - p.hair(),
        strip.w,
        roles.border_soft,
    );
    Rect::new(
        body.x,
        body.y + strip_h,
        body.w,
        (body.h - strip_h).max(0.0),
    )
}

/// A section heading in `band`: the overline, its count, a rule under it.
pub(super) fn section(p: &mut Painter<'_>, band: Rect, title: &str, count: Option<usize>) {
    let roles = p.roles();
    let n = count.map(|n| n.to_string());
    p.section_header(
        title,
        n.as_deref(),
        band.x,
        band.y,
        band.w,
        band.h,
        roles.text_3,
    );
    p.hline(
        band.x,
        band.y + band.h - p.hair(),
        band.w,
        roles.border_soft,
    );
}

/// A named, non-interactive region over `band`: what the tree reads for a
/// row whose content is drawn text. Also the rectangle the geometry guard
/// holds the row's text inside.
pub(super) fn row_region(p: &mut Painter<'_>, key: &impl std::hash::Hash, band: Rect, name: &str) {
    let id = p.id(key);
    p.area(id, band, Hit::Surface(SurfaceHit::Panel));
    p.name(id, name);
}

/// Whether a row of height `h` at `y` lies wholly inside `view`: a row that is
/// not is skipped, never half-drawn over the frame.
pub(super) fn shows(view: Rect, y: f32, h: f32) -> bool {
    y >= view.y && y + h <= view.y + view.h
}
