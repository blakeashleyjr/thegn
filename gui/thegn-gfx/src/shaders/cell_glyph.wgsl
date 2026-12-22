// Grid-cell glyphs, 16 bytes per instance (see `CellGlyph` in scene.rs). Same
// pane-local, ring-addressed placement as cell_quad.wgsl. The tint's alpha
// byte carries flags: bit 0 colour page, bit 1 exact coverage (also: the y
// bearing is from the cell top instead of the baseline), bit 2 light-on-dark.

@group(0) @binding(1) var mask_page: texture_2d<f32>;
@group(0) @binding(2) var color_page: texture_2d<f32>;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) texel: vec2<f32>,
    @location(1) @interpolate(flat) color: vec4<f32>,
    @location(2) @interpolate(flat) flags: u32,
    @location(3) @interpolate(flat) expo: f32,
    @location(4) px: vec2<f32>,
};

fn signed_byte(v: u32) -> f32 {
    let s = i32(v & 0xFFu);
    return f32(select(s, s - 256, s >= 128));
}

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, @location(0) d: vec4<u32>) -> VsOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let col = d.x & 0xFFFFu;
    let slot = d.x >> 16u;
    let rows = max(list.rows, 1u);
    let row = (slot + rows - list.row_offset) % rows;
    let size = vec2<f32>(f32((d.y >> 16u) & 0xFFu), f32(d.y >> 24u));
    let flags = d.w >> 24u;
    // Bearings are from the baseline, except exact (procedural) masks, which
    // are whole cells and sit at the cell top.
    let anchor = select(list.baseline, 0.0, (flags & 2u) != 0u);
    let origin = vec2<f32>(f32(col), f32(row)) * list.cell
        + vec2<f32>(signed_byte(d.y), anchor + signed_byte(d.y >> 8u));
    let px = origin + corner * size + list.translate;
    var out: VsOut;
    out.pos = to_clip(px);
    out.texel = vec2<f32>(f32(d.z & 0xFFFFu), f32(d.z >> 16u)) + corner * size;
    out.color = linear(vec4<f32>(unpack4x8unorm(d.w).rgb, 1.0));
    out.flags = flags;
    out.expo = coverage_exponent(out.color.rgb, (flags & 4u) != 0u);
    out.px = px;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let t = vec2<i32>(floor(in.texel));
    if ((in.flags & 1u) == 0u) {
        var cov = textureLoad(mask_page, t, 0).r;
        if ((in.flags & 2u) == 0u) {
            cov = curve_coverage(cov, in.expo);
        }
        return finish(in.color.rgb, cov, in.px);
    }
    let c = textureLoad(color_page, t, 0);
    return finish(c.rgb, c.a, in.px);
}
