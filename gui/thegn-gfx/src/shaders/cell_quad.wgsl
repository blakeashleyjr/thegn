// Grid-cell quads, 16 bytes per instance, decoded here (see `CellQuad` in
// scene.rs). Position is pane-local: `cell * (col, screen_row) + (dx, dy)`,
// then the list translate. The screen row comes from the physical row slot
// and the list's ring offset, so a scroll rewrites a uniform, not rows.

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) offset: vec2<f32>,
    @location(1) @interpolate(flat) size: vec2<f32>,
    @location(2) @interpolate(flat) color: vec4<f32>,
    @location(3) @interpolate(flat) style: u32,
    @location(4) @interpolate(flat) param: f32,
    @location(5) px: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, @location(0) d: vec4<u32>) -> VsOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let col = d.x & 0xFFFFu;
    let slot = d.x >> 16u;
    let rows = max(list.rows, 1u);
    let row = (slot + rows - list.row_offset) % rows;
    let span = d.y & 0xFFFFu;
    let w = d.z & 0xFFu;
    let h = (d.z >> 8u) & 0xFFu;
    var size = vec2<f32>(f32(span) * list.cell.x, list.cell.y);
    if (w != 0u) {
        size.x = f32(w);
    }
    if (h != 0u) {
        size.y = f32(h);
    }
    let origin = vec2<f32>(f32(col), f32(row)) * list.cell
        + vec2<f32>(f32((d.y >> 16u) & 0xFFu), f32(d.y >> 24u));
    let px = origin + corner * size + list.translate;
    var out: VsOut;
    out.pos = to_clip(px);
    out.offset = corner * size;
    out.size = size;
    out.color = linear(unpack4x8unorm(d.w));
    out.style = (d.z >> 16u) & 0xFFu;
    out.param = f32(d.z >> 24u);
    out.px = px;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var cover = 1.0;
    if (in.style == 5u) {
        // Inset border (hollow cursor): the distance to the nearest edge.
        let e = min(min(in.offset.x, in.offset.y), min(in.size.x - in.offset.x, in.size.y - in.offset.y));
        cover = select(0.0, 1.0, e <= in.param);
    } else if (in.style != 0u) {
        // Cell styles 1..4 are stroke patterns 2..5.
        cover = stroke_pattern(in.style + 1u, in.offset, in.size, list.cell.x);
    }
    return finish(in.color.rgb, in.color.a * cover, in.px);
}
