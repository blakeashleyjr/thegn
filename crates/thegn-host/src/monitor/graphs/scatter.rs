use super::{GraphOut, Paint, Resolved, table};
use thegn_core::theme::{Palette, RampId};
use thegn_core::viz_raster;

pub(crate) fn paint_scatter(
    out: &mut GraphOut,
    points: &[(f32, f32)],
    w: usize,
    h: usize,
    ramp: RampId,
    palette: &Palette,
) {
    out.prepare(w, h);
    viz_raster::scatter(points, table(), &mut out.cells);
    let paint = Paint::Ramp {
        id: ramp,
        warn: 0.7,
        crit: 0.9,
    };
    let depth = crate::caps::color_depth();
    // Resolving a ramp blends eight contrast-stepped colour strings, so keep the
    // resolution until the palette, ramp or colour depth changes.
    SCATTER_RESOLVED.with(|cached| {
        let mut cached = cached.borrow_mut();
        let fresh = cached
            .as_ref()
            .is_some_and(|(p, r, d, _)| *r == ramp && *d == depth && p == palette);
        if !fresh {
            *cached = Some((
                palette.clone(),
                ramp,
                depth,
                Resolved::new(palette, paint, depth),
            ));
        }
        if let Some((_, _, _, resolved)) = cached.as_ref() {
            out.emit(resolved);
        }
    });
}

thread_local! {
    static SCATTER_RESOLVED: std::cell::RefCell<
        Option<(Palette, RampId, thegn_core::termcaps::ColorDepth, Resolved)>,
    > = const { std::cell::RefCell::new(None) };
}
