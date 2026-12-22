// Free atlas glyphs. Destination rects are integer-aligned and the same size
// as the bitmap, so texels are fetched exactly with textureLoad (no sampler,
// no filtering, no uniformity constraints).

@group(0) @binding(1) var mask_page: texture_2d<f32>;
@group(0) @binding(2) var color_page: texture_2d<f32>;

struct GlyphIn {
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) kind: vec4<u32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) texel: vec2<f32>,
    @location(1) @interpolate(flat) color: vec4<f32>,
    @location(2) @interpolate(flat) kind: u32,
    @location(3) @interpolate(flat) expo: f32,
    @location(4) px: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, g: GlyphIn) -> VsOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let px = g.rect.xy + corner * g.rect.zw + list.translate;
    var out: VsOut;
    out.pos = to_clip(px);
    out.texel = g.uv.xy + corner * g.uv.zw;
    out.color = linear(g.color);
    // kind.x: page (0 mask, 1 colour); kind.y bit 0: exact coverage (raw),
    // bit 1: text lighter than its ground.
    out.kind = g.kind.x | ((g.kind.y & 1u) << 1u);
    out.expo = coverage_exponent(out.color.rgb, (g.kind.y & 2u) != 0u);
    out.px = px;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let t = vec2<i32>(floor(in.texel));
    if ((in.kind & 1u) == 0u) {
        var cov = textureLoad(mask_page, t, 0).r;
        if ((in.kind & 2u) == 0u) {
            cov = curve_coverage(cov, in.expo);
        }
        return finish(in.color.rgb, cov * in.color.a, in.px);
    }
    // Colour glyphs (emoji): the page is Rgba8UnormSrgb, so rgb is linear.
    let c = textureLoad(color_page, t, 0);
    return finish(c.rgb, c.a * in.color.a, in.px);
}
