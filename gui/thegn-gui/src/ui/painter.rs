//! The painter: draws into a zone's scratch display list **and** registers
//! its interactive elements in the same pass.
//!
//! Every visible, clickable thing is drawn through [`Painter::interactive`]
//! (directly or via a widget), which pushes a [`Region`] next to the pixels.
//! That is the TUI's hard-won rule — one set of rectangles for painting and
//! hit-testing — and the property test in `ui::tests` checks it.
//!
//! The painter works in **physical** pixels; sizes come from [`Tokens`]
//! (`p.sp(space::MD)`), never from literals. It also owns text placement:
//! centring in a band, eliding to a width (one cached shaping, see
//! [`TextCache`]) and drawing volatile numerals glyph by glyph so a changing
//! digit never shapes a new string.

use thegn_gfx::{DisplayList, GlyphAtlas, QuadInstance, Rect, Rgba, TextStyle, TextSystem};

use super::hit_map::{Region, Spoken};
use super::id::ElementId;
use super::text_cache::TextCache;
use super::tokens::{Elevation, Tokens, Type};
use crate::hit::Hit;
use crate::theme::alpha;

/// What the pointer is doing, as the app reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Interaction {
    /// What the pointer is over.
    pub hover: Hit,
    /// What the primary button went down on and has not yet released.
    pub pressed: Hit,
    /// What owns keyboard focus (drawn with the focus ring).
    pub focus: Hit,
}

/// How an element responds to input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sense {
    /// Clicks and hover reach it; a disabled element is inert and transparent.
    pub enabled: bool,
    /// Keyboard focus can land on it.
    pub focusable: bool,
}

impl Sense {
    /// A normal control.
    pub const CONTROL: Self = Self {
        enabled: true,
        focusable: true,
    };
    /// A hit area that is not a tab stop (a row background, a pane body).
    pub const AREA: Self = Self {
        enabled: true,
        focusable: false,
    };

    /// The same, disabled.
    pub const fn disabled(self) -> Self {
        Self {
            enabled: false,
            ..self
        }
    }
}

/// What an interactive element looks like right now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Response {
    /// The element.
    pub id: ElementId,
    /// Its painted rectangle.
    pub rect: Rect,
    /// The pointer is over it.
    pub hovered: bool,
    /// The primary button is held on it.
    pub pressed: bool,
    /// It owns keyboard focus.
    pub focused: bool,
    /// It accepts input.
    pub enabled: bool,
}

/// One text run as drawn, kept when a trace is on (goldens, tests).
#[derive(Clone, Debug, PartialEq)]
pub struct TextRun {
    /// The text as drawn (after eliding).
    pub text: String,
    /// Pen x.
    pub x: f32,
    /// Band top.
    pub y: f32,
    /// Colour.
    pub color: Rgba,
    /// The width it was cut to, when drawn with `text_fit`.
    pub fit: Option<f32>,
    /// The advance actually drawn.
    pub w: f32,
    /// The band it was centred in.
    pub band_h: f32,
    /// The text style's line height: what the glyphs occupy vertically.
    pub line_h: f32,
}

impl TextRun {
    /// The rectangle the glyphs occupy: from the pen, one advance wide, one
    /// line tall, centred vertically in the band it was drawn in. A run
    /// taller than its band spills out of both ends equally — which is the
    /// point of asking: the geometry guard compares these, not the bands.
    pub fn ink(&self) -> Rect {
        Rect::new(
            self.x,
            self.y + (self.band_h - self.line_h) / 2.0,
            self.w,
            self.line_h,
        )
    }
}

/// Draws into a zone's scratch list and registers its hit regions.
pub struct Painter<'a> {
    pub(crate) cache: &'a mut TextCache,
    pub(crate) text: &'a mut dyn TextSystem,
    pub(crate) atlas: &'a mut GlyphAtlas,
    pub(crate) list: &'a mut DisplayList,
    pub(crate) regions: &'a mut Vec<Region>,
    pub(crate) trace: Option<&'a mut Vec<TextRun>>,
    /// Where region names are recorded (`None`: nobody is listening).
    names: Option<&'a mut Vec<Spoken>>,
    /// Every text run drawn, for zones whose content is read, not operated.
    transcript: Option<&'a mut Vec<TextRun>>,
    tokens: &'a Tokens,
    ix: &'a Interaction,
    zone: u32,
    /// Regions are never grown past this (the zone's clip).
    bounds: Option<Rect>,
    /// The share of every colour's alpha that is drawn (`1.0`: all of it).
    /// A list draws its quads before its glyphs, so content cannot be dimmed
    /// by a veil drawn over it; it is drawn dimmer instead.
    dim: f32,
    /// A scrolling viewport: while set, anything above its top edge (or
    /// wholly below its bottom) is not drawn and registers no region. A list
    /// draws quads before glyphs, so scrolled content cannot be hidden by
    /// painting a header over it; it is skipped instead, whole rows at a time.
    /// The zone must clip to the viewport's bottom edge itself.
    cull: Option<Rect>,
}

impl<'a> Painter<'a> {
    /// A painter for `zone`, drawing into `list` and registering into `regions`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        zone: u32,
        tokens: &'a Tokens,
        ix: &'a Interaction,
        cache: &'a mut TextCache,
        text: &'a mut dyn TextSystem,
        atlas: &'a mut GlyphAtlas,
        list: &'a mut DisplayList,
        regions: &'a mut Vec<Region>,
        bounds: Option<Rect>,
    ) -> Self {
        Self {
            cache,
            text,
            atlas,
            list,
            regions,
            trace: None,
            names: None,
            transcript: None,
            tokens,
            ix,
            zone,
            bounds,
            dim: 1.0,
            cull: None,
        }
    }

    /// Bound (or, with `None`, stop bounding) the regions registered from here
    /// on. A zone's clip is a screen-space scissor, but a zone that scrolls by
    /// transform registers its regions in scroll space, where the clip is not
    /// their frame: such a zone sets `None` so that a row far down its content
    /// is not intersected with the unscrolled viewport down to nothing. Scroll
    /// offsets are not build inputs, so bounds that moved with them would break
    /// memoisation.
    pub fn set_bounds(&mut self, bounds: Option<Rect>) {
        self.bounds = bounds;
    }

    /// Draw only what lies wholly inside `viewport` (vertically) from here on;
    /// `None` draws everything again. Regions registered meanwhile are
    /// skipped when outside it.
    pub fn set_cull(&mut self, viewport: Option<Rect>) {
        self.cull = viewport;
    }

    /// Whether `r` is outside the scrolling viewport (and so not drawn): above
    /// its top edge at all (the header is there), or wholly below its bottom
    /// (a row crossing the bottom is drawn and cut by the zone's own clip).
    fn culled(&self, r: Rect) -> bool {
        self.cull
            .is_some_and(|c| r.y < c.y - 0.5 || r.y >= c.y + c.h)
    }

    /// Draw everything from here on with its alpha scaled by `share` (clamped
    /// to `0..=1`): stale data shows, dimmed. `1.0` restores normal drawing.
    pub fn set_dim(&mut self, share: f32) {
        self.dim = share.clamp(0.0, 1.0);
    }

    /// `c` as it is drawn now: its alpha scaled by the current dim.
    fn tint(&self, c: Rgba) -> Rgba {
        if self.dim >= 1.0 {
            c
        } else {
            c.with_alpha(c.0[3] * self.dim)
        }
    }

    /// Record every text run (tests, goldens).
    pub fn with_trace(mut self, trace: Option<&'a mut Vec<TextRun>>) -> Self {
        self.trace = trace;
        self
    }

    /// Record the spoken name of every region that gets one (accessibility).
    pub fn with_names(mut self, names: Option<&'a mut Vec<Spoken>>) -> Self {
        self.names = names;
        self
    }

    /// Keep every text run drawn (a read-only zone's content, for a reader).
    pub fn with_transcript(mut self, transcript: Option<&'a mut Vec<TextRun>>) -> Self {
        self.transcript = transcript;
        self
    }

    /// Give region `id` the name a screen reader speaks: the visible text of
    /// the control, so the two cannot drift. Free when nobody listens.
    pub fn name(&mut self, id: ElementId, text: &str) {
        if let Some(names) = &mut self.names {
            names.push(Spoken {
                id,
                name: text.into(),
                checked: None,
            });
        }
    }

    /// Record that switch `id` is on or off.
    pub fn checked(&mut self, id: ElementId, on: bool) {
        if let Some(names) = &mut self.names {
            match names.iter_mut().rev().find(|s| s.id == id) {
                Some(s) => s.checked = Some(on),
                None => names.push(Spoken {
                    id,
                    name: "".into(),
                    checked: Some(on),
                }),
            }
        }
    }

    // ---- tokens ---------------------------------------------------------------

    /// The tokens in force.
    pub fn tokens(&self) -> &'a Tokens {
        self.tokens
    }

    /// The colour roles.
    pub fn roles(&self) -> &'a super::tokens::Roles {
        &self.tokens.roles
    }

    /// A size token in physical px.
    pub fn px(&self, logical: f32) -> f32 {
        self.tokens.px(logical)
    }

    /// A spacing token in physical px.
    pub fn sp(&self, logical: f32) -> f32 {
        self.tokens.sp(logical)
    }

    /// A hairline in physical px.
    pub fn hair(&self) -> f32 {
        self.tokens.hair()
    }

    /// A type step's style.
    pub fn style(&self, t: Type) -> TextStyle {
        self.tokens.style(t)
    }

    /// A type step's style in bold.
    pub fn bold(&self, t: Type) -> TextStyle {
        self.tokens.style_bold(t)
    }

    /// A type step's line height.
    pub fn line(&self, t: Type) -> f32 {
        self.tokens.line(t)
    }

    /// An element id in this painter's zone.
    pub fn id<K: std::hash::Hash + ?Sized>(&self, key: &K) -> ElementId {
        ElementId::new(self.zone, key)
    }

    /// The interaction state.
    pub fn interaction(&self) -> &Interaction {
        self.ix
    }

    // ---- shapes ---------------------------------------------------------------

    /// A solid rectangle.
    pub fn fill(&mut self, r: Rect, color: Rgba) {
        let color = self.tint(color);
        if !r.is_empty() && color.0[3] > 0.0 && !self.culled(r) {
            self.list.push_quad(QuadInstance::solid(r, color));
        }
    }

    /// A rounded rectangle; `radius_logical` is a token ([`radius`]), clamped
    /// to half the short side so [`radius::FULL`] is a pill.
    pub fn rounded(&mut self, r: Rect, fill: Rgba, radius_logical: f32) {
        self.rquad(r, fill, Rgba::TRANSPARENT, 0.0, radius_logical);
    }

    /// A rounded rectangle with an outline of `border_w` physical px.
    pub fn rquad(&mut self, r: Rect, fill: Rgba, border: Rgba, border_w: f32, radius_logical: f32) {
        if r.is_empty() || self.culled(r) {
            return;
        }
        let (fill, border) = (self.tint(fill), self.tint(border));
        let rad = (radius_logical * self.tokens.scale)
            .min(r.w.min(r.h) / 2.0)
            .round();
        self.list
            .push_quad(QuadInstance::new(r, fill, border, border_w, rad));
    }

    /// A hairline outline.
    pub fn outline(&mut self, r: Rect, color: Rgba, radius_logical: f32) {
        let bw = self.hair();
        self.rquad(r, Rgba::TRANSPARENT, color, bw, radius_logical);
    }

    /// A horizontal hairline across `[x, x + w)` at `y`.
    pub fn hline(&mut self, x: f32, y: f32, w: f32, color: Rgba) {
        let h = self.hair();
        self.fill(Rect::new(x, y, w, h), color);
    }

    /// A vertical hairline down `[y, y + h)` at `x`.
    pub fn vline(&mut self, x: f32, y: f32, h: f32, color: Rgba) {
        let w = self.hair();
        self.fill(Rect::new(x, y, w, h), color);
    }

    /// A filled circle of diameter `d` centred on `(cx, cy)`.
    pub fn dot(&mut self, cx: f32, cy: f32, d: f32, color: Rgba) {
        let d = d.round().max(2.0);
        if self.culled(Rect::new(cx - d / 2.0, cy - d / 2.0, d, d)) {
            return;
        }
        let color = self.tint(color);
        self.list.push_quad(QuadInstance::new(
            Rect::new((cx - d / 2.0).round(), (cy - d / 2.0).round(), d, d),
            color,
            Rgba::TRANSPARENT,
            0.0,
            d / 2.0,
        ));
    }

    /// A hollow circle.
    pub fn ring(&mut self, cx: f32, cy: f32, d: f32, color: Rgba) {
        let d = d.round().max(2.0);
        if self.culled(Rect::new(cx - d / 2.0, cy - d / 2.0, d, d)) {
            return;
        }
        let bw = self.hair();
        let color = self.tint(color);
        self.list.push_quad(QuadInstance::new(
            Rect::new((cx - d / 2.0).round(), (cy - d / 2.0).round(), d, d),
            Rgba::TRANSPARENT,
            color,
            bw,
            d / 2.0,
        ));
    }

    /// A quad with a physical-px radius, clamped to half the short side.
    fn quad_phys(&mut self, r: Rect, fill: Rgba, border: Rgba, border_w: f32, radius_px: f32) {
        if !r.is_empty() && !self.culled(r) {
            let (fill, border) = (self.tint(fill), self.tint(border));
            self.list.push_quad(QuadInstance::new(
                r,
                fill,
                border,
                border_w,
                radius_px.min(r.w.min(r.h) / 2.0).round(),
            ));
        }
    }

    /// A soft drop shadow under `r` at an elevation: one analytic Gaussian
    /// quad (the renderer evaluates the blur in the fragment shader).
    pub fn shadow(&mut self, r: Rect, radius_logical: f32, e: Elevation) {
        if e.alpha <= 0.0 || r.is_empty() {
            return;
        }
        let sigma = self.px(e.blur) / 2.0;
        let colour = alpha(self.roles().scrim, e.alpha);
        self.list.push_quad(QuadInstance::shadow(
            r,
            [0.0, self.px(e.dy)],
            sigma,
            radius_logical * self.tokens.scale,
            colour,
        ));
    }

    /// The focus ring: an outline just outside `r`.
    pub fn focus_ring(&mut self, r: Rect, radius_logical: f32) {
        let w = self.tokens.focus_w();
        let outer = Rect::new(r.x - w, r.y - w, r.w + 2.0 * w, r.h + 2.0 * w);
        let ring = self.roles().focus_ring;
        self.quad_phys(
            outer,
            Rgba::TRANSPARENT,
            ring,
            w,
            radius_logical * self.tokens.scale + w,
        );
    }

    // ---- text -----------------------------------------------------------------

    /// The advance of `s`.
    pub fn measure(&mut self, s: &str, style: &TextStyle) -> f32 {
        self.cache.get(self.text, self.atlas, s, style).advance
    }

    /// Keep a drawn run when a trace or transcript is listening. `geom` is
    /// `(advance, band height, line height)`.
    ///
    /// `s` is the full text; `drawn` is what the pixels show after eliding.
    /// The trace (goldens, the recording projection) keeps `drawn`; the
    /// transcript (accessible names) keeps `s`, so a screen reader never gets
    /// "new …" for a long title.
    fn record(
        &mut self,
        (s, drawn): (&str, &str),
        x: f32,
        y: f32,
        color: Rgba,
        fit: Option<f32>,
        geom: [f32; 3],
    ) {
        if self.trace.is_none() && self.transcript.is_none() {
            return;
        }
        let run = |s: &str| TextRun {
            text: s.to_string(),
            x: x.round(),
            y,
            color,
            fit,
            w: geom[0],
            band_h: geom[1],
            line_h: geom[2],
        };
        if let Some(t) = self.trace.as_deref_mut() {
            t.push(run(drawn));
        }
        if let Some(t) = self.transcript.as_deref_mut() {
            t.push(run(s));
        }
    }

    /// The baseline for `style` centred in `[y, y + h)`, and its line height.
    fn baseline(&mut self, style: &TextStyle, y: f32, h: f32) -> (f32, f32) {
        let m = self.cache.metrics(self.text, style);
        (
            (y + (h - m.line_height) / 2.0 + m.baseline).round(),
            m.line_height,
        )
    }

    /// `s` vertically centred in the band `[y, y + h)`; returns its advance.
    pub fn text(&mut self, s: &str, style: &TextStyle, x: f32, y: f32, h: f32, color: Rgba) -> f32 {
        if s.is_empty() {
            return 0.0;
        }
        if self.culled(Rect::new(x, y, 1.0, h)) {
            return self.cache.get(self.text, self.atlas, s, style).advance;
        }
        let (base, line) = self.baseline(style, y, h);
        let color_t = self.tint(color);
        let shaped = self.cache.get(self.text, self.atlas, s, style);
        for g in shaped.instances(x.round(), base, color_t) {
            self.list.push_glyph(g);
        }
        let adv = shaped.advance;
        self.record((s, s), x, y, color, None, [adv, h, line]);
        adv
    }

    /// Like [`Self::text`], cut with an ellipsis to `max_w`; returns the
    /// advance actually drawn.
    #[allow(clippy::too_many_arguments)]
    pub fn text_fit(
        &mut self,
        s: &str,
        style: &TextStyle,
        x: f32,
        y: f32,
        h: f32,
        max_w: f32,
        color: Rgba,
    ) -> f32 {
        if max_w <= 0.0 || s.is_empty() {
            return 0.0;
        }
        if self.culled(Rect::new(x, y, 1.0, h)) {
            return self
                .cache
                .fit(self.text, self.atlas, s, style, max_w)
                .advance;
        }
        let (base, line) = self.baseline(style, y, h);
        let color_t = self.tint(color);
        let wants_trace = self.trace.is_some() || self.transcript.is_some();
        let (shaped, fitted) = if wants_trace {
            self.cache
                .fit_with_display(self.text, self.atlas, s, style, max_w)
        } else {
            (
                self.cache.fit(self.text, self.atlas, s, style, max_w),
                String::new(),
            )
        };
        for g in shaped.instances(x.round(), base, color_t) {
            self.list.push_glyph(g);
        }
        let adv = shaped.advance;
        self.record((s, &fitted), x, y, color, Some(max_w), [adv, h, line]);
        adv
    }

    /// `s` right-aligned to `right`.
    pub fn text_right(
        &mut self,
        s: &str,
        style: &TextStyle,
        right: f32,
        y: f32,
        h: f32,
        color: Rgba,
    ) -> f32 {
        let w = self.measure(s, style);
        self.text(s, style, right - w, y, h, color);
        w
    }

    /// `s` centred in `[x, x + w)`, cut to the width.
    #[allow(clippy::too_many_arguments)]
    pub fn text_center(
        &mut self,
        s: &str,
        style: &TextStyle,
        x: f32,
        w: f32,
        y: f32,
        h: f32,
        color: Rgba,
    ) {
        let tw = self.measure(s, style).min(w);
        self.text_fit(s, style, x + ((w - tw) / 2.0).round(), y, h, w, color);
    }

    /// Volatile numerals: drawn glyph by glyph from the per-character cache,
    /// so a changed digit shapes nothing new and `s` may live in a reused
    /// buffer. Returns the advance.
    pub fn text_glyphs(
        &mut self,
        s: &str,
        style: &TextStyle,
        x: f32,
        y: f32,
        h: f32,
        color: Rgba,
    ) -> f32 {
        if s.is_empty() {
            return 0.0;
        }
        if self.culled(Rect::new(x, y, 1.0, h)) {
            return self.measure_glyphs(s, style);
        }
        let (base, line) = self.baseline(style, y, h);
        let color_t = self.tint(color);
        let mut pen = x.round();
        for c in s.chars() {
            let g = self.cache.glyph(self.text, self.atlas, c, style);
            for inst in g.instances(pen, base, color_t) {
                self.list.push_glyph(inst);
            }
            pen += g.advance;
        }
        let adv = pen - x.round();
        self.record((s, s), x, y, color, None, [adv, h, line]);
        adv
    }

    /// The advance of `s` drawn by [`Self::text_glyphs`].
    pub fn measure_glyphs(&mut self, s: &str, style: &TextStyle) -> f32 {
        s.chars()
            .map(|c| self.cache.glyph(self.text, self.atlas, c, style).advance)
            .sum()
    }

    /// Greedy word wrap of `s` to `max_w`, at most `max_lines` lines (the
    /// last elided). Words longer than a line are elided, never split.
    pub fn wrap(
        &mut self,
        s: &str,
        style: &TextStyle,
        max_w: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let mut cur = String::new();
        for word in s.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if cur.is_empty() || self.measure(&cand, style) <= max_w {
                cur = cand;
            } else {
                lines.push(std::mem::replace(&mut cur, word.to_string()));
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        if lines.len() > max_lines && max_lines > 0 {
            let rest = lines.split_off(max_lines - 1).join(" ");
            lines.push(rest);
        }
        lines
    }

    // ---- interaction ----------------------------------------------------------

    /// Whether the pointer is over `hit`.
    pub fn is_hover(&self, hit: Hit) -> bool {
        self.ix.hover == hit && hit != Hit::None
    }

    /// Whether the primary button is held on `hit`.
    pub fn is_pressed(&self, hit: Hit) -> bool {
        self.ix.pressed == hit && hit != Hit::None && self.is_hover(hit)
    }

    /// Register `rect` as an interactive element and report how it should
    /// look. A region smaller than the minimum hit target grows to it around
    /// its centre (but never past this zone's bounds), so a 20 px icon is a
    /// 24 px target.
    pub fn interactive(&mut self, id: ElementId, rect: Rect, hit: Hit, sense: Sense) -> Response {
        if self.culled(rect) {
            // Scrolled out: nothing to click, nothing to focus.
            return Response {
                id,
                rect,
                hovered: false,
                pressed: false,
                focused: false,
                enabled: false,
            };
        }
        let min = self.tokens.min_hit();
        let mut hit_rect = rect;
        if hit_rect.w < min {
            let d = min - hit_rect.w;
            hit_rect.x -= (d / 2.0).floor();
            hit_rect.w = min;
        }
        if hit_rect.h < min {
            let d = min - hit_rect.h;
            hit_rect.y -= (d / 2.0).floor();
            hit_rect.h = min;
        }
        if let Some(b) = self.bounds {
            hit_rect = crate::layout::intersect(hit_rect, b);
        }
        self.regions.push(Region {
            id,
            rect: hit_rect,
            hit,
            enabled: sense.enabled,
            focusable: sense.focusable,
        });
        let hovered = sense.enabled && self.is_hover(hit);
        let focused = sense.enabled && sense.focusable && self.ix.focus == hit && hit != Hit::None;
        Response {
            id,
            rect,
            hovered,
            pressed: hovered && self.is_pressed(hit),
            focused,
            enabled: sense.enabled,
        }
    }

    /// Register a hit area exactly (a background, a pane body): no growth.
    pub fn area(&mut self, id: ElementId, rect: Rect, hit: Hit) -> Response {
        if self.culled(rect) {
            return Response {
                id,
                rect,
                hovered: false,
                pressed: false,
                focused: false,
                enabled: false,
            };
        }
        self.regions.push(Region {
            id,
            rect,
            hit,
            enabled: true,
            focusable: false,
        });
        let hovered = self.is_hover(hit);
        Response {
            id,
            rect,
            hovered,
            pressed: hovered && self.is_pressed(hit),
            focused: false,
            enabled: true,
        }
    }

    // ---- composites ----------------------------------------------------------

    /// The wash a control gets for its state, drawn over its own rectangle.
    pub fn state_wash(&mut self, r: &Response, radius_logical: f32) {
        let roles = self.roles();
        let wash = if !r.enabled {
            return;
        } else if r.pressed {
            roles.pressed
        } else if r.hovered {
            roles.hover
        } else {
            return;
        };
        self.rounded(r.rect, wash, radius_logical);
    }

    /// The colour of a control's content for its state: `base` normally,
    /// brighter on hover or press, the disabled colour when inert.
    pub fn content_color(&self, r: &Response, base: Rgba) -> Rgba {
        if !r.enabled {
            self.roles().text_off
        } else if r.hovered || r.pressed {
            self.roles().text
        } else {
            base
        }
    }
}
