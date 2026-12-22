//! A software renderer for [`Scene`]s: no wgpu, no GPU, no Vulkan loader.
//! Enabled by the `cpu` cargo feature.
//!
//! It exists for golden-image tests and README screenshots on machines that
//! have no adapter (a CI box, a headless server). It draws the same display
//! lists the GPU renderer does — free and cell quads (rounded rects, borders,
//! shadows, stroke patterns), free and cell glyphs from the atlas, list
//! translate / opacity / rounded clip / grid ring — and returns a
//! [`CpuFrame`] that encodes to PNG.
//!
//! # Fidelity
//!
//! Each fragment function is a line-for-line port of the WGSL in
//! `shaders/*.wgsl`, and the framebuffer is **8-bit sRGB blended in linear
//! light per draw**, like the GPU's sRGB target (decode, blend, encode,
//! round — so banding and rounding behave the same). Pixel coverage follows
//! the rasteriser's rule (a pixel is drawn when its centre is inside the
//! rect). What is **not** guaranteed: bit-exact equality with any GPU.
//! Hardware sRGB conversion uses its own curve approximation, `pow`/`exp`/
//! `sin` differ in the last ulp, and fragment interpolation is exact here.
//! Expect agreement within a few levels of 255 per channel on edges and
//! within 1–2 elsewhere; it has **not** been compared against a GPU in the
//! sandbox it was written in (no adapter was available), so treat it as a
//! faithful model of the shaders, not a proof of the GPU output.

use std::io::Cursor;
use std::sync::OnceLock;

use crate::atlas::{AtlasPage, GlyphAtlas};
use crate::renderer::{DEFAULT_TEXT_CONTRAST, scissor};
use crate::scene::{CellLayer, Channel, DisplayList, ListUniform, Rgba, Scene};

/// A rendered frame: tightly packed RGBA8, sRGB-encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

impl CpuFrame {
    /// The pixel at `(x, y)`.
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }

    /// Encode as a PNG (8-bit RGBA, deterministic).
    pub fn to_png(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, self.width, self.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::High);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(&self.rgba).map_err(|e| e.to_string())?;
        w.finish().map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// Decode a PNG (RGB or RGBA, 8-bit).
    pub fn from_png(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = png::Decoder::new(Cursor::new(bytes))
            .read_info()
            .map_err(|e| e.to_string())?;
        let size = reader.output_buffer_size().ok_or("png too large")?;
        let mut buf = vec![0; size];
        let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
        buf.truncate(info.buffer_size());
        if info.bit_depth != png::BitDepth::Eight {
            return Err(format!("unsupported bit depth {:?}", info.bit_depth));
        }
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf
                .chunks_exact(3)
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect(),
            other => return Err(format!("unsupported colour type {other:?}")),
        };
        Ok(Self {
            width: info.width,
            height: info.height,
            rgba,
        })
    }

    /// Visualize per-pixel differences in matching frames, amplified eightfold.
    /// The result is opaque so that differences in alpha remain visible.
    pub fn difference_image(&self, other: &Self) -> Option<Self> {
        if (self.width, self.height) != (other.width, other.height) {
            return None;
        }
        let rgba = self
            .rgba
            .chunks_exact(4)
            .zip(other.rgba.chunks_exact(4))
            .flat_map(|(left, right)| {
                let alpha = left[3].abs_diff(right[3]);
                let channel = |index: usize| {
                    left[index]
                        .abs_diff(right[index])
                        .max(alpha)
                        .saturating_mul(8)
                };
                [channel(0), channel(1), channel(2), 255]
            })
            .collect();
        Some(Self {
            width: self.width,
            height: self.height,
            rgba,
        })
    }

    /// The largest per-channel difference against `other`, and how many
    /// pixels differ by more than `tolerance` in any channel. `None` when the
    /// sizes differ.
    pub fn diff(&self, other: &Self, tolerance: u8) -> Option<(u8, usize)> {
        if (self.width, self.height) != (other.width, other.height) {
            return None;
        }
        let mut max = 0;
        let mut over = 0;
        for (a, b) in self.rgba.chunks_exact(4).zip(other.rgba.chunks_exact(4)) {
            let d = a
                .iter()
                .zip(b)
                .map(|(x, y)| x.abs_diff(*y))
                .max()
                .unwrap_or(0);
            max = max.max(d);
            over += usize::from(d > tolerance);
        }
        Some((max, over))
    }
}

// ---- colour ----------------------------------------------------------------

fn decode_table() -> &'static [f32; 256] {
    static T: OnceLock<[f32; 256]> = OnceLock::new();
    T.get_or_init(|| std::array::from_fn(|i| srgb_to_linear(i as f32 / 255.0)))
}

/// sRGB-encoded `0..=1` to linear.
pub fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Linear `0..=1` to sRGB-encoded.
pub fn linear_to_srgb(l: f32) -> f32 {
    let l = l.clamp(0.0, 1.0);
    if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    }
}

fn encode8(l: f32) -> u8 {
    (linear_to_srgb(l) * 255.0 + 0.5) as u8
}

fn lin3(c: Rgba) -> [f32; 3] {
    [
        srgb_to_linear(c.0[0]),
        srgb_to_linear(c.0[1]),
        srgb_to_linear(c.0[2]),
    ]
}

// ---- shader ports ------------------------------------------------------------

/// `rounded_box` in common.wgsl.
pub fn rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let (qx, qy) = (px.abs() - hx + r, py.abs() - hy + r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// `coverage_exponent` in common.wgsl: `light` is "the text is lighter than
/// its background".
pub fn coverage_exponent(lin: [f32; 3], contrast: f32, light: bool) -> f32 {
    let lum = 0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2];
    let k = 1.2 * contrast;
    if light {
        1.0 + k * lum
    } else {
        1.0 / (1.0 + k * (1.0 - lum))
    }
}

/// `curve_coverage` in common.wgsl.
pub fn curve_coverage(cov: f32, expo: f32) -> f32 {
    if cov <= 0.0 { 0.0 } else { cov.powf(expo) }
}

fn edge_cover(signed_px: f32) -> f32 {
    (signed_px + 0.5).clamp(0.0, 1.0)
}

fn periodic_cover(ph: f32, duty: f32, period: f32) -> f32 {
    let s = if ph < duty {
        ph.min(duty - ph)
    } else {
        -(ph - duty).min(1.0 - ph)
    };
    edge_cover(s * period)
}

/// `stroke_pattern` in common.wgsl: 2 curly, 3 dotted, 4 dashed, 5 double.
pub fn stroke_pattern(pat: u32, lx: f32, ly: f32, sy: f32, period: f32) -> f32 {
    let t = (if pat == 3 { sy } else { sy / 3.0 }).max(1.0);
    match pat {
        2 => {
            let amp = ((sy - t) * 0.5).max(0.0);
            let yc = sy * 0.5 + amp * (std::f32::consts::TAU * lx / period.max(1.0)).sin();
            edge_cover(t * 0.5 - (ly - yc).abs())
        }
        3 => {
            let n = (period / (2.0 * t)).round().max(1.0);
            let p = period / n;
            periodic_cover((lx / p).fract(), 0.5, p)
        }
        4 => {
            let p = (period * 0.5).max(2.0);
            periodic_cover((lx / p).fract(), 0.6, p)
        }
        _ => {
            let b0 = edge_cover(ly.min(t - ly));
            let b1 = edge_cover((ly - 2.0 * t).min(3.0 * t - ly));
            b0.max(b1)
        }
    }
}

/// `erf2` in common.wgsl (one lane).
pub fn erf_approx(x: f32) -> f32 {
    let (s, a) = (x.signum(), x.abs());
    let mut y = 1.0 + (0.278_393 + (0.230_389 + 0.078_108 * (a * a)) * a) * a;
    y *= y;
    s - s / (y * y)
}

fn gaussian(x: f32, sigma: f32) -> f32 {
    (-(x * x) / (2.0 * sigma * sigma)).exp() / (2.506_628_3 * sigma)
}

fn shadow_x(x: f32, y: f32, sigma: f32, corner: f32, hx: f32, hy: f32) -> f32 {
    let delta = (hy - corner - y.abs()).min(0.0);
    let curved = hx - corner + (corner * corner - delta * delta).max(0.0).sqrt();
    let k = std::f32::consts::FRAC_1_SQRT_2 / sigma;
    let hi = 0.5 + 0.5 * erf_approx((x + curved) * k);
    let lo = 0.5 + 0.5 * erf_approx((x - curved) * k);
    hi - lo
}

/// `rounded_shadow` in common.wgsl: the Gaussian-blurred rounded rect (half
/// size `hx, hy`, corner radius `corner`) sampled at `(px, py)` from its centre.
pub fn rounded_shadow(px: f32, py: f32, hx: f32, hy: f32, sigma: f32, corner: f32) -> f32 {
    let (low, high) = (py - hy, py + hy);
    let y0 = (-3.0 * sigma).clamp(low, high);
    let y1 = (3.0 * sigma).clamp(low, high);
    let dy = (y1 - y0) / 4.0;
    let mut y = y0 + dy * 0.5;
    let mut value = 0.0;
    for _ in 0..4 {
        value += shadow_x(px, py - y, sigma, corner, hx, hy) * gaussian(y, sigma) * dy;
        y += dy;
    }
    value
}

// ---- the renderer ----------------------------------------------------------------

/// Draws scenes in software.
#[derive(Clone, Copy, Debug)]
pub struct CpuRenderer {
    contrast: f32,
}

impl Default for CpuRenderer {
    fn default() -> Self {
        Self {
            contrast: DEFAULT_TEXT_CONTRAST,
        }
    }
}

struct Fb {
    w: u32,
    h: u32,
    px: Vec<[u8; 4]>,
}

/// A fragment's premultiplied linear colour and alpha.
type Frag = ([f32; 3], f32);

impl Fb {
    fn blend(&mut self, x: u32, y: u32, (rgb, a): Frag) {
        let d = &mut self.px[(y * self.w + x) as usize];
        let t = decode_table();
        let inv = 1.0 - a;
        // `rgb` is already premultiplied; the target stores premultiplied values.
        for (dst, src) in d.iter_mut().zip(rgb) {
            *dst = encode8(src + t[*dst as usize] * inv);
        }
        d[3] = ((a + f32::from(d[3]) / 255.0 * inv) * 255.0 + 0.5) as u8;
    }
}

/// How a glyph's coverage is shaped: exact (no curve) or by the contrast curve
/// for light-on-dark / dark-on-light text.
#[derive(Clone, Copy)]
struct Curve {
    raw: bool,
    light: bool,
}

/// Per-list state the fragment functions need.
struct ListCtx<'a> {
    u: &'a ListUniform,
    contrast: f32,
}

impl ListCtx<'_> {
    fn clip_cover(&self, x: f32, y: f32) -> f32 {
        let c = self.u.clip_rect;
        if self.u.clip_radius <= 0.0 || c[2] <= 0.0 || c[3] <= 0.0 {
            return 1.0;
        }
        let (hx, hy) = (c[2] * 0.5, c[3] * 0.5);
        let r = self.u.clip_radius.min(hx.min(hy));
        (0.5 - rounded_box(x - (c[0] + hx), y - (c[1] + hy), hx, hy, r)).clamp(0.0, 1.0)
    }

    /// `finish` in common.wgsl.
    fn finish(&self, rgb: [f32; 3], a: f32, x: f32, y: f32) -> Frag {
        let aa = a * self.u.opacity * self.clip_cover(x, y);
        ([rgb[0] * aa, rgb[1] * aa, rgb[2] * aa], aa)
    }
}

/// Visit every pixel whose centre lies in `[x, x+w) × [y, y+h)` inside the
/// scissor, calling `f(centre_x, centre_y)`.
fn for_pixels(
    fb: &mut Fb,
    sc: (u32, u32, u32, u32),
    (x, y, w, h): (f32, f32, f32, f32),
    mut f: impl FnMut(f32, f32) -> Option<Frag>,
) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let (sx, sy, sw, sh) = sc;
    let x0 = ((x - 0.5).ceil().max(sx as f32)) as u32;
    let x1 = ((x + w - 0.5).ceil().min((sx + sw) as f32)).max(0.0) as u32;
    let y0 = ((y - 0.5).ceil().max(sy as f32)) as u32;
    let y1 = ((y + h - 0.5).ceil().min((sy + sh) as f32)).max(0.0) as u32;
    for py in y0..y1.min(fb.h) {
        for px in x0..x1.min(fb.w) {
            if let Some(frag) = f(px as f32 + 0.5, py as f32 + 0.5) {
                fb.blend(px, py, frag);
            }
        }
    }
}

impl CpuRenderer {
    /// A renderer with the default text contrast.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the glyph contrast (see [`crate::Renderer::set_text_contrast`]).
    pub fn set_text_contrast(&mut self, contrast: f32) {
        self.contrast = contrast.clamp(0.0, 2.0);
    }

    /// Render `scene` at `size`, over `clear` (sRGB-encoded).
    pub fn render(
        &self,
        scene: &Scene,
        atlas: &GlyphAtlas,
        clear: Rgba,
        (w, h): (u32, u32),
    ) -> CpuFrame {
        let [r, g, b, a] = clear.0;
        let (lr, lg, lb) = (
            srgb_to_linear(r) * a,
            srgb_to_linear(g) * a,
            srgb_to_linear(b) * a,
        );
        let px = [
            encode8(lr),
            encode8(lg),
            encode8(lb),
            (a * 255.0 + 0.5) as u8,
        ];
        let mut fb = Fb {
            w,
            h,
            px: vec![px; (w * h) as usize],
        };
        for id in scene.draw_order() {
            let Some(list) = scene.list(id) else { continue };
            if list.opacity <= 0.0 {
                continue;
            }
            let Some(sc) = scissor(list.clip, (w, h)) else {
                continue;
            };
            let u = list.uniform();
            let ctx = ListCtx {
                u: &u,
                contrast: self.contrast,
            };
            for ch in Channel::ALL {
                match ch {
                    Channel::Quads => self.free_quads(&mut fb, sc, list, &ctx),
                    Channel::Glyphs => self.free_glyphs(&mut fb, sc, list, &ctx, atlas),
                    Channel::CellBack => self.cell_quads(&mut fb, sc, list, &ctx, CellLayer::Back),
                    Channel::CellSel => self.cell_quads(&mut fb, sc, list, &ctx, CellLayer::Sel),
                    Channel::CellFront => {
                        self.cell_quads(&mut fb, sc, list, &ctx, CellLayer::Front)
                    }
                    Channel::CellGlyphs => self.cell_glyphs(&mut fb, sc, list, &ctx, atlas),
                }
            }
        }
        CpuFrame {
            width: w,
            height: h,
            rgba: fb.px.into_iter().flatten().collect(),
        }
    }

    fn free_quads(
        &self,
        fb: &mut Fb,
        sc: (u32, u32, u32, u32),
        list: &DisplayList,
        ctx: &ListCtx<'_>,
    ) {
        let t = ctx.u.translate;
        for q in list.quads().iter().filter(|q| !q.is_empty()) {
            let (x, y, w, h) = (q.rect[0] + t[0], q.rect[1] + t[1], q.rect[2], q.rect[3]);
            let fill = (lin3(q.fill), q.fill.0[3]);
            let border = (lin3(q.border), q.border.0[3]);
            let [bw, radius, extra, style] = q.params;
            let style = (style + 0.5) as u32;
            let (hx, hy) = (w * 0.5, h * 0.5);
            for_pixels(fb, sc, (x, y, w, h), |cx, cy| {
                let (ox, oy) = (cx - x, cy - y);
                let (ex, ey) = (ox - hx, oy - hy);
                if style == 1 {
                    let sigma = extra.max(0.001);
                    let (ix, iy) = ((hx - 3.0 * sigma).max(0.0), (hy - 3.0 * sigma).max(0.0));
                    let r = radius.min(ix.min(iy));
                    let m = rounded_shadow(ex, ey, ix, iy, sigma, r).clamp(0.0, 1.0);
                    return Some(ctx.finish(fill.0, fill.1 * m, cx, cy));
                }
                if style >= 2 {
                    let cover = stroke_pattern(style, ox, oy, h, extra);
                    return Some(ctx.finish(fill.0, fill.1 * cover, cx, cy));
                }
                let r = radius.min(hx.min(hy));
                let d = rounded_box(ex, ey, hx, hy, r);
                let cover = if r > 0.0 {
                    (0.5 - d).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let (mut rgb, mut a) = fill;
                if bw > 0.0 {
                    let k = (d + bw + 0.5).clamp(0.0, 1.0);
                    for (c, b) in rgb.iter_mut().zip(border.0) {
                        *c += (b - *c) * k;
                    }
                    a += (border.1 - a) * k;
                }
                Some(ctx.finish(rgb, a * cover, cx, cy))
            });
        }
    }

    fn cell_quads(
        &self,
        fb: &mut Fb,
        sc: (u32, u32, u32, u32),
        list: &DisplayList,
        ctx: &ListCtx<'_>,
        layer: CellLayer,
    ) {
        let u = ctx.u;
        let rows = u.rows.max(1);
        for q in list.cell_quads(layer).iter().filter(|q| !q.is_empty()) {
            let row = (u32::from(q.slot()) + rows - u.row_offset) % rows;
            let mut size = [f32::from(q.span()) * u.cell[0], u.cell[1]];
            if q.w() != 0 {
                size[0] = f32::from(q.w());
            }
            if q.h() != 0 {
                size[1] = f32::from(q.h());
            }
            let x = f32::from(q.col()) * u.cell[0] + f32::from(q.dx()) + u.translate[0];
            let y = row as f32 * u.cell[1] + f32::from(q.dy()) + u.translate[1];
            let color = crate::scene::Rgba::unpack(q.color);
            let (rgb, alpha) = (lin3(color), color.0[3]);
            let (style, param) = (u32::from(q.style()), f32::from(q.param()));
            for_pixels(fb, sc, (x, y, size[0], size[1]), |cx, cy| {
                let (ox, oy) = (cx - x, cy - y);
                let cover = if style == 5 {
                    let e = ox.min(oy).min((size[0] - ox).min(size[1] - oy));
                    f32::from(e <= param)
                } else if style != 0 {
                    stroke_pattern(style + 1, ox, oy, size[1], u.cell[0])
                } else {
                    1.0
                };
                Some(ctx.finish(rgb, alpha * cover, cx, cy))
            });
        }
    }

    fn free_glyphs(
        &self,
        fb: &mut Fb,
        sc: (u32, u32, u32, u32),
        list: &DisplayList,
        ctx: &ListCtx<'_>,
        atlas: &GlyphAtlas,
    ) {
        let t = ctx.u.translate;
        for g in list.glyphs().iter().filter(|g| !g.is_empty()) {
            let (x, y, w, h) = (g.rect[0] + t[0], g.rect[1] + t[1], g.rect[2], g.rect[3]);
            let page = if g.kind[0] == crate::scene::GLYPH_KIND_COLOR {
                AtlasPage::Color
            } else {
                AtlasPage::Mask
            };
            let raw = g.kind[1] & crate::scene::GLYPH_FLAG_RAW != 0;
            let light = g.kind[1] & crate::scene::GLYPH_FLAG_LIGHT != 0;
            let tint = (lin3(g.color), g.color.0[3]);
            self.blit(
                fb,
                sc,
                ctx,
                atlas,
                page,
                Curve { raw, light },
                (x, y, w, h),
                (g.uv[0], g.uv[1], g.uv[2], g.uv[3]),
                tint,
            );
        }
    }

    fn cell_glyphs(
        &self,
        fb: &mut Fb,
        sc: (u32, u32, u32, u32),
        list: &DisplayList,
        ctx: &ListCtx<'_>,
        atlas: &GlyphAtlas,
    ) {
        let u = ctx.u;
        let rows = u.rows.max(1);
        for g in list.cell_glyphs().iter().filter(|g| !g.is_empty()) {
            let row = (u32::from(g.slot()) + rows - u.row_offset) % rows;
            let x = f32::from(g.col()) * u.cell[0] + f32::from(g.dx()) + u.translate[0];
            let raw = g.flags() & crate::scene::CELL_GLYPH_RAW != 0;
            // Bearings are from the baseline, except exact masks (cell top).
            let anchor = if raw { 0.0 } else { u.baseline };
            let y = row as f32 * u.cell[1] + anchor + f32::from(g.dy()) + u.translate[1];
            let (w, h) = (f32::from(g.w()), f32::from(g.h()));
            let (ux, uy) = g.uv();
            let page = if g.flags() & crate::scene::CELL_GLYPH_COLOR != 0 {
                AtlasPage::Color
            } else {
                AtlasPage::Mask
            };
            let light = g.flags() & crate::scene::CELL_GLYPH_LIGHT != 0;
            let tint = (lin3(g.color()), 1.0);
            self.blit(
                fb,
                sc,
                ctx,
                atlas,
                page,
                Curve { raw, light },
                (x, y, w, h),
                (f32::from(ux), f32::from(uy), w, h),
                tint,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn blit(
        &self,
        fb: &mut Fb,
        sc: (u32, u32, u32, u32),
        ctx: &ListCtx<'_>,
        atlas: &GlyphAtlas,
        page: AtlasPage,
        curve: Curve,
        (x, y, w, h): (f32, f32, f32, f32),
        (ux, uy, uw, uh): (f32, f32, f32, f32),
        (tint, tint_a): ([f32; 3], f32),
    ) {
        let (bytes, stride) = atlas.page_bytes(page);
        if bytes.is_empty() {
            return;
        }
        let bpp = atlas.bytes_per_texel(page) as usize;
        let size = atlas.page_size(page) as f32;
        let expo = coverage_exponent(tint, ctx.contrast, curve.light);
        let table = decode_table();
        for_pixels(fb, sc, (x, y, w, h), |cx, cy| {
            let (tx, ty) = (
                (ux + (cx - x) / w * uw).floor(),
                (uy + (cy - y) / h * uh).floor(),
            );
            if tx < 0.0 || ty < 0.0 || tx >= size || ty >= size {
                return None;
            }
            let at = ty as usize * stride as usize + tx as usize * bpp;
            if page == AtlasPage::Mask {
                let mut cov = f32::from(bytes[at]) / 255.0;
                if !curve.raw {
                    cov = curve_coverage(cov, expo);
                }
                Some(ctx.finish(tint, cov * tint_a, cx, cy))
            } else {
                // The colour page is Rgba8UnormSrgb: rgb decodes to linear, alpha is linear.
                let px = &bytes[at..at + 4];
                let rgb = [
                    table[px[0] as usize],
                    table[px[1] as usize],
                    table[px[2] as usize],
                ];
                Some(ctx.finish(rgb, f32::from(px[3]) / 255.0 * tint_a, cx, cy))
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{ListId, QuadInstance, Rect};

    fn render(scene: &Scene, size: (u32, u32)) -> CpuFrame {
        CpuRenderer::new().render(scene, &GlyphAtlas::new(64), Rgba::rgb8(0, 0, 0), size)
    }

    #[test]
    fn erf_approximation_matches_known_values() {
        for (x, want) in [
            (0.0, 0.0),
            (0.5, 0.5205),
            (1.0, 0.8427),
            (2.0, 0.9953),
            (-1.0, -0.8427),
        ] {
            assert!(
                (erf_approx(x) - want).abs() < 2e-3,
                "erf({x}) = {} want {want}",
                erf_approx(x)
            );
        }
    }

    #[test]
    fn shadow_is_one_inside_half_at_the_edge_and_gone_beyond_three_sigma() {
        let (hx, hy, sigma) = (60.0, 40.0, 6.0);
        let at = |x, y| rounded_shadow(x, y, hx, hy, sigma, 0.0);
        assert!((at(0.0, 0.0) - 1.0).abs() < 0.01, "centre {}", at(0.0, 0.0));
        assert!((at(hx, 0.0) - 0.5).abs() < 0.02, "edge {}", at(hx, 0.0));
        assert!(
            at(hx + 3.0 * sigma, 0.0) < 0.01,
            "3 sigma out {}",
            at(hx + 3.0 * sigma, 0.0)
        );
        // Monotonic falloff.
        let v: Vec<f32> = (0..20)
            .map(|i| at(hx - 10.0 + i as f32 * 2.0, 0.0))
            .collect();
        assert!(v.windows(2).all(|w| w[0] >= w[1] - 1e-4), "{v:?}");
        // A rounded corner is lighter than a square one at the corner point.
        let sq = rounded_shadow(hx, hy, hx, hy, sigma, 0.0);
        let rd = rounded_shadow(hx, hy, hx, hy, sigma, 16.0);
        assert!(rd < sq, "{rd} !< {sq}");
    }

    #[test]
    fn contrast_curve_thins_light_text_and_thickens_dark_at_full_contrast() {
        let white = coverage_exponent([1.0; 3], 1.0, true);
        let black = coverage_exponent([0.0; 3], 1.0, false);
        assert!(white > 1.0 && black < 1.0);
        assert_eq!(
            coverage_exponent([0.5; 3], 0.0, true),
            1.0,
            "contrast 0 is pure linear coverage"
        );
        assert_eq!(coverage_exponent([0.5; 3], 0.0, false), 1.0);
        assert!(curve_coverage(0.5, white) < 0.5 && curve_coverage(0.5, black) > 0.5);
        assert_eq!(
            (curve_coverage(0.0, white), curve_coverage(1.0, white)),
            (0.0, 1.0)
        );
    }

    /// The curve is keyed on the text against its ground, not its brightness
    /// alone: typical dark-theme grey (`#abb2bf`, linear L about 0.43) used to
    /// be *thickened* (0.95) by a brightness-only pivot; light-on-dark now
    /// thins at every brightness, and dark-on-light thickens at every one.
    #[test]
    fn the_curve_follows_light_on_dark_not_brightness_alone() {
        let lin = |c: u8| crate::cpu::srgb_to_linear(f32::from(c) / 255.0);
        let grey = [lin(0xab), lin(0xb2), lin(0xbf)];
        let before = |l: [f32; 3]| {
            let lum = 0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2];
            (1.0 + 0.6 * lum) / (1.0 + 0.6 * (1.0 - lum))
        };
        assert!(
            before(grey) < 1.0,
            "the old curve thickened dark-theme text ({})",
            before(grey)
        );
        assert!(
            coverage_exponent(grey, 0.5, true) > 1.2,
            "light-on-dark grey is thinned"
        );
        for l in [0.05f32, 0.2, 0.43, 0.6, 1.0] {
            assert!(
                coverage_exponent([l; 3], 0.5, true) >= 1.0,
                "light text never thickens"
            );
            assert!(
                coverage_exponent([l; 3], 0.5, false) <= 1.0,
                "dark text never thins"
            );
        }
        // Monotonic in the text's lightness within a polarity.
        assert!(coverage_exponent([0.9; 3], 0.5, true) > coverage_exponent([0.3; 3], 0.5, true));
        // Dark on light: the darker the text, the more it is thickened (the lower the exponent).
        assert!(coverage_exponent([0.1; 3], 0.5, false) < coverage_exponent([0.7; 3], 0.5, false));
    }

    #[test]
    fn solid_quads_land_on_the_pixels_whose_centres_they_cover() {
        let mut s = Scene::new();
        s.list_mut(ListId::Zone(0)).push_quad(QuadInstance::solid(
            Rect::new(2.0, 1.0, 3.0, 2.0),
            Rgba::rgb8(255, 0, 0),
        ));
        let f = render(&s, (8, 5));
        for y in 0..5 {
            for x in 0..8 {
                let inside = (2..5).contains(&x) && (1..3).contains(&y);
                assert_eq!(
                    f.pixel(x, y),
                    if inside {
                        [255, 0, 0, 255]
                    } else {
                        [0, 0, 0, 255]
                    },
                    "({x},{y})"
                );
            }
        }
    }

    #[test]
    fn blending_is_in_linear_light_like_the_gpu() {
        // 50% white over black, premultiplied linear: sRGB 188, not 128.
        let mut s = Scene::new();
        s.list_mut(ListId::Zone(0)).push_quad(QuadInstance::solid(
            Rect::new(0.0, 0.0, 2.0, 2.0),
            Rgba::rgba8(255, 255, 255, 128),
        ));
        let p = render(&s, (2, 2)).pixel(0, 0);
        assert!((i32::from(p[0]) - 188).abs() <= 2, "{p:?}");
    }

    #[test]
    fn list_translate_opacity_and_clip_apply() {
        let mut s = Scene::new();
        let l = s.list_mut(ListId::Zone(0));
        l.push_quad(QuadInstance::solid(
            Rect::new(0.0, 0.0, 4.0, 4.0),
            Rgba::rgb8(255, 255, 255),
        ));
        l.translate = [4.0, 2.0];
        l.clip = Some(Rect::new(0.0, 0.0, 6.0, 8.0));
        l.opacity = 1.0;
        let f = render(&s, (10, 8));
        assert_eq!(f.pixel(4, 2), [255, 255, 255, 255]);
        assert_eq!(f.pixel(5, 3), [255, 255, 255, 255]);
        assert_eq!(f.pixel(6, 3), [0, 0, 0, 255], "clipped at x=6");
        assert_eq!(f.pixel(3, 2), [0, 0, 0, 255], "moved right");
        s.list_mut(ListId::Zone(0)).opacity = 0.0;
        assert_eq!(
            render(&s, (10, 8)).pixel(4, 2),
            [0, 0, 0, 255],
            "an invisible list draws nothing"
        );
    }

    #[test]
    fn a_rounded_clip_cuts_the_corners_only() {
        let mut s = Scene::new();
        let l = s.list_mut(ListId::Zone(0));
        l.push_quad(QuadInstance::solid(
            Rect::new(0.0, 0.0, 40.0, 40.0),
            Rgba::rgb8(255, 255, 255),
        ));
        l.clip = Some(Rect::new(0.0, 0.0, 40.0, 40.0));
        l.clip_radius = 12.0;
        let f = render(&s, (40, 40));
        assert_eq!(f.pixel(0, 0), [0, 0, 0, 255], "the corner is cut");
        assert_eq!(f.pixel(20, 0), [255, 255, 255, 255]);
        assert_eq!(f.pixel(20, 20), [255, 255, 255, 255]);
        assert_eq!(f.pixel(39, 39), [0, 0, 0, 255]);
    }

    #[test]
    fn a_shadow_darkens_around_a_caster_and_fades_out() {
        let mut s = Scene::new();
        let l = s.list_mut(ListId::Zone(0));
        l.push_quad(QuadInstance::solid(
            Rect::new(0.0, 0.0, 120.0, 120.0),
            Rgba::rgb8(200, 200, 200),
        ));
        l.push_quad(QuadInstance::shadow(
            Rect::new(40.0, 40.0, 40.0, 40.0),
            [0.0, 0.0],
            6.0,
            4.0,
            Rgba::rgba8(0, 0, 0, 255),
        ));
        let f = render(&s, (120, 120));
        let l = |x, y| f.pixel(x, y)[0];
        assert!(l(60, 60) < 20, "under the caster: {}", l(60, 60));
        assert!(
            l(39, 60) > 40 && l(39, 60) < 170,
            "edge is mid-grey: {}",
            l(39, 60)
        );
        assert!(l(30, 60) > l(36, 60), "fades away from the caster");
        assert_eq!(l(5, 5), 200, "untouched beyond three sigma");
    }

    #[test]
    fn png_round_trips_and_diff_counts() {
        let f = CpuFrame {
            width: 3,
            height: 2,
            rgba: (0..24).map(|i| i * 10).collect(),
        };
        let back = CpuFrame::from_png(&f.to_png().unwrap()).unwrap();
        assert_eq!(f, back);
        let mut g = back.clone();
        g.rgba[0] += 5;
        assert_eq!(f.diff(&g, 4), Some((5, 1)));
        assert_eq!(f.diff(&g, 5), Some((5, 0)));
        assert_eq!(
            f.diff(
                &CpuFrame {
                    width: 1,
                    height: 1,
                    rgba: vec![0; 4]
                },
                0
            ),
            None
        );
    }
}
