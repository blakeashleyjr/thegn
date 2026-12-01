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
    let resolved = Resolved::new(palette, paint, crate::caps::color_depth());
    out.emit(&resolved);
}
