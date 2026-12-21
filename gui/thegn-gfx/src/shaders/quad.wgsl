// Free quads: rounded-rect SDF with fill and inset border, soft shadows and
// stroke patterns. One instance per quad; the four corners come from
// vertex_index (triangle strip). Colours are straight-alpha sRGB in,
// premultiplied linear out.

struct QuadIn {
    @location(0) rect: vec4<f32>,
    @location(1) fill: vec4<f32>,
    @location(2) border: vec4<f32>,
    @location(3) params: vec4<f32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) offset: vec2<f32>,
    @location(1) @interpolate(flat) size: vec2<f32>,
    @location(2) @interpolate(flat) fill: vec4<f32>,
    @location(3) @interpolate(flat) border: vec4<f32>,
    @location(4) @interpolate(flat) params: vec4<f32>,
    @location(5) px: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, q: QuadIn) -> VsOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let px = q.rect.xy + corner * q.rect.zw + list.translate;
    var out: VsOut;
    out.pos = to_clip(px);
    out.size = q.rect.zw;
    out.offset = corner * q.rect.zw;
    out.fill = linear(q.fill);
    out.border = linear(q.border);
    out.params = q.params;
    out.px = px;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let style = u32(in.params.w + 0.5);
    let hs = in.size * 0.5;
    let centered = in.offset - hs;
    if (style == 1u) {
        // Shadow: the quad was grown by 3 sigma around the caster.
        let sigma = max(in.params.z, 0.001);
        let inner = max(hs - vec2<f32>(3.0 * sigma), vec2<f32>(0.0));
        let r = min(in.params.y, min(inner.x, inner.y));
        let m = rounded_shadow(centered, inner, sigma, r);
        return finish(in.fill.rgb, in.fill.a * clamp(m, 0.0, 1.0), in.px);
    }
    if (style >= 2u) {
        let cover = stroke_pattern(style, in.offset, in.size, in.params.z);
        return finish(in.fill.rgb, in.fill.a * cover, in.px);
    }
    let bw = in.params.x;
    let r = min(in.params.y, min(hs.x, hs.y));
    let d = rounded_box(centered, hs, r);
    // Coverage of the outer edge (1px anti-aliasing, none for square rects).
    var cover = 1.0;
    if (r > 0.0) {
        cover = clamp(0.5 - d, 0.0, 1.0);
    }
    var color = in.fill;
    if (bw > 0.0) {
        let t = clamp(d + bw + 0.5, 0.0, 1.0);
        color = mix(in.fill, in.border, t);
    }
    return finish(color.rgb, color.a * cover, in.px);
}
