//! Text shaping and rasterisation behind the [`TextSystem`] seam.
//!
//! The renderer never names a shaping library: it asks a `TextSystem` to turn
//! a string + [`TextStyle`] into [`ShapedText`] — glyph bitmaps already packed
//! into the [`GlyphAtlas`], positioned relative to the pen origin on the
//! baseline. [`CosmicText`] is the implementation, over cosmic-text + swash,
//! loading bundled DejaVu faces (see `fonts/LICENSE-DejaVu`). The native shell
//! can opt into installed fonts for the terminal picker; fixtures and samples
//! remain bundled-only.

use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashSet;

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
    /// The bundled monospace face used by interface chrome and code samples.
    Mono,
    /// The user-selected terminal face.
    TerminalMono,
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

/// Keep the bundled family binding unambiguous when the OS also provides a
/// face with the same display family. fontdb resolves by family name, so an
/// installed duplicate could otherwise win a weight/style tie and change the
/// deterministic chrome or the default terminal metrics.
#[cfg(not(target_arch = "wasm32"))]
fn remove_installed_bundled_family_shadows(
    db: &mut fontdb::Database,
    bundled_face_ids: &HashSet<fontdb::ID>,
    bundled_families: &HashSet<String>,
) {
    let shadows = db
        .faces()
        .filter(|face| !bundled_face_ids.contains(&face.id))
        .filter(|face| {
            face.families
                .iter()
                .any(|(name, _)| bundled_families.contains(name))
        })
        .map(|face| face.id)
        .collect::<Vec<_>>();
    for id in shadows {
        db.remove_face(id);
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
    mono_family: String,
    /// Bumped whenever the set of faces changes; keys `families_cache`.
    catalog_epoch: u64,
    /// The terminal picker's families for `catalog_epoch`: building them
    /// shapes a probe string per face, which is not free.
    families_cache: Option<(u64, Vec<String>)>,
    /// The bundled faces (an installed face never shadows these).
    #[cfg(not(target_arch = "wasm32"))]
    bundled_face_ids: HashSet<fontdb::ID>,
    /// Whether [`Self::install_system_fonts`] has run.
    #[cfg(not(target_arch = "wasm32"))]
    system_installed: bool,
}

/// The installed fonts, scanned off the UI thread by [`SystemFonts::scan`]
/// and handed to [`CosmicText::install_system_fonts`]: scanning walks every
/// font directory and reads each face's header, which must never sit on the
/// path to the first frame. Plain data, so it can cross a channel.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct SystemFonts {
    faces: Vec<fontdb::FaceInfo>,
    families: Vec<String>,
}

#[cfg(not(target_arch = "wasm32"))]
impl SystemFonts {
    /// Scan the installed fonts and work out which monospaced families are
    /// usable for the terminal. Blocking and slow: call it on a worker.
    pub fn scan() -> Self {
        let mut probe = CosmicText::with_font_catalog(true);
        let families = probe.monospace_families();
        let faces = probe
            .fonts
            .db()
            .faces()
            .filter(|face| !probe.bundled_face_ids.contains(&face.id))
            .cloned()
            .collect();
        Self { faces, families }
    }

    /// The terminal picker's families once these fonts are installed
    /// (the bundled family is always among them).
    pub fn monospace_families(&self) -> &[String] {
        &self.families
    }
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
    /// A bundled-only text system, deterministic for fixtures and samples.
    pub fn new() -> Self {
        Self::with_font_catalog(false)
    }

    /// A text system with installed native fonts available for terminal face
    /// selection.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_system_fonts() -> Self {
        Self::with_font_catalog(true)
    }

    fn with_font_catalog(load_system_fonts: bool) -> Self {
        #[cfg(target_arch = "wasm32")]
        let _ = load_system_fonts;
        let mut db = fontdb::Database::new();
        #[cfg(not(target_arch = "wasm32"))]
        let mut bundled_face_ids: HashSet<fontdb::ID> = HashSet::new();
        for f in FONTS {
            let loaded =
                db.load_font_source(fontdb::Source::Binary(std::sync::Arc::new(f.to_vec())));
            #[cfg(not(target_arch = "wasm32"))]
            bundled_face_ids.extend(loaded);
            #[cfg(target_arch = "wasm32")]
            let _ = loaded;
        }
        #[cfg(feature = "bundled-emoji")]
        {
            let loaded = db.load_font_source(fontdb::Source::Binary(std::sync::Arc::new(
                BUNDLED_EMOJI_FONT.to_vec(),
            )));
            #[cfg(not(target_arch = "wasm32"))]
            bundled_face_ids.extend(loaded);
            #[cfg(target_arch = "wasm32")]
            let _ = loaded;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if load_system_fonts {
            let bundled_families = db
                .faces()
                .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
                .collect::<HashSet<_>>();
            db.load_system_fonts();
            remove_installed_bundled_family_shadows(&mut db, &bundled_face_ids, &bundled_families);
        }
        db.set_monospace_family(BUNDLED_MONO);
        db.set_sans_serif_family(BUNDLED_SANS);
        let fonts = FontSystem::new_with_locale_and_db_and_fallback(
            "en-US".to_string(),
            db,
            BundledFallback,
        );
        #[allow(unused_mut)]
        let mut text = Self::from_font_system(fonts);
        #[cfg(not(target_arch = "wasm32"))]
        {
            text.bundled_face_ids = bundled_face_ids;
        }
        text
    }

    /// Add the installed fonts scanned by [`SystemFonts::scan`] to this text
    /// system (a no-op after the first call). Shaped-text caches see a new
    /// generation; the picker's families come from the scan, already probed.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn install_system_fonts(&mut self, scanned: SystemFonts) {
        if self.system_installed {
            return;
        }
        self.system_installed = true;
        let SystemFonts { faces, families } = scanned;
        let db = self.fonts.db_mut();
        for face in faces {
            db.push_face_info(face);
        }
        self.generation = self.generation.wrapping_add(1);
        self.catalog_epoch += 1;
        self.families_cache = Some((self.catalog_epoch, families));
    }

    /// Whether the installed fonts are part of this text system.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn has_system_fonts(&self) -> bool {
        self.system_installed
    }

    fn from_font_system(mut fonts: FontSystem) -> Self {
        let buffer = Buffer::new(&mut fonts, Metrics::new(14.0, 17.0));
        Self {
            fonts,
            swash: SwashCache::new(),
            buffer,
            rasters: HashMap::new(),
            seen_epoch: 0,
            generation: 0,
            mono_family: BUNDLED_MONO.to_string(),
            catalog_epoch: 0,
            families_cache: None,
            #[cfg(not(target_arch = "wasm32"))]
            bundled_face_ids: HashSet::new(),
            #[cfg(not(target_arch = "wasm32"))]
            system_installed: false,
        }
    }

    /// Installed and bundled families whose resolved terminal faces stay
    /// fixed pitch for the printable ASCII characters and styles we render.
    pub fn monospace_families(&mut self) -> Vec<String> {
        if let Some((epoch, names)) = &self.families_cache
            && *epoch == self.catalog_epoch
        {
            return names.clone();
        }
        let active = self.mono_family.clone();
        let mut names = self
            .fonts
            .db()
            .faces()
            .filter(|face| face.monospaced)
            .filter_map(|face| face.families.first().map(|(name, _)| name.clone()))
            .collect::<Vec<_>>();
        names.push(BUNDLED_MONO.to_string());
        names.sort_by_key(|name| name.to_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names.retain(|name| self.usable_terminal_face(name));
        self.mono_family = active;
        self.families_cache = Some((self.catalog_epoch, names.clone()));
        names
    }

    /// Confirm what Cosmic Text actually selects for a regular terminal run.
    /// Looking at the database's family list alone is insufficient: one
    /// family can contain proportional and fixed-pitch siblings, and shaping
    /// may choose the proportional sibling or fallback for missing ASCII.
    fn usable_terminal_face(&mut self, family: &str) -> bool {
        const PROBE: &str = " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";
        self.mono_family = family.to_string();
        let mut expected_advance: Option<f32> = None;
        for (bold, italic) in [(false, false), (true, false), (false, true), (true, true)] {
            let Some((weight, face_style)) = self.terminal_face_style(family, bold, italic) else {
                return false;
            };
            let mut style = TextStyle::new(FontFamily::TerminalMono, 14.0);
            style.bold = bold;
            style.italic = italic;
            for character in PROBE.chars() {
                self.layout_with_face_style(&character.to_string(), &style, weight, face_style);
                let mut runs = self.buffer.layout_runs();
                let Some(run) = runs.next() else { return false };
                if runs.next().is_some() || run.glyphs.len() != 1 {
                    return false;
                }
                let glyph = &run.glyphs[0];
                let advance = glyph.w;
                let Some(face) = self.fonts.db().face(glyph.font_id) else {
                    return false;
                };
                if !advance.is_finite()
                    || advance <= 0.0
                    || glyph.glyph_id == 0
                    || !face.monospaced
                    || !face
                        .families
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case(family))
                    || expected_advance.is_some_and(|expected| (advance - expected).abs() >= 0.01)
                {
                    return false;
                }
                expected_advance.get_or_insert(advance);
            }
        }
        true
    }

    /// Select the closest usable face in the requested family. Static fonts
    /// often omit bold or italic siblings, so fall back within that family
    /// instead of letting fontdb substitute a face from another family.
    fn terminal_face_style(
        &self,
        family: &str,
        bold: bool,
        italic: bool,
    ) -> Option<(Weight, Style)> {
        self.fonts
            .db()
            .faces()
            .filter(|face| face.monospaced)
            .filter(|face| {
                face.families
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(family))
            })
            .min_by_key(|face| {
                let style_penalty = match (italic, face.style) {
                    (false, Style::Normal) | (true, Style::Italic | Style::Oblique) => 0,
                    _ => 1,
                };
                let weight_penalty = if bold {
                    face.weight.0.abs_diff(Weight::BOLD.0)
                } else {
                    face.weight.0.abs_diff(Weight::NORMAL.0)
                };
                (style_penalty, weight_penalty)
            })
            .map(|face| (face.weight, face.style))
    }

    /// The active terminal family.
    pub fn monospace_family(&self) -> &str {
        &self.mono_family
    }

    /// Select a known monospaced family, invalidating every shaped-text cache.
    pub fn set_monospace_family(&mut self, family: &str) -> bool {
        if !self.monospace_families().iter().any(|name| name == family) {
            return false;
        }
        if self.mono_family == family {
            return true;
        }
        self.mono_family = family.to_string();
        self.generation = self.generation.wrapping_add(1);
        true
    }

    fn layout(&mut self, text: &str, style: &TextStyle) {
        let (weight, face_style) = if style.family == FontFamily::TerminalMono {
            self.terminal_face_style(&self.mono_family, style.bold, style.italic)
                .unwrap_or((Weight::NORMAL, Style::Normal))
        } else {
            (
                if style.bold {
                    Weight::BOLD
                } else {
                    Weight::NORMAL
                },
                if style.italic {
                    Style::Italic
                } else {
                    Style::Normal
                },
            )
        };
        self.layout_with_face_style(text, style, weight, face_style);
    }

    fn layout_with_face_style(
        &mut self,
        text: &str,
        style: &TextStyle,
        weight: Weight,
        face_style: Style,
    ) {
        let line_height = (style.size_px * 1.25).ceil();
        let family = match style.family {
            // Keep chrome on the bundled face even when installed monospace
            // fonts are loaded for the terminal picker.
            FontFamily::Mono => Family::Name(BUNDLED_MONO),
            FontFamily::TerminalMono if self.mono_family == BUNDLED_MONO => Family::Monospace,
            FontFamily::TerminalMono => Family::Name(&self.mono_family),
            FontFamily::Sans => Family::SansSerif,
        };
        let attrs = Attrs::new().family(family).weight(weight).style(face_style);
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
            self.catalog_epoch += 1;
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

    #[cfg(not(target_arch = "wasm32"))]
    fn bundled_database() -> (fontdb::Database, HashSet<fontdb::ID>, HashSet<String>) {
        let mut db = fontdb::Database::new();
        let mut ids = HashSet::new();
        for bytes in FONTS {
            ids.extend(
                db.load_font_source(fontdb::Source::Binary(std::sync::Arc::new(bytes.to_vec()))),
            );
        }
        let families = db
            .faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .collect();
        (db, ids, families)
    }

    /// Change every long horizontal metric in a bundled mono face. Keeping
    /// the fixture derived from the bundled font makes its glyph coverage and
    /// shaping behavior deterministic while giving each fixture a distinct
    /// cell advance.
    #[cfg(not(target_arch = "wasm32"))]
    fn mono_fixture(source: &[u8], advance: u16) -> Vec<u8> {
        let mut bytes = source.to_vec();
        let table_count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
        let mut hhea = None;
        let mut hmtx = None;
        for i in 0..table_count {
            let entry = 12 + i * 16;
            let tag = &bytes[entry..entry + 4];
            let offset =
                u32::from_be_bytes(bytes[entry + 8..entry + 12].try_into().unwrap()) as usize;
            match tag {
                b"hhea" => hhea = Some(offset),
                b"hmtx" => hmtx = Some(offset),
                _ => {}
            }
        }
        let hhea = hhea.expect("fixture hhea table");
        let hmtx = hmtx.expect("fixture hmtx table");
        let metric_count = u16::from_be_bytes([bytes[hhea + 34], bytes[hhea + 35]]) as usize;
        for index in 0..metric_count {
            let offset = hmtx + index * 4;
            bytes[offset..offset + 2].copy_from_slice(&advance.to_be_bytes());
        }
        bytes
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn add_mono_fixture_face(db: &mut fontdb::Database, family: &str, source: &[u8], advance: u16) {
        add_fixture_face(db, family, source, advance, true);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn add_fixture_face(
        db: &mut fontdb::Database,
        family: &str,
        source: &[u8],
        advance: u16,
        monospaced: bool,
    ) {
        let ids = db.load_font_source(fontdb::Source::Binary(std::sync::Arc::new(mono_fixture(
            source, advance,
        ))));
        for id in ids {
            let mut info = db.face(id).expect("loaded fixture").clone();
            db.remove_face(id);
            let language = info
                .families
                .first()
                .map(|(_, language)| *language)
                .expect("fixture family language");
            info.families = vec![(family.to_string(), language)];
            info.monospaced = monospaced;
            db.push_face_info(info);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn add_installed_mono_fixture(db: &mut fontdb::Database, family: &str, source: &[u8]) {
        let ids = db.load_font_source(fontdb::Source::Binary(std::sync::Arc::new(source.to_vec())));
        for id in ids {
            let mut info = db.face(id).expect("loaded installed fixture").clone();
            db.remove_face(id);
            let language = info
                .families
                .first()
                .map(|(_, language)| *language)
                .expect("fixture family language");
            info.families = vec![(family.to_string(), language)];
            info.monospaced = true;
            db.push_face_info(info);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn add_mono_fixture(db: &mut fontdb::Database, family: &str, advance: u16) {
        add_mono_fixture_face(
            db,
            family,
            include_bytes!("../fonts/DejaVuSansMono.ttf"),
            advance,
        );
        add_mono_fixture_face(
            db,
            family,
            include_bytes!("../fonts/DejaVuSansMono-Bold.ttf"),
            advance,
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn cosmic_from_db(db: fontdb::Database) -> CosmicText {
        let mut db = db;
        db.set_monospace_family(BUNDLED_MONO);
        db.set_sans_serif_family(BUNDLED_SANS);
        CosmicText::from_font_system(FontSystem::new_with_locale_and_db_and_fallback(
            "en-US".to_string(),
            db,
            BundledFallback,
        ))
    }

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
        let m = t.metrics(&TextStyle::new(FontFamily::TerminalMono, 20.0));
        assert!(m.cell_advance > 8.0 && m.cell_advance < 16.0, "{m:?}");
        assert!(m.baseline > 0.0 && m.baseline < m.line_height, "{m:?}");
    }

    #[test]
    fn blank_text_has_no_glyphs() {
        let mut t = CosmicText::new();
        let mut atlas = GlyphAtlas::new(64);
        let s = t.shape(
            " ",
            &TextStyle::new(FontFamily::TerminalMono, 12.0),
            &mut atlas,
        );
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
                &TextStyle::new(FontFamily::TerminalMono, size),
                &mut atlas,
            );
            size += 1.0;
            assert!(size < 60.0, "the page never filled");
        }
        let style = TextStyle::new(FontFamily::TerminalMono, 12.0);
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
        let style = TextStyle::new(FontFamily::TerminalMono, 24.0);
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
            let m = t.decoration_metrics(&TextStyle::new(FontFamily::TerminalMono, size));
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
    #[cfg(not(target_arch = "wasm32"))]
    fn scanned_system_fonts_install_once_and_serve_the_probed_picker() {
        let mut t = CosmicText::new();
        assert!(!t.has_system_fonts());
        let g0 = t.generation();
        t.install_system_fonts(SystemFonts {
            faces: Vec::new(),
            families: vec![BUNDLED_MONO.to_string(), "Scanned Mono".to_string()],
        });
        assert!(t.has_system_fonts());
        assert_eq!(t.generation(), g0 + 1, "shaped-text caches are invalidated");
        assert_eq!(
            t.monospace_families(),
            vec![BUNDLED_MONO.to_string(), "Scanned Mono".to_string()],
            "the picker uses the families the worker already probed"
        );
        t.install_system_fonts(SystemFonts {
            faces: Vec::new(),
            families: Vec::new(),
        });
        assert_eq!(t.generation(), g0 + 1, "a second install is a no-op");
    }

    #[test]
    fn monospace_picker_always_has_a_bundled_choice_and_invalidates_on_change() {
        let mut t = CosmicText::new();
        let families = t.monospace_families();
        assert_eq!(families, vec![BUNDLED_MONO.to_string()]);
        assert!(families.iter().any(|name| name == BUNDLED_MONO));
        assert_eq!(t.monospace_family(), BUNDLED_MONO);
        let alternative = families
            .iter()
            .find(|name| name.as_str() != BUNDLED_MONO)
            .cloned();
        if let Some(alternative) = alternative {
            let generation = t.generation();
            assert!(t.set_monospace_family(&alternative));
            assert_eq!(t.monospace_family(), alternative);
            assert_eq!(t.generation(), generation + 1);
            let metrics = t.metrics(&TextStyle::new(FontFamily::TerminalMono, 15.0));
            assert!(metrics.line_height > 0.0 && metrics.baseline > 0.0);
            let mut atlas = GlyphAtlas::new(256);
            assert!(
                !t.shape(
                    "terminal",
                    &TextStyle::new(FontFamily::TerminalMono, 15.0),
                    &mut atlas
                )
                .glyphs
                .is_empty()
            );
        }
        assert!(!t.set_monospace_family("missing font family"));
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn bundled_default_and_chrome_ignore_an_installed_same_family_face() {
        let (mut db, bundled_ids, bundled_families) = bundled_database();
        add_mono_fixture(&mut db, BUNDLED_MONO, 1500);
        add_mono_fixture(&mut db, BUNDLED_SANS, 1200);
        // A system-only family is a plausible fallback when installed fonts
        // are enabled. Its deliberately different metrics must not affect the
        // bundled default terminal family.
        add_mono_fixture(&mut db, "Unrelated Installed Fallback", 1800);
        remove_installed_bundled_family_shadows(&mut db, &bundled_ids, &bundled_families);
        let mut text = cosmic_from_db(db);
        let families = text.monospace_families();
        assert!(families.iter().any(|family| family == BUNDLED_MONO));
        assert!(
            families
                .iter()
                .any(|family| family == "Unrelated Installed Fallback")
        );

        let expected = {
            let mut bundled = CosmicText::new();
            bundled.metrics(&TextStyle::new(FontFamily::TerminalMono, 18.0))
        };
        let terminal = text.metrics(&TextStyle::new(FontFamily::TerminalMono, 18.0));
        assert_eq!(terminal.cell_advance, expected.cell_advance);
        text.layout("chrome", &TextStyle::new(FontFamily::Mono, 18.0));
        let chrome = text.buffer.layout_runs().next().unwrap();
        assert!(
            chrome
                .glyphs
                .iter()
                .all(|glyph| { bundled_ids.contains(&glyph.font_id) })
        );
        text.layout("chrome", &TextStyle::new(FontFamily::Sans, 18.0));
        let sans_chrome = text.buffer.layout_runs().next().unwrap();
        assert!(
            sans_chrome
                .glyphs
                .iter()
                .all(|glyph| bundled_ids.contains(&glyph.font_id))
        );
        text.layout("terminal", &TextStyle::new(FontFamily::TerminalMono, 18.0));
        let terminal = text.buffer.layout_runs().next().unwrap();
        assert!(
            terminal
                .glyphs
                .iter()
                .all(|glyph| bundled_ids.contains(&glyph.font_id))
        );
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn native_catalog_falls_back_to_an_unrelated_installed_mono_face() {
        let (mut db, bundled_ids, bundled_families) = bundled_database();
        add_installed_mono_fixture(
            &mut db,
            "Unrelated Installed Mono",
            include_bytes!("../fonts/TwemojiMozilla.ttf"),
        );
        remove_installed_bundled_family_shadows(&mut db, &bundled_ids, &bundled_families);
        let mut text = cosmic_from_db(db);
        let mut atlas = GlyphAtlas::new(256);
        let style = TextStyle::new(FontFamily::TerminalMono, 24.0);

        // U+1F9D1 (person) is absent from the bundled DejaVu faces and present
        // in the unrelated native-catalog fixture.
        text.layout("\u{1f9d1}", &style);
        let run = text
            .buffer
            .layout_runs()
            .next()
            .expect("shaped fixture glyph");
        assert_eq!(run.glyphs.len(), 1);
        let face = text
            .fonts
            .db()
            .face(run.glyphs[0].font_id)
            .expect("fallback face");
        assert!(
            face.families
                .iter()
                .any(|(name, _)| name == "Unrelated Installed Mono")
        );
        assert!(!bundled_ids.contains(&run.glyphs[0].font_id));
        assert_eq!(text.shape("\u{1f9d1}", &style, &mut atlas).glyphs.len(), 1);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn installed_style_fixtures_select_and_report_their_distinct_advances() {
        let (mut db, _, _) = bundled_database();
        add_mono_fixture(&mut db, "Fixture Mono Narrow", 650);
        add_mono_fixture(&mut db, "Fixture Mono Wide", 1450);
        let mut text = cosmic_from_db(db);
        let families = text.monospace_families();
        for family in ["Fixture Mono Narrow", "Fixture Mono Wide"] {
            assert!(families.iter().any(|candidate| candidate == family));
            assert!(text.set_monospace_family(family));
        }

        let mut advances = Vec::new();
        for family in ["Fixture Mono Narrow", "Fixture Mono Wide"] {
            assert!(text.set_monospace_family(family));
            for bold in [false, true] {
                let mut style = TextStyle::new(FontFamily::TerminalMono, 20.0);
                style.bold = bold;
                let metrics = text.metrics(&style);
                text.layout("MMMM", &style);
                let glyphs = text
                    .buffer
                    .layout_runs()
                    .next()
                    .expect("fixture line")
                    .glyphs
                    .clone();
                assert_eq!(glyphs.len(), 4);
                let face = text
                    .fonts
                    .db()
                    .face(glyphs[0].font_id)
                    .expect("fixture face");
                assert_eq!(
                    face.weight,
                    if bold { Weight::BOLD } else { Weight::NORMAL }
                );
                assert!(face.families.iter().any(|(name, _)| name == family));
                assert!(glyphs.iter().all(|glyph| {
                    glyph.font_id == glyphs[0].font_id
                        && (glyph.w - metrics.cell_advance).abs() < 0.01
                }));

                if !bold {
                    // Exercise the renderer's own metrics path and cell
                    // rounding used to place terminal columns.
                    let grid =
                        crate::grid::GridRenderer::new(&mut text, style.size_px, Rgba::TRANSPARENT);
                    assert_eq!(grid.cell_size().0, metrics.cell_advance.round().max(1.0));
                }
                let mut atlas = GlyphAtlas::new(512);
                let shaped = text.shape("MMMM", &style, &mut atlas);
                assert!((shaped.advance - metrics.cell_advance * 4.0).abs() < 0.05);
                advances.push(metrics.cell_advance);
            }
        }
        assert!((advances[2] - advances[0]).abs() > 4.0);
        assert!((advances[3] - advances[1]).abs() > 4.0);
    }

    #[test]
    fn a_proportional_sibling_is_not_accepted_as_a_terminal_face() {
        let mut text = CosmicText::new();
        assert!(!text.usable_terminal_face(BUNDLED_SANS));
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn terminal_catalog_resolves_regular_only_and_ignores_proportional_style_siblings() {
        let (mut db, _, _) = bundled_database();
        add_mono_fixture_face(
            &mut db,
            "Fixture Regular Only",
            include_bytes!("../fonts/DejaVuSansMono.ttf"),
            700,
        );
        add_mono_fixture_face(
            &mut db,
            "Fixture Mixed Styles",
            include_bytes!("../fonts/DejaVuSansMono.ttf"),
            700,
        );
        add_fixture_face(
            &mut db,
            "Fixture Mixed Styles",
            include_bytes!("../fonts/DejaVuSans.ttf"),
            700,
            false,
        );
        let styled_ids = db
            .faces()
            .filter(|face| {
                face.families
                    .iter()
                    .any(|(name, _)| name == "Fixture Mixed Styles")
                    && !face.monospaced
            })
            .map(|face| face.id)
            .collect::<Vec<_>>();
        for id in styled_ids {
            let mut info = db.face(id).expect("proportional sibling").clone();
            db.remove_face(id);
            info.weight = Weight::BOLD;
            info.style = Style::Italic;
            db.push_face_info(info);
        }

        let mut text = cosmic_from_db(db);
        assert!(text.usable_terminal_face("Fixture Regular Only"));
        assert!(text.usable_terminal_face("Fixture Mixed Styles"));
        for (family, bold) in [
            ("Fixture Regular Only", true),
            ("Fixture Mixed Styles", true),
        ] {
            text.mono_family = family.to_string();
            let (weight, style) = text
                .terminal_face_style(family, bold, false)
                .expect("same-family fixed-pitch regular fallback");
            assert_eq!(weight, Weight::NORMAL);
            assert_eq!(style, Style::Normal);
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn terminal_catalog_validates_cells_independently_of_contextual_ligatures() {
        let (mut db, _, _) = bundled_database();
        add_mono_fixture_face(
            &mut db,
            "Fixture Contextual Ligature",
            include_bytes!("../fonts/DejaVuSans.ttf"),
            700,
        );
        let mut text = cosmic_from_db(db);
        text.mono_family = "Fixture Contextual Ligature".to_string();

        text.layout("fi", &TextStyle::new(FontFamily::TerminalMono, 14.0));
        let ligature_glyph_count = text.buffer.layout_runs().next().unwrap().glyphs.len();
        assert_eq!(
            ligature_glyph_count, 1,
            "fixture must exercise the fi ligature"
        );
        assert!(text.usable_terminal_face("Fixture Contextual Ligature"));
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
        let style = TextStyle::new(FontFamily::TerminalMono, 24.0);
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
