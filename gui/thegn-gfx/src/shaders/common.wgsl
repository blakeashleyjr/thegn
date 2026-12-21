// Shared prelude, prepended to every pipeline's shader (WGSL has no
// includes; `Renderer::new` concatenates this with the pipeline's own file).
//
// Colours arrive sRGB-encoded; blending happens in linear light on an sRGB
// target, premultiplied. The per-list uniform moves, fades, clips and (for
// grids) ring-rotates a list without touching its instances.

struct Globals {
    viewport: vec2<f32>,
    // Text contrast: 0 = pure linear-light coverage, 1 = coverage shaped like
    // sRGB-space blending (see `coverage_exponent`).
    contrast: f32,
    _pad: f32,
};
@group(0) @binding(0) var<uniform> globals: Globals;

struct ListUniform {
    translate: vec2<f32>,
    opacity: f32,
    clip_radius: f32,
    clip_rect: vec4<f32>,
    cell: vec2<f32>,
    rows: u32,
    row_offset: u32,
    // Distance from a grid cell's top to the text baseline (atlas glyph
    // bearings are relative to it).
    baseline: f32,
};
@group(1) @binding(0) var<uniform> list: ListUniform;

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

fn linear(c: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(srgb_to_linear(c.rgb), c.a);
}

fn to_clip(px: vec2<f32>) -> vec4<f32> {
    let ndc = px / globals.viewport * 2.0 - 1.0;
    return vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0);
}

fn rounded_box(p: vec2<f32>, half_size: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half_size + vec2<f32>(r, r);
    return length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// Coverage of the list's (optionally rounded) clip at screen pixel `px`.
fn clip_cover(px: vec2<f32>) -> f32 {
    let c = list.clip_rect;
    if (list.clip_radius <= 0.0 || c.z <= 0.0 || c.w <= 0.0) {
        return 1.0;
    }
    let hs = c.zw * 0.5;
    let r = min(list.clip_radius, min(hs.x, hs.y));
    let d = rounded_box(px - (c.xy + hs), hs, r);
    return clamp(0.5 - d, 0.0, 1.0);
}

// The final premultiplied output: list opacity and rounded clip applied.
fn finish(rgb: vec3<f32>, a: f32, px: vec2<f32>) -> vec4<f32> {
    let aa = a * list.opacity * clip_cover(px);
    return vec4<f32>(rgb * aa, aa);
}

// Exponent applied to glyph coverage, approximating sRGB-space blending.
// It is keyed on the text *against its background* (`light`: the text is
// lighter than what it sits on), not on the text's brightness alone: light
// text on a dark ground is thinned (exponent > 1, 1 + k at white), dark text
// on a light ground thickened (exponent < 1, 1 / (1 + k) at black). Mid-grey
// terminal text on a dark theme is therefore thinned, where a brightness-only
// pivot left it untouched.
fn coverage_exponent(lin_rgb: vec3<f32>, light: bool) -> f32 {
    let lum = dot(lin_rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    let k = 1.2 * globals.contrast;
    if (light) {
        return 1.0 + k * lum;
    }
    return 1.0 / (1.0 + k * (1.0 - lum));
}

fn curve_coverage(cov: f32, expo: f32) -> f32 {
    return select(pow(cov, expo), 0.0, cov <= 0.0);
}

// ---- stroke patterns (underline styles) -----------------------------------
// `pat`: 2 curly, 3 dotted, 4 dashed, 5 double. `local` is the pixel offset
// from the rect's top-left, `size` the rect size, `period` the cell width (a
// run starts on a cell boundary, so patterns are continuous across runs).

fn edge_cover(signed_px: f32) -> f32 {
    return clamp(signed_px + 0.5, 0.0, 1.0);
}

fn periodic_cover(ph: f32, duty: f32, period: f32) -> f32 {
    var s: f32;
    if (ph < duty) {
        s = min(ph, duty - ph);
    } else {
        s = -min(ph - duty, 1.0 - ph);
    }
    return edge_cover(s * period);
}

fn stroke_pattern(pat: u32, local: vec2<f32>, size: vec2<f32>, period: f32) -> f32 {
    let t = max(1.0, select(size.y / 3.0, size.y, pat == 3u));
    if (pat == 2u) {
        let amp = max(0.0, (size.y - t) * 0.5);
        let yc = size.y * 0.5 + amp * sin(6.2831853 * local.x / max(period, 1.0));
        return edge_cover(t * 0.5 - abs(local.y - yc));
    }
    if (pat == 3u) {
        let n = max(1.0, round(period / (2.0 * t)));
        let p = period / n;
        return periodic_cover(fract(local.x / p), 0.5, p);
    }
    if (pat == 4u) {
        let p = max(period * 0.5, 2.0);
        return periodic_cover(fract(local.x / p), 0.6, p);
    }
    // double
    let b0 = edge_cover(min(local.y, t - local.y));
    let b1 = edge_cover(min(local.y - 2.0 * t, 3.0 * t - local.y));
    return max(b0, b1);
}

// ---- analytic Gaussian shadow of a rounded rect ---------------------------
// After Evan Wallace's "Fast rounded rectangle shadows": the blur is separable
// in x (closed form via erf) and integrated numerically over y with 4 samples.

fn erf2(x: vec2<f32>) -> vec2<f32> {
    let s = sign(x);
    let a = abs(x);
    var y = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    y = y * y;
    return s - s / (y * y);
}

fn gaussian(x: f32, sigma: f32) -> f32 {
    return exp(-(x * x) / (2.0 * sigma * sigma)) / (2.50662827463 * sigma);
}

fn shadow_x(x: f32, y: f32, sigma: f32, corner: f32, hs: vec2<f32>) -> f32 {
    let delta = min(hs.y - corner - abs(y), 0.0);
    let curved = hs.x - corner + sqrt(max(0.0, corner * corner - delta * delta));
    let integral = 0.5 + 0.5 * erf2((x + vec2<f32>(-curved, curved)) * (0.70710678 / sigma));
    return integral.y - integral.x;
}

fn rounded_shadow(p: vec2<f32>, hs: vec2<f32>, sigma: f32, corner: f32) -> f32 {
    let low = p.y - hs.y;
    let high = p.y + hs.y;
    let y0 = clamp(-3.0 * sigma, low, high);
    let y1 = clamp(3.0 * sigma, low, high);
    let dy = (y1 - y0) / 4.0;
    var y = y0 + dy * 0.5;
    var value = 0.0;
    for (var i = 0; i < 4; i = i + 1) {
        value = value + shadow_x(p.x, p.y - y, sigma, corner, hs) * gaussian(y, sigma) * dy;
        y = y + dy;
    }
    return value;
}
