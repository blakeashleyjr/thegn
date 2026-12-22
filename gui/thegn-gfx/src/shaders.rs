//! The WGSL sources, assembled. WGSL has no `#include`, so every pipeline's
//! module is `common.wgsl` followed by its own file; keeping the assembly
//! here lets a test validate exactly what the renderer compiles, with no GPU.

/// Shared prelude (uniforms, colour conversion, clip, patterns, shadow).
pub const COMMON: &str = include_str!("shaders/common.wgsl");
/// Free quads: rounded rects, borders, shadows, stroke patterns.
pub const QUAD: &str = include_str!("shaders/quad.wgsl");
/// Free atlas glyphs.
pub const GLYPH: &str = include_str!("shaders/glyph.wgsl");
/// Grid-cell quads (16-byte instances).
pub const CELL_QUAD: &str = include_str!("shaders/cell_quad.wgsl");
/// Grid-cell glyphs (16-byte instances).
pub const CELL_GLYPH: &str = include_str!("shaders/cell_glyph.wgsl");

/// Every `(name, full module source)` the renderer compiles.
pub fn all() -> [(&'static str, String); 4] {
    let join = |body: &str| format!("{COMMON}\n{body}");
    [
        ("quad", join(QUAD)),
        ("glyph", join(GLYPH)),
        ("cell_quad", join(CELL_QUAD)),
        ("cell_glyph", join(CELL_GLYPH)),
    ]
}
