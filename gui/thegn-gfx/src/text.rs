//! Text shaping and rasterisation behind the [`TextSystem`] seam.
//!
//! The renderer never names a shaping library: it asks a `TextSystem` to turn
//! a string + [`TextStyle`] into [`ShapedText`] — glyph bitmaps already packed
//! into the [`GlyphAtlas`], positioned relative to the pen origin on the
//! baseline. [`CosmicText`] is the implementation, over cosmic-text + swash,
//! loading **only the bundled fonts** (DejaVu, see `fonts/LICENSE-DejaVu`) so
//! output is identical on every machine.

use std::collections::HashMap;

use cosmic_text::{
    Attrs, Buffer, CacheKey, Fallback, Family, FontSystem, Metrics, Shaping, Style, SwashCache,
    SwashContent, Weight, Wrap, fontdb,
};
use unicode_script::Script;

use crate::atlas::{AtlasPage, AtlasSlot, GlyphAtlas};
use crate::scene::{
    DisplayList, GLYPH_FLAG_LIGHT, GLYPH_KIND_COLOR, GLYPH_KIND_MASK, GlyphInstance, Rgba,
};

/// Free text does not know what it is drawn on, so the contrast curve assumes
/// the usual pairing: text brighter than this relative luminance (about
/// mid-grey) sits on a darker ground, anything darker on a lighter one. Grid
/// cells do not guess; they know their own background.
pub const LIGHT_TEXT_LUMINANCE: f32 = 0.18;

/// Generic font family; the concrete faces are the text system's business.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontFamily {
    /// The terminal / code face.
    Mono,
    /// The proportional UI face.
    Sans,
}

/// What to shape with. `size_px` is in **physical** pixels (logical size ×
/// scale factor), so a scale-factor change is simply a new style.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    /// Family.
    pub family: FontFamily,
    /// Font size in physical pixels.
    pub size_px: f32,
    /// Bold weight.
    pub bold: bool,
    /// Italic / oblique.
    pub italic: bool,
}

impl TextStyle {
    /// A regular-weight upright style.
    pub const fn new(family: FontFamily, size_px: f32) -> Self {
        Self {
            family,
            size_px,
            bold: false,
            italic: false,
        }
    }
}

/// One rasterised glyph, positioned relative to the pen origin on the baseline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacedGlyph {
    /// Bitmap left edge relative to the origin, in pixels.
    pub x: i32,
    /// Bitmap top edge relative to the baseline (negative = above), in pixels.
    pub y: i32,
    /// Where the bitmap lives in the atlas.
    pub slot: AtlasSlot,
}

/// A shaped, rasterised run — cheap to re-emit at any integer origin.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShapedText {
    /// Glyphs with a visible bitmap (blank glyphs such as spaces are omitted).
    pub glyphs: Vec<PlacedGlyph>,
    /// Horizontal advance of the whole run, in pixels.
    pub advance: f32,
}

impl ShapedText {
    /// Build glyph instances with the pen at `(x, baseline)`.
    pub fn instances(
        &self,
        x: f32,
        baseline: f32,
        color: Rgba,
    ) -> impl Iterator<Item = GlyphInstance> + '_ {
        let (ox, oy) = (x.round(), baseline.round());
        let light = if color.luminance() > LIGHT_TEXT_LUMINANCE {
            GLYPH_FLAG_LIGHT
        } else {
            0
        };
        self.glyphs.iter().map(move |g| GlyphInstance {
            rect: [
                ox + g.x as f32,
                oy + g.y as f32,
                g.slot.w as f32,
                g.slot.h as f32,
            ],
            uv: [
                g.slot.x as f32,
                g.slot.y as f32,
                g.slot.w as f32,
                g.slot.h as f32,
            ],
            color,
            kind: [
                match g.slot.page {
                    AtlasPage::Mask => GLYPH_KIND_MASK,
                    AtlasPage::Color => GLYPH_KIND_COLOR,
                },
                light,
                0,
                0,
            ],
        })
    }

    /// Append this run's instances to `list` with the pen at `(x, baseline)`.
    pub fn emit(&self, list: &mut DisplayList, x: f32, baseline: f32, color: Rgba) {
        for g in self.instances(x, baseline, color) {
            list.push_glyph(g);
        }
    }
}

/// Vertical metrics for one style, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineMetrics {
    /// Line (cell) height.
    pub line_height: f32,
    /// Baseline offset from the top of the line.
    pub baseline: f32,
    /// Advance of one monospace cell (the width of `M`).
    pub cell_advance: f32,
}

/// Where a font wants its underline and strikeout strokes, in physical
/// pixels, y **down** from the baseline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecorationMetrics {
    /// Offset from the baseline to the **top** of an underline stroke.
    pub underline_top: f32,
    /// Offset from the baseline to the **top** of a strikeout stroke
    /// (negative: above the baseline).
    pub strike_top: f32,
    /// Stroke thickness.
    pub thickness: f32,
}

impl DecorationMetrics {
    /// A reasonable guess from the font size alone, for text systems that do
    /// not read the font's own tables.
    pub fn from_size(size_px: f32) -> Self {
        Self {
            underline_top: size_px * 0.09,
            strike_top: -size_px * 0.3,
            thickness: (size_px / 14.0).max(1.0),
        }
    }
}

/// Number of horizontal subpixel positions a glyph can be cached at.
pub const SUBPIXEL_STEPS: u8 = 4;

/// Split a fractional pen position into a whole pixel and a quantised
/// subpixel step `0..SUBPIXEL_STEPS` (a quarter pixel each).
///
/// Use it for proportional UI text that is not pixel-aligned: shape with
/// [`TextSystem::shape_at`] for the step, cache per `(text, style, step)`,
/// and emit at the whole pixel.
pub fn split_subpixel(x: f32) -> (f32, u8) {
    let whole = x.floor();
    let step = ((x - whole) * f32::from(SUBPIXEL_STEPS)).round() as u8;
    if step == SUBPIXEL_STEPS {
        (whole + 1.0, 0)
    } else {
        (whole, step)
    }
}

/// The shaping seam. Object-safe so the shaping library is replaceable.
pub trait TextSystem {
    /// Shape `text` in `style` and rasterise any glyph not yet in `atlas`.
    /// Callers cache the result: the grid renderer never calls this per frame.
    fn shape(&mut self, text: &str, style: &TextStyle, atlas: &mut GlyphAtlas) -> ShapedText;

    /// Line metrics for `style`.
    fn metrics(&mut self, style: &TextStyle) -> LineMetrics;

    /// [`Self::shape`] with the pen starting `step / SUBPIXEL_STEPS` of a
    /// pixel to the right of a whole pixel, so a run whose origin is
    /// fractional stays sharp. The default ignores the step.
    fn shape_at(
        &mut self,
        text: &str,
        style: &TextStyle,
        step: u8,
        atlas: &mut GlyphAtlas,
    ) -> ShapedText {
        let _ = step;
        self.shape(text, style, atlas)
    }

    /// Underline / strikeout placement for `style`.
    fn decoration_metrics(&mut self, style: &TextStyle) -> DecorationMetrics {
        DecorationMetrics::from_size(style.size_px)
    }

    /// Add a font (`.ttf` / `.otf` / `.ttc` bytes) at runtime, e.g. a colour
    /// emoji font the web shell fetched lazily. Returns the number of faces
    /// added (0 when the data is not a font or the system cannot load fonts).
    fn register_font(&mut self, bytes: Vec<u8>) -> usize {
        let _ = bytes;
        0
    }

    /// Changes whenever shaping output for already-seen text may differ
    /// (a font was registered). Caches of [`ShapedText`] compare it.
    fn generation(&self) -> u64 {
        0
    }
}

/// The bundled faces: (bytes, what they are).
const FONTS: [&[u8]; 4] = [
    include_bytes!("../fonts/DejaVuSansMono.ttf"),
    include_bytes!("../fonts/DejaVuSansMono-Bold.ttf"),
    include_bytes!("../fonts/DejaVuSansMono-Oblique.ttf"),
    include_bytes!("../fonts/DejaVuSans.ttf"),
];

const BUNDLED_SANS: &str = "DejaVu Sans";
const BUNDLED_MONO: &str = "DejaVu Sans Mono";

struct BundledFallback;

impl Fallback for BundledFallback {
    fn common_fallback(&self) -> &[&'static str] {
        // The Sans bundle has no bold face. Prefer the bundled Mono bold face
        // over an arbitrary face at a different weight.
        &[BUNDLED_SANS, BUNDLED_MONO]
    }

    fn forbidden_fallback(&self) -> &[&'static str] {
        &[]
    }

    fn script_fallback(&self, _script: Script, _locale: &str) -> &[&'static str] {
        &[]
    }
}

/// The optional bundled colour emoji face (COLR/CPAL v0; see
/// `fonts/LICENSE-Twemoji`). Present only with the `bundled-emoji` feature;
/// without it, call [`CosmicText::register_font`] with any emoji font.
#[cfg(feature = "bundled-emoji")]
pub const BUNDLED_EMOJI_FONT: &[u8] = include_bytes!("../fonts/TwemojiMozilla.ttf");

/// A cached rasterisation: `Blank` for a glyph with no pixels, else its
/// bearing and atlas slot.
#[derive(Clone, Copy, Debug)]
enum Raster {
    Blank,
    Glyph(i32, i32, AtlasSlot),
}

/// Straight-alpha RGBA from premultiplied RGBA bytes.
fn unpremultiply(mut rgba: Vec<u8>) -> Vec<u8> {
    for p in rgba.chunks_exact_mut(4) {
        let a = u32::from(p[3]);
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    rgba
}

/// [`TextSystem`] over cosmic-text (shaping) and swash (rasterisation).
pub struct CosmicText {
    fonts: FontSystem,
    swash: SwashCache,
    buffer: Buffer,
    /// Rasterised bitmap per cosmic `CacheKey` (font, glyph, size, subpixel
    /// bin). A full atlas is **not** cached, so the glyph is retried.
    rasters: HashMap<CacheKey, Raster>,
    seen_epoch: u64,
    generation: u64,
}

impl std::fmt::Debug for CosmicText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CosmicText")
            .field("rasters", &self.rasters.len())
            .finish()
    }
}

impl Default for CosmicText {
    fn default() -> Self {
        Self::new()
    }
}

impl CosmicText {
    /// A text system with only the bundled fonts loaded (no system fonts, a
    /// fixed `en-US` locale), so shaping is deterministic.
    pub fn new() -> Self {
        let mut db = fontdb::Database::new();
        for f in FONTS {
            db.load_font_data(f.to_vec());
        }
        #[cfg(feature = "bundled-emoji")]
        db.load_font_data(BUNDLED_EMOJI_FONT.to_vec());
        db.set_monospace_family(BUNDLED_MONO);
        db.set_sans_serif_family(BUNDLED_SANS);
        let mut fonts = FontSystem::new_with_locale_and_db_and_fallback(
            "en-US".to_string(),
            db,
            BundledFallback,
        );
        let buffer = Buffer::new(&mut fonts, Metrics::new(14.0, 17.0));
        Self {
            fonts,
            swash: SwashCache::new(),
            buffer,
            rasters: HashMap::new(),
            seen_epoch: 0,
            generation: 0,
        }
    }

    fn layout(&mut self, text: &str, style: &TextStyle) {
        let line_height = (style.size_px * 1.25).ceil();
        let family = match style.family {
            FontFamily::Mono => Family::Monospace,
            FontFamily::Sans => Family::SansSerif,
        };
        let attrs = Attrs::new()
            .family(family)
            .weight(if style.bold {
                Weight::BOLD
            } else {
                Weight::NORMAL
            })
            .style(if style.italic {
                Style::Italic
            } else {
                Style::Normal
            });
        self.buffer
            .set_metrics(Metrics::new(style.size_px, line_height));
        self.buffer.set_wrap(Wrap::None);
        self.buffer.set_size(None, None);
        self.buffer.set_text(text, &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.fonts, false);
    }

    /// Drop cached rasters whose atlas slot was evicted, once per epoch.
    fn sync_epoch(&mut self, atlas: &GlyphAtlas) {
        if atlas.epoch() != self.seen_epoch {
            self.seen_epoch = atlas.epoch();
            self.rasters.retain(|_, r| match r {
                Raster::Blank => true,
                Raster::Glyph(_, _, slot) => atlas.is_live(slot),
            });
        }
    }

    fn raster(&mut self, key: CacheKey, atlas: &mut GlyphAtlas) -> Option<(i32, i32, AtlasSlot)> {
        if let Some(r) = self.rasters.get(&key) {
            match *r {
                Raster::Blank => return None,
                Raster::Glyph(l, t, slot) if atlas.is_live(&slot) => {
                    atlas.touch(&slot);
                    return Some((l, t, slot));
                }
                Raster::Glyph(..) => {}
            }
        }
        let img = self.swash.get_image_uncached(&mut self.fonts, key);
        let Some(img) = img.filter(|i| i.placement.width > 0 && i.placement.height > 0) else {
            self.rasters.insert(key, Raster::Blank);
            return None;
        };
        let (w, h) = (img.placement.width, img.placement.height);
        // swash composites COLR/CPAL layers into a *premultiplied* RGBA bitmap
        // (embedded CBDT/sbix PNGs are straight alpha). The colour page and its
        // shader are straight-alpha, so undo the premultiplication here.
        let premultiplied = format!("{:?}", img.source).starts_with("ColorOutline");
        let (page, data) = match img.content {
            SwashContent::Mask => (AtlasPage::Mask, img.data),
            SwashContent::Color if premultiplied => (AtlasPage::Color, unpremultiply(img.data)),
            SwashContent::Color => (AtlasPage::Color, img.data),
            // Not requested (we rasterise greyscale); collapse to coverage.
            SwashContent::SubpixelMask => (
                AtlasPage::Mask,
                img.data.chunks_exact(4).map(|p| p[1]).collect(),
            ),
        };
        // A refused insert (atlas full and unevictable this frame) is not
        // cached: the glyph is retried on the next shape.
        let slot = atlas.insert(page, w, h, &data)?;
        self.rasters.insert(
            key,
            Raster::Glyph(img.placement.left, img.placement.top, slot),
        );
        Some((img.placement.left, img.placement.top, slot))
    }

    fn shape_offset(
        &mut self,
        text: &str,
        style: &TextStyle,
        dx: f32,
        atlas: &mut GlyphAtlas,
    ) -> ShapedText {
        self.sync_epoch(atlas);
        self.layout(text, style);
        let mut keys = Vec::new();
        let mut advance: f32 = 0.0;
        for run in self.buffer.layout_runs() {
            advance = advance.max(run.line_w);
            for g in run.glyphs {
                let p = g.physical((dx, 0.0), 1.0);
                keys.push((p.cache_key, p.x, p.y));
            }
        }
        let mut glyphs = Vec::with_capacity(keys.len());
        for (key, px, py) in keys {
            if let Some((left, top, slot)) = self.raster(key, atlas) {
                glyphs.push(PlacedGlyph {
                    x: px + left,
                    y: py - top,
                    slot,
                });
            }
        }
        ShapedText { glyphs, advance }
    }
}

impl TextSystem for CosmicText {
    fn shape(&mut self, text: &str, style: &TextStyle, atlas: &mut GlyphAtlas) -> ShapedText {
        self.shape_offset(text, style, 0.0, atlas)
    }

    fn shape_at(
        &mut self,
        text: &str,
        style: &TextStyle,
        step: u8,
        atlas: &mut GlyphAtlas,
    ) -> ShapedText {
        self.shape_offset(
            text,
            style,
            f32::from(step % SUBPIXEL_STEPS) / f32::from(SUBPIXEL_STEPS),
            atlas,
        )
    }

    fn metrics(&mut self, style: &TextStyle) -> LineMetrics {
        self.layout("M", style);
        let mut m = LineMetrics {
            line_height: (style.size_px * 1.25).ceil(),
            baseline: style.size_px,
            cell_advance: style.size_px * 0.6,
        };
        if let Some(run) = self.buffer.layout_runs().next() {
            m.line_height = run.line_height;
            m.baseline = run.line_y - run.line_top;
            if let Some(g) = run.glyphs.first() {
                m.cell_advance = g.w;
            }
        }
        m
    }

    fn decoration_metrics(&mut self, style: &TextStyle) -> DecorationMetrics {
        self.layout("M", style);
        let face = self
            .buffer
            .layout_runs()
            .next()
            .and_then(|r| r.glyphs.first().map(|g| (g.font_id, g.font_weight)));
        let Some((id, weight)) = face else {
            return DecorationMetrics::from_size(style.size_px);
        };
        let Some(font) = self.fonts.get_font(id, weight) else {
            return DecorationMetrics::from_size(style.size_px);
        };
        let m = font.as_swash().metrics(&[]).scale(style.size_px);
        let fallback = DecorationMetrics::from_size(style.size_px);
        // Font tables are y-up from the baseline; ours is y-down.
        let thickness = if m.stroke_size > 0.0 {
            m.stroke_size
        } else {
            fallback.thickness
        };
        DecorationMetrics {
            underline_top: if m.underline_offset != 0.0 {
                -m.underline_offset
            } else {
                fallback.underline_top
            },
            strike_top: if m.strikeout_offset != 0.0 {
                -m.strikeout_offset
            } else {
                fallback.strike_top
            },
            thickness,
        }
    }

    fn register_font(&mut self, bytes: Vec<u8>) -> usize {
        let db = self.fonts.db_mut();
        let before = db.len();
        db.load_font_data(bytes);
        let added = db.len() - before;
        if added > 0 {
            self.generation += 1;
        }
        added
    }

    fn generation(&self) -> u64 {
        self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pixels of `glyphs[0]`'s atlas rect.
    fn pixels(atlas: &GlyphAtlas, g: &PlacedGlyph) -> Vec<u8> {
        let (bytes, stride) = atlas.page_bytes(g.slot.page);
        let bpp = atlas.bytes_per_texel(g.slot.page) as usize;
        let mut out = Vec::new();
        for y in 0..g.slot.h as usize {
            let at = (g.slot.y as usize + y) * stride as usize + g.slot.x as usize * bpp;
            out.extend_from_slice(&bytes[at..at + g.slot.w as usize * bpp]);
        }
        out
    }

    #[test]
    fn shaping_is_deterministic_and_cached_in_the_atlas() {
        let mut t = CosmicText::new();
        let mut atlas = GlyphAtlas::new(256);
        let style = TextStyle::new(FontFamily::Sans, 16.0);
        let a = t.shape("thegn", &style, &mut atlas);
        assert!(atlas.take_dirty(AtlasPage::Mask).is_some() && !a.glyphs.is_empty());
        let b = t.shape("thegn", &style, &mut atlas);
        assert_eq!(a, b);
        assert!(!atlas.has_uploads(), "second shape must reuse the rasters");
    }

    #[test]
    fn bundled_sans_uses_the_same_bold_fallback_on_every_platform() {
        let mut text = CosmicText::new();
        let mut style = TextStyle::new(FontFamily::Sans, 16.0);
        style.bold = true;
        text.layout("WORKTREES", &style);
        let run = text.buffer.layout_runs().next().expect("shaped line");
        assert!(!run.glyphs.is_empty());
        for glyph in run.glyphs {
            let face = text.fonts.db().face(glyph.font_id).expect("glyph font");
            assert_eq!(face.weight, Weight::BOLD);
            assert!(face.families.iter().any(|(name, _)| name == BUNDLED_MONO));
        }
    }

    #[test]
    fn mono_metrics_are_sane() {
        let mut t = CosmicText::new();
        let m = t.metrics(&TextStyle::new(FontFamily::Mono, 20.0));
        assert!(m.cell_advance > 8.0 && m.cell_advance < 16.0, "{m:?}");
        assert!(m.baseline > 0.0 && m.baseline < m.line_height, "{m:?}");
    }

    #[test]
    fn blank_text_has_no_glyphs() {
        let mut t = CosmicText::new();
        let mut atlas = GlyphAtlas::new(64);
        let s = t.shape(" ", &TextStyle::new(FontFamily::Mono, 12.0), &mut atlas);
        assert!(s.glyphs.is_empty());
        assert!(s.advance > 0.0);
    }

    /// The P0 regression: a full atlas used to cache "no glyph" forever.
    #[test]
    fn a_full_atlas_never_caches_a_miss_and_the_glyph_comes_back() {
        let mut t = CosmicText::new();
        let mut atlas = GlyphAtlas::new(48);
        // Distinct sizes fill the 48x48 page within one frame, when nothing is evictable.
        let mut size = 9.0;
        while atlas.stats().refused == 0 {
            t.shape(
                "abcdefgh",
                &TextStyle::new(FontFamily::Mono, size),
                &mut atlas,
            );
            size += 1.0;
            assert!(size < 60.0, "the page never filled");
        }
        let style = TextStyle::new(FontFamily::Mono, 12.0);
        let probe = "QWERTYZ";
        let during = t.shape(probe, &style, &mut atlas);
        assert!(
            during.glyphs.len() < 7,
            "some glyphs were refused while the page was full"
        );
        // Pressure ends: the next frame may evict, and the missing glyphs come back.
        atlas.advance_frame();
        atlas.advance_frame();
        let after = t.shape(probe, &style, &mut atlas);
        assert_eq!(
            after.glyphs.len(),
            7,
            "a refused glyph is retried, never remembered as blank"
        );
        assert!(after.glyphs.iter().all(|g| atlas.is_live(&g.slot)));
    }

    /// Fill the atlas well past capacity over many frames: old glyphs are
    /// re-rasterised on demand, and what comes back is the right bitmap.
    #[test]
    fn evicted_glyphs_are_rerasterised_on_demand_with_valid_slots() {
        let mut t = CosmicText::new();
        let mut atlas = GlyphAtlas::new(64);
        let style = TextStyle::new(FontFamily::Sans, 14.0);
        let first = t.shape("g", &style, &mut atlas);
        let first_era = first.glyphs[0].slot.era;
        let expected = pixels(&atlas, &first.glyphs[0]);
        // Hundreds of other bitmaps over many frames, far more than 64x64 holds.
        for size in 10..60 {
            atlas.advance_frame();
            t.shape(
                "abcdefghijklmnop",
                &TextStyle::new(FontFamily::Sans, size as f32),
                &mut atlas,
            );
        }
        assert!(
            atlas.stats().evicted_shelves > 0,
            "the atlas was overfilled and evicted"
        );
        assert!(atlas.stats().inserted > 200);
        assert!(
            !atlas.is_live(&first.glyphs[0].slot),
            "the old glyph's shelf was reclaimed"
        );
        // Asking again re-rasterises it into a live slot with the same pixels.
        atlas.advance_frame();
        let again = t.shape("g", &style, &mut atlas);
        let g = again.glyphs[0];
        assert!(atlas.is_live(&g.slot));
        assert!(
            g.slot.era != first_era
                || (g.slot.x, g.slot.y) != (first.glyphs[0].slot.x, first.glyphs[0].slot.y)
        );
        assert_eq!(
            pixels(&atlas, &g),
            expected,
            "instance UVs point at the right bitmap"
        );
        assert!(
            atlas.has_uploads(),
            "the re-rasterised glyph is queued for upload"
        );
        // Every glyph handed out in this frame is live and intact.
        let run = t.shape(
            "abcdefgh",
            &TextStyle::new(FontFamily::Sans, 14.0),
            &mut atlas,
        );
        let reference = {
            let (mut rt, mut ratlas) = (CosmicText::new(), GlyphAtlas::new(1024));
            let r = rt.shape(
                "abcdefgh",
                &TextStyle::new(FontFamily::Sans, 14.0),
                &mut ratlas,
            );
            r.glyphs
                .iter()
                .map(|g| pixels(&ratlas, g))
                .collect::<Vec<_>>()
        };
        assert_eq!(run.glyphs.len(), reference.len());
        for (g, want) in run.glyphs.iter().zip(&reference) {
            assert!(atlas.is_live(&g.slot));
            assert_eq!(&pixels(&atlas, g), want);
        }
    }

    #[test]
    fn a_glyph_missing_from_the_mono_face_falls_back_to_another_bundled_face() {
        let mut t = CosmicText::new();
        let mut atlas = GlyphAtlas::new(256);
        let style = TextStyle::new(FontFamily::Mono, 24.0);
        // U+10FFFD is in no font: the notdef box.
        let notdef = t.shape("\u{10FFFD}", &style, &mut atlas);
        let arabic = t.shape("\u{628}", &style, &mut atlas);
        assert_eq!(arabic.glyphs.len(), 1);
        assert_ne!(
            pixels(&atlas, &arabic.glyphs[0]),
            pixels(&atlas, &notdef.glyphs[0]),
            "a real glyph, not the notdef box"
        );
    }

    #[test]
    fn subpixel_steps_quantise_to_quarters_and_change_the_raster() {
        assert_eq!(split_subpixel(10.0), (10.0, 0));
        assert_eq!(split_subpixel(10.26), (10.0, 1));
        assert_eq!(split_subpixel(10.5), (10.0, 2));
        assert_eq!(split_subpixel(10.74), (10.0, 3));
        assert_eq!(
            split_subpixel(10.9),
            (11.0, 0),
            "rounds up into the next pixel"
        );
        assert_eq!(split_subpixel(-0.3), (-1.0, 3));
        let mut t = CosmicText::new();
        let mut atlas = GlyphAtlas::new(256);
        let style = TextStyle::new(FontFamily::Sans, 15.0);
        let a = t.shape_at("l", &style, 0, &mut atlas);
        let b = t.shape_at("l", &style, 2, &mut atlas);
        assert_ne!(
            pixels(&atlas, &a.glyphs[0]),
            pixels(&atlas, &b.glyphs[0]),
            "a half-pixel offset is a different bitmap"
        );
        // Cached per step: asking again is free.
        let _ = atlas.take_dirty(AtlasPage::Mask);
        assert_eq!(t.shape_at("l", &style, 2, &mut atlas), b);
        assert!(!atlas.has_uploads());
        assert_eq!(t.shape_at("l", &style, 0, &mut atlas), a);
        assert_eq!(
            t.shape_at("l", &style, SUBPIXEL_STEPS, &mut atlas),
            a,
            "steps wrap"
        );
    }

    #[test]
    fn decoration_metrics_come_from_the_font_and_stay_near_the_baseline() {
        let mut t = CosmicText::new();
        for size in [12.0f32, 20.0, 37.0] {
            let m = t.decoration_metrics(&TextStyle::new(FontFamily::Mono, size));
            assert!(m.thickness >= 0.4 && m.thickness < size * 0.2, "{m:?}");
            assert!(
                m.underline_top > 0.0 && m.underline_top < size * 0.3,
                "underline sits below the baseline: {m:?}"
            );
            assert!(
                m.strike_top < 0.0 && m.strike_top > -size * 0.6,
                "strikeout sits above it: {m:?}"
            );
        }
    }

    #[test]
    fn registering_a_font_bumps_the_generation_only_when_faces_were_added() {
        let mut t = CosmicText::new();
        let g0 = t.generation();
        assert_eq!(
            t.register_font(vec![1, 2, 3, 4]),
            0,
            "garbage is not a font"
        );
        assert_eq!(t.generation(), g0);
        let added = t.register_font(include_bytes!("../fonts/DejaVuSans.ttf").to_vec());
        assert!(added >= 1);
        assert_eq!(t.generation(), g0 + 1);
    }

    #[test]
    fn unpremultiply_restores_straight_alpha_and_leaves_opaque_and_clear_alone() {
        assert_eq!(unpremultiply(vec![50, 25, 0, 100]), vec![128, 64, 0, 100]);
        assert_eq!(
            unpremultiply(vec![9, 8, 7, 255, 0, 0, 0, 0]),
            vec![9, 8, 7, 255, 0, 0, 0, 0]
        );
        assert_eq!(unpremultiply(vec![255, 255, 255, 10])[0], 255, "clamped");
    }

    /// The colour page path end to end, with a real colour font.
    #[cfg(feature = "bundled-emoji")]
    #[test]
    fn colour_emoji_rasterise_into_the_rgba_page() {
        let mut t = CosmicText::new();
        let mut atlas = GlyphAtlas::new(512);
        let style = TextStyle::new(FontFamily::Mono, 24.0);
        let s = t.shape("\u{1F600}", &style, &mut atlas);
        assert_eq!(s.glyphs.len(), 1);
        let g = s.glyphs[0];
        assert_eq!(g.slot.page, AtlasPage::Color);
        assert!(
            g.slot.w >= 16 && g.slot.w <= 48 && g.slot.h >= 16 && g.slot.h <= 48,
            "scaled to the font size: {:?}",
            g.slot
        );
        let px = pixels(&atlas, &g);
        // Straight alpha: the face is yellow (~255, 204, 77) at full opacity AND
        // along its soft edges, not darkened by a second multiply.
        let yellow =
            |p: &&[u8]| p[3] > 200 && p[0] > 240 && (150..230).contains(&p[1]) && p[2] < 120;
        assert!(
            px.chunks_exact(4).filter(yellow).count() > 100,
            "an opaque yellow face"
        );
        let edge: Vec<_> = px
            .chunks_exact(4)
            .filter(|p| p[3] > 20 && p[3] < 200)
            .collect();
        assert!(
            !edge.is_empty() && edge.iter().all(|p| p[0] >= p[3].saturating_sub(8)),
            "edges keep full colour: {edge:?}"
        );
        assert!(atlas.take_dirty(AtlasPage::Color).is_some());
    }
}
