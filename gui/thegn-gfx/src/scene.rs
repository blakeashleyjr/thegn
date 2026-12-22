//! The retained scene: one display list per zone and per pane.
//!
//! Everything here is plain CPU data — no GPU types — so it can be built,
//! diffed and golden-tested without an adapter. The [`crate::Renderer`] owns a
//! persistent GPU buffer set per list and uploads only what changed:
//!
//! - a list whose [`DisplayList::generation`] is unchanged since the last
//!   upload costs no CPU rebuild and no buffer write at all;
//! - a list that was edited in place records the dirty instance ranges —
//!   **several per channel**, coalesced when close — and only those byte
//!   ranges are written (`queue.write_buffer` on a sub-range);
//! - a list that outgrew its GPU buffer is reallocated and written whole;
//! - moving, scrolling, fading or ring-rotating a list changes its
//!   [`ListUniform`], one small uniform write and **no instance upload**.
//!
//! # Two instance families
//!
//! - **Free instances** ([`QuadInstance`], [`GlyphInstance`], 64 bytes): any
//!   rectangle or atlas glyph at any float position. Chrome and proportional
//!   UI text use these.
//! - **Cell instances** ([`CellQuad`], [`CellGlyph`], 16 bytes): addressed by
//!   (column, row slot) of a [`GridGeometry`] and drawn at
//!   `translate + cell * (col, row)`. The terminal grid uses these: they are
//!   a quarter of the size, and because they are pane-local the pane can move
//!   (splitter drag) with a uniform write, and scroll with a row-offset
//!   write (see [`crate::grid`]).
//!
//! Draw order inside a list: free quads, cell backgrounds, cell selection,
//! cell decorations, free glyphs, cell glyphs.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

/// A colour as four `0.0..=1.0` channels, **sRGB-encoded, straight alpha**.
///
/// The renderer decodes to linear light, blends there on an sRGB target, and
/// premultiplies in the shader.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Rgba(pub [f32; 4]);

impl Rgba {
    /// Fully transparent.
    pub const TRANSPARENT: Self = Self([0.0; 4]);

    /// From 8-bit sRGB channels and full opacity.
    pub const fn rgb8(r: u8, g: u8, b: u8) -> Self {
        Self([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
    }

    /// From 8-bit sRGB channels and an 8-bit alpha.
    pub const fn rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self([
            r as f32 / 255.0,
            g as f32 / 255.0,
            b as f32 / 255.0,
            a as f32 / 255.0,
        ])
    }

    /// True when the colour contributes nothing.
    pub fn is_transparent(self) -> bool {
        self.0[3] <= 0.0
    }

    /// The same colour with alpha `a`.
    pub fn with_alpha(self, a: f32) -> Self {
        Self([self.0[0], self.0[1], self.0[2], a])
    }

    /// Pack to `r | g << 8 | b << 16 | a << 24` (8 bits per channel).
    pub fn pack(self) -> u32 {
        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
        q(self.0[0]) | q(self.0[1]) << 8 | q(self.0[2]) << 16 | q(self.0[3]) << 24
    }

    /// Inverse of [`Self::pack`].
    pub fn unpack(v: u32) -> Self {
        let c = |shift: u32| ((v >> shift) & 0xff) as f32 / 255.0;
        Self([c(0), c(8), c(16), c(24)])
    }

    /// `self` blended toward `other` by `t` (`0` = self), in encoded space
    /// (what terminals do for "dim"); alpha is taken from `self`.
    pub fn mix(self, other: Self, t: f32) -> Self {
        let m = |i: usize| self.0[i] + (other.0[i] - self.0[i]) * t;
        Self([m(0), m(1), m(2), self.0[3]])
    }

    /// Relative luminance of the (sRGB-decoded) colour, `0.0..=1.0`.
    pub fn luminance(self) -> f32 {
        let lin = |c: f32| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(self.0[0]) + 0.7152 * lin(self.0[1]) + 0.0722 * lin(self.0[2])
    }
}

/// An axis-aligned rectangle in **physical pixels**, origin top-left.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width (`<= 0` means empty).
    pub w: f32,
    /// Height (`<= 0` means empty).
    pub h: f32,
}

impl Rect {
    /// Construct a rect.
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// True when the rect covers no area.
    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }

    /// Grow by `d` on every side (shrink when negative).
    pub fn inflate(&self, d: f32) -> Self {
        Self::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }

    /// Move by `(dx, dy)`.
    pub fn translated(&self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

/// [`QuadInstance`] style: a plain rounded rectangle.
pub const QUAD_PLAIN: u32 = 0;
/// [`QuadInstance`] style: a soft shadow (analytic Gaussian of a rounded rect).
pub const QUAD_SHADOW: u32 = 1;
/// Style: a curly (sine) underline stroke.
pub const QUAD_CURLY: u32 = 2;
/// Style: a dotted stroke.
pub const QUAD_DOTTED: u32 = 3;
/// Style: a dashed stroke.
pub const QUAD_DASHED: u32 = 4;
/// Style: a double stroke (two bars in a rect three bars tall).
pub const QUAD_DOUBLE: u32 = 5;

/// One rounded-rectangle instance (the quad pipeline's per-instance vertex).
///
/// A zeroed instance has an empty rect and is discarded by the GPU.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct QuadInstance {
    /// `x, y, w, h` in physical pixels.
    pub rect: [f32; 4],
    /// Fill colour.
    pub fill: Rgba,
    /// Border colour (drawn inside the rect).
    pub border: Rgba,
    /// `border_width, corner_radius, extra, style` — see the constructors.
    pub params: [f32; 4],
}

impl QuadInstance {
    /// A filled rect with optional rounded corners and an inset border.
    pub fn new(rect: Rect, fill: Rgba, border: Rgba, border_width: f32, radius: f32) -> Self {
        Self {
            rect: [rect.x, rect.y, rect.w, rect.h],
            fill,
            border,
            params: [border_width, radius, 0.0, QUAD_PLAIN as f32],
        }
    }

    /// A plain filled rect.
    pub fn solid(rect: Rect, fill: Rgba) -> Self {
        Self::new(rect, fill, Rgba::TRANSPARENT, 0.0, 0.0)
    }

    /// A soft drop shadow of `caster` (a rounded rect of corner `radius`),
    /// shifted by `offset`, Gaussian-blurred with standard deviation
    /// `sigma`: ONE quad, evaluated analytically in the fragment shader
    /// (no blur pass). The drawn rect is the caster grown by `3σ`, where the
    /// shadow has faded to nothing.
    pub fn shadow(caster: Rect, offset: [f32; 2], sigma: f32, radius: f32, color: Rgba) -> Self {
        let rect = caster.translated(offset[0], offset[1]).inflate(3.0 * sigma);
        Self {
            rect: [rect.x, rect.y, rect.w, rect.h],
            fill: color,
            border: Rgba::TRANSPARENT,
            params: [0.0, radius, sigma, QUAD_SHADOW as f32],
        }
    }

    /// A stroke pattern ([`QUAD_CURLY`], [`QUAD_DOTTED`], [`QUAD_DASHED`],
    /// [`QUAD_DOUBLE`]) of `period` pixels along the rect's width.
    pub fn pattern(rect: Rect, color: Rgba, style: u32, period: f32) -> Self {
        Self {
            rect: [rect.x, rect.y, rect.w, rect.h],
            fill: color,
            border: Rgba::TRANSPARENT,
            params: [0.0, 0.0, period, style as f32],
        }
    }

    /// True when this instance draws nothing (an empty slot).
    pub fn is_empty(&self) -> bool {
        self.rect[2] <= 0.0 || self.rect[3] <= 0.0
    }
}

/// Which atlas page a glyph samples.
pub const GLYPH_KIND_MASK: u32 = 0;
/// A colour (emoji) glyph: sampled from the RGBA page, not tinted.
pub const GLYPH_KIND_COLOR: u32 = 1;
/// `kind[1]` flag: the mask is an exact coverage (procedural box drawing,
/// shades) and must not get the text contrast curve.
pub const GLYPH_FLAG_RAW: u32 = 1;
/// `kind[1]` flag: the text is lighter than what it is drawn on, so the
/// contrast curve thins its coverage (see `coverage_exponent` in common.wgsl).
pub const GLYPH_FLAG_LIGHT: u32 = 2;

/// One atlas-glyph instance (the glyph pipeline's per-instance vertex).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GlyphInstance {
    /// Destination `x, y, w, h` in physical pixels (integer-aligned).
    pub rect: [f32; 4],
    /// Source `x, y, w, h` in atlas texels.
    pub uv: [f32; 4],
    /// Tint for mask glyphs; ignored for colour glyphs except its alpha.
    pub color: Rgba,
    /// [`GLYPH_KIND_MASK`] or [`GLYPH_KIND_COLOR`], then [`GLYPH_FLAG_RAW`] / [`GLYPH_FLAG_LIGHT`]
    /// flags, then padding.
    pub kind: [u32; 4],
}

impl GlyphInstance {
    /// True when this instance draws nothing (an empty slot).
    pub fn is_empty(&self) -> bool {
        self.rect[2] <= 0.0 || self.rect[3] <= 0.0
    }
}

/// [`CellQuad`] style: a solid rectangle.
pub const CELL_SOLID: u8 = 0;
/// Style: a curly underline.
pub const CELL_CURLY: u8 = 1;
/// Style: a dotted underline.
pub const CELL_DOTTED: u8 = 2;
/// Style: a dashed underline.
pub const CELL_DASHED: u8 = 3;
/// Style: a double underline.
pub const CELL_DOUBLE: u8 = 4;
/// Style: an inset border (hollow cursor); `param` is the border width.
pub const CELL_BORDER: u8 = 5;

/// A rectangle addressed in grid cells, 16 bytes. Position is
/// `col * cell.w + dx`, `row * cell.h + dy`; size is `w` (0 = `span` cells)
/// by `h` (0 = one cell height). `span == 0 && w == 0` is an empty slot.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CellQuad {
    cell: u32,
    geom: u32,
    shape: u32,
    /// Straight-alpha sRGB, packed `r | g << 8 | b << 16 | a << 24`.
    pub color: u32,
}

impl CellQuad {
    /// Build one. `slot` is the physical row slot (see [`GridGeometry`]).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        col: u16,
        slot: u16,
        span: u16,
        dx: u8,
        dy: u8,
        w: u8,
        h: u8,
        style: u8,
        param: u8,
        color: Rgba,
    ) -> Self {
        Self {
            cell: u32::from(col) | u32::from(slot) << 16,
            geom: u32::from(span) | u32::from(dx) << 16 | u32::from(dy) << 24,
            shape: u32::from(w)
                | u32::from(h) << 8
                | u32::from(style) << 16
                | u32::from(param) << 24,
            color: color.pack(),
        }
    }

    /// A background run: `span` whole cells.
    pub fn run(col: u16, slot: u16, span: u16, color: Rgba) -> Self {
        Self::new(col, slot, span, 0, 0, 0, 0, CELL_SOLID, 0, color)
    }

    /// Column.
    pub fn col(&self) -> u16 {
        self.cell as u16
    }
    /// Physical row slot.
    pub fn slot(&self) -> u16 {
        (self.cell >> 16) as u16
    }
    /// Width in cells (when [`Self::w`] is 0).
    pub fn span(&self) -> u16 {
        self.geom as u16
    }
    /// X offset inside the cell, pixels.
    pub fn dx(&self) -> u8 {
        (self.geom >> 16) as u8
    }
    /// Y offset inside the cell, pixels.
    pub fn dy(&self) -> u8 {
        (self.geom >> 24) as u8
    }
    /// Width in pixels; 0 means `span` cells.
    pub fn w(&self) -> u8 {
        self.shape as u8
    }
    /// Height in pixels; 0 means one cell.
    pub fn h(&self) -> u8 {
        (self.shape >> 8) as u8
    }
    /// Style (`CELL_*`).
    pub fn style(&self) -> u8 {
        (self.shape >> 16) as u8
    }
    /// Style parameter.
    pub fn param(&self) -> u8 {
        (self.shape >> 24) as u8
    }
    /// True when this slot draws nothing.
    pub fn is_empty(&self) -> bool {
        self.span() == 0 && self.w() == 0
    }
}

/// A grid-cell atlas glyph, 16 bytes: the bitmap `w × h` at atlas texel
/// `(ux, uy)`, drawn at `(col * cell.w + dx, slot_row * cell.h + dy)`.
/// Opaque: the colour's alpha byte carries the `CELL_GLYPH_*` flags.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CellGlyph {
    cell: u32,
    bearing: u32,
    uv: u32,
    rgb_flags: u32,
}

/// [`CellGlyph`] flag: sample the colour (emoji) page, untinted.
pub const CELL_GLYPH_COLOR: u8 = 1;
/// [`CellGlyph`] flag: exact coverage, skip the contrast curve. Also means
/// the bearing `dy` is measured from the cell's **top**, not its baseline
/// (procedural masks are cell-sized; see [`CellGlyph::new`]).
pub const CELL_GLYPH_RAW: u8 = 2;
/// [`CellGlyph`] flag: the text is lighter than its background, so the
/// contrast curve thins its coverage. Set from the cell's own fg and bg.
pub const CELL_GLYPH_LIGHT: u8 = 4;

impl CellGlyph {
    /// Build one. `dx` is a signed bearing from the cell's left edge. `dy` is
    /// a signed bearing from the grid's **baseline** (`GridGeometry::baseline`,
    /// negative = above), except when `flags` has [`CELL_GLYPH_RAW`]: then it
    /// is from the cell's top, because a procedural mask is a whole cell and
    /// its offset would overflow an `i8` measured from the baseline at large
    /// font sizes.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        col: u16,
        slot: u16,
        dx: i8,
        dy: i8,
        w: u8,
        h: u8,
        ux: u16,
        uy: u16,
        fg: Rgba,
        flags: u8,
    ) -> Self {
        Self {
            cell: u32::from(col) | u32::from(slot) << 16,
            bearing: u32::from(dx as u8)
                | u32::from(dy as u8) << 8
                | u32::from(w) << 16
                | u32::from(h) << 24,
            uv: u32::from(ux) | u32::from(uy) << 16,
            rgb_flags: (fg.pack() & 0x00ff_ffff) | u32::from(flags) << 24,
        }
    }

    /// Column.
    pub fn col(&self) -> u16 {
        self.cell as u16
    }
    /// Physical row slot.
    pub fn slot(&self) -> u16 {
        (self.cell >> 16) as u16
    }
    /// X bearing, pixels.
    pub fn dx(&self) -> i8 {
        self.bearing as u8 as i8
    }
    /// Y bearing, pixels: from the baseline, or from the cell top for a
    /// [`CELL_GLYPH_RAW`] glyph.
    pub fn dy(&self) -> i8 {
        (self.bearing >> 8) as u8 as i8
    }
    /// Bitmap width.
    pub fn w(&self) -> u8 {
        (self.bearing >> 16) as u8
    }
    /// Bitmap height.
    pub fn h(&self) -> u8 {
        (self.bearing >> 24) as u8
    }
    /// Atlas texel `(x, y)`.
    pub fn uv(&self) -> (u16, u16) {
        (self.uv as u16, (self.uv >> 16) as u16)
    }
    /// Tint (alpha is 1).
    pub fn color(&self) -> Rgba {
        Rgba::unpack(self.rgb_flags | 0xff00_0000)
    }
    /// `CELL_GLYPH_*` flags.
    pub fn flags(&self) -> u8 {
        (self.rgb_flags >> 24) as u8
    }
    /// True when this slot draws nothing.
    pub fn is_empty(&self) -> bool {
        self.w() == 0 || self.h() == 0
    }
}

/// How a list's cell instances map to pixels.
///
/// A cell instance stores a **physical row slot**, not a screen row; the
/// screen row is `(slot + rows - row_offset) % rows`. Scrolling the content
/// up by `n` lines is `row_offset += n` plus rewriting the `n` slots that
/// wrapped to the bottom — rows that merely moved are not touched.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GridGeometry {
    /// Cell size in whole physical pixels.
    pub cell: [f32; 2],
    /// Number of row slots.
    pub rows: u32,
    /// Ring rotation, `0..rows`.
    pub row_offset: u32,
    /// Distance from a cell's top to the text baseline, whole pixels. Atlas
    /// glyph bearings are relative to it.
    pub baseline: f32,
}

impl GridGeometry {
    /// Screen row of physical `slot`.
    pub fn screen_row(&self, slot: u32) -> u32 {
        (slot + self.rows - self.row_offset % self.rows.max(1)) % self.rows.max(1)
    }

    /// Physical slot holding screen row `row`.
    pub fn slot_of(&self, row: u32) -> u32 {
        (row + self.row_offset) % self.rows.max(1)
    }
}

/// The per-list uniform: everything that moves, fades, clips or rotates a
/// list **without touching its instances**. 64 bytes, written to a dynamic-
/// offset uniform (the stride is padded to the device alignment anyway); its
/// layout mirrors `ListUniform` in `shaders/common.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ListUniform {
    /// Offset added to every instance.
    pub translate: [f32; 2],
    /// Multiplies every output alpha (fades).
    pub opacity: f32,
    /// Corner radius of the rounded clip (`0`: a plain rectangle).
    pub clip_radius: f32,
    /// The clip rect `x, y, w, h`; `w <= 0` means no clip.
    pub clip_rect: [f32; 4],
    /// Grid cell size.
    pub cell: [f32; 2],
    /// Grid row slots.
    pub rows: u32,
    /// Grid ring rotation.
    pub row_offset: u32,
    /// Grid text baseline below the cell top, pixels.
    pub baseline: f32,
    /// Pads the struct to the 16-byte multiple WGSL rounds it to.
    pub _pad: [f32; 3],
}

/// Identifies a display list: a chrome zone or a terminal pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ListId {
    /// A chrome zone (sidebar, tabbar, statusbar, …), by caller-chosen number.
    Zone(u32),
    /// A terminal pane, by pane id.
    Pane(u64),
}

/// Dirty instance ranges of one channel: sorted, disjoint, and coalesced
/// when they lie within [`Self::GAP`] instances of each other (an upload
/// call costs more than a few redundant instances). At most
/// [`Self::MAX`] ranges are kept; past that the closest pair is merged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirtyRanges {
    ranges: Vec<Range<usize>>,
}

impl DirtyRanges {
    /// Ranges closer than this many instances merge.
    pub const GAP: usize = 32;
    /// The most ranges kept.
    pub const MAX: usize = 16;

    /// Mark `r` dirty.
    pub fn add(&mut self, r: Range<usize>) {
        if r.is_empty() {
            return;
        }
        let i = self.ranges.partition_point(|x| x.end + Self::GAP < r.start);
        let mut merged = r;
        let mut j = i;
        while j < self.ranges.len() && self.ranges[j].start <= merged.end + Self::GAP {
            merged = merged.start.min(self.ranges[j].start)..merged.end.max(self.ranges[j].end);
            j += 1;
        }
        self.ranges.splice(i..j, [merged]);
        while self.ranges.len() > Self::MAX {
            let k = (1..self.ranges.len())
                .min_by_key(|&k| self.ranges[k].start - self.ranges[k - 1].end)
                .unwrap_or(1);
            let next = self.ranges.remove(k);
            self.ranges[k - 1].end = next.end;
        }
    }

    /// The ranges, ascending.
    pub fn ranges(&self) -> &[Range<usize>] {
        &self.ranges
    }

    /// The smallest single range covering them all.
    pub fn bounds(&self) -> Option<Range<usize>> {
        Some(self.ranges.first()?.start..self.ranges.last()?.end)
    }

    /// Forget every range.
    pub fn clear(&mut self) {
        self.ranges.clear();
    }

    /// True when nothing is dirty.
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }
}

/// A growable array of one instance type with dirty tracking.
#[derive(Clone, Debug)]
pub struct InstanceVec<T> {
    items: Vec<T>,
    dirty: DirtyRanges,
}

impl<T> Default for InstanceVec<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            dirty: DirtyRanges::default(),
        }
    }
}

impl<T: Copy + Default + PartialEq> InstanceVec<T> {
    /// The instances.
    pub fn as_slice(&self) -> &[T] {
        &self.items
    }

    /// Dirty ranges.
    pub fn dirty(&self) -> &DirtyRanges {
        &self.dirty
    }

    fn clear(&mut self) -> bool {
        let changed = !self.items.is_empty() || !self.dirty.is_empty();
        self.items.clear();
        self.dirty.clear();
        changed
    }

    fn push(&mut self, v: T) {
        let i = self.items.len();
        self.items.push(v);
        self.dirty.add(i..i + 1);
    }

    fn append(&mut self, src: &[T]) -> usize {
        let start = self.items.len();
        self.items.extend_from_slice(src);
        self.dirty.add(start..start + src.len());
        start
    }

    fn resize_slots(&mut self, n: usize) -> bool {
        if self.items.len() == n {
            return false;
        }
        let old = self.items.len();
        self.items.resize(n, T::default());
        self.dirty.add(old.min(n)..n);
        true
    }

    fn write(&mut self, start: usize, src: &[T]) -> bool {
        if self.items[start..start + src.len()] == *src {
            return false;
        }
        self.items[start..start + src.len()].copy_from_slice(src);
        self.dirty.add(start..start + src.len());
        true
    }

    fn replace(&mut self, src: &[T]) -> bool {
        if self.items == src {
            return false;
        }
        self.items.clear();
        self.items.extend_from_slice(src);
        self.dirty.clear();
        self.dirty.add(0..src.len());
        true
    }
}

/// The three cell-quad layers, in draw order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellLayer {
    /// Cell backgrounds.
    Back,
    /// Selection and search highlights (above backgrounds, below text).
    Sel,
    /// Underlines, strikeouts, cursor bars (above highlights, below text).
    Front,
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// One retained display list.
#[derive(Clone, Debug)]
pub struct DisplayList {
    /// Painter's order between lists: lower draws first; ties break on id.
    pub z: i32,
    /// Scissor rect in physical pixels; `None` draws unclipped. Not moved
    /// by [`Self::translate`].
    pub clip: Option<Rect>,
    /// Corner radius of `clip` (`0`: plain scissor). Rounds the clip per
    /// fragment, for overlays; costs a uniform write, not an upload.
    pub clip_radius: f32,
    /// Offset added to every instance on the GPU (a per-list uniform), so
    /// scrolling a list moves it without re-uploading its instances.
    /// Changing it does not bump the generation.
    pub translate: [f32; 2],
    /// Multiplies every alpha the list draws; a fade is one uniform write.
    pub opacity: f32,
    /// How the cell instances map to pixels; `None` for lists without any.
    pub grid: Option<GridGeometry>,
    quads: InstanceVec<QuadInstance>,
    glyphs: InstanceVec<GlyphInstance>,
    cell_back: InstanceVec<CellQuad>,
    cell_sel: InstanceVec<CellQuad>,
    cell_front: InstanceVec<CellQuad>,
    cell_glyphs: InstanceVec<CellGlyph>,
    generation: u64,
}

impl Default for DisplayList {
    fn default() -> Self {
        Self {
            z: 0,
            clip: None,
            clip_radius: 0.0,
            translate: [0.0; 2],
            opacity: 1.0,
            grid: None,
            quads: InstanceVec::default(),
            glyphs: InstanceVec::default(),
            cell_back: InstanceVec::default(),
            cell_sel: InstanceVec::default(),
            cell_front: InstanceVec::default(),
            cell_glyphs: InstanceVec::default(),
            // Process-wide, so a list removed and re-created never repeats a
            // generation the upload tracker has already seen.
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl DisplayList {
    fn bump(&mut self) {
        self.generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    }

    /// Changes on every mutation (and is unique across lists); the renderer
    /// compares it with what it last uploaded, so an untouched list is
    /// skipped outright.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The free quad instances, in draw order.
    pub fn quads(&self) -> &[QuadInstance] {
        self.quads.as_slice()
    }

    /// The free glyph instances, in draw order (after the list's quads).
    pub fn glyphs(&self) -> &[GlyphInstance] {
        self.glyphs.as_slice()
    }

    /// The cell quads of `layer`.
    pub fn cell_quads(&self, layer: CellLayer) -> &[CellQuad] {
        self.layer(layer).as_slice()
    }

    /// The cell glyphs.
    pub fn cell_glyphs(&self) -> &[CellGlyph] {
        self.cell_glyphs.as_slice()
    }

    fn layer(&self, l: CellLayer) -> &InstanceVec<CellQuad> {
        match l {
            CellLayer::Back => &self.cell_back,
            CellLayer::Sel => &self.cell_sel,
            CellLayer::Front => &self.cell_front,
        }
    }

    fn layer_mut(&mut self, l: CellLayer) -> &mut InstanceVec<CellQuad> {
        match l {
            CellLayer::Back => &mut self.cell_back,
            CellLayer::Sel => &mut self.cell_sel,
            CellLayer::Front => &mut self.cell_front,
        }
    }

    /// Bounding dirty ranges of the free quads and glyphs (see
    /// [`Self::dirty_ranges`] for the exact, multi-range view).
    pub fn dirty(&self) -> (Option<Range<usize>>, Option<Range<usize>>) {
        (self.quads.dirty.bounds(), self.glyphs.dirty.bounds())
    }

    /// Clear the dirty ranges, returning the bounding ranges. Called by the
    /// renderer after upload.
    pub fn take_dirty(&mut self) -> (Option<Range<usize>>, Option<Range<usize>>) {
        let out = self.dirty();
        self.clear_dirty();
        out
    }

    /// Dirty ranges of one channel (exact: several, coalesced by gap).
    pub fn dirty_ranges(&self, ch: Channel) -> &[Range<usize>] {
        match ch {
            Channel::Quads => self.quads.dirty.ranges(),
            Channel::Glyphs => self.glyphs.dirty.ranges(),
            Channel::CellBack => self.cell_back.dirty.ranges(),
            Channel::CellSel => self.cell_sel.dirty.ranges(),
            Channel::CellFront => self.cell_front.dirty.ranges(),
            Channel::CellGlyphs => self.cell_glyphs.dirty.ranges(),
        }
    }

    /// Instances in `ch`.
    pub fn channel_len(&self, ch: Channel) -> usize {
        match ch {
            Channel::Quads => self.quads.items.len(),
            Channel::Glyphs => self.glyphs.items.len(),
            Channel::CellBack => self.cell_back.items.len(),
            Channel::CellSel => self.cell_sel.items.len(),
            Channel::CellFront => self.cell_front.items.len(),
            Channel::CellGlyphs => self.cell_glyphs.items.len(),
        }
    }

    /// The bytes of `ch`'s instances.
    pub fn channel_bytes(&self, ch: Channel) -> &[u8] {
        match ch {
            Channel::Quads => bytemuck::cast_slice(self.quads.as_slice()),
            Channel::Glyphs => bytemuck::cast_slice(self.glyphs.as_slice()),
            Channel::CellBack => bytemuck::cast_slice(self.cell_back.as_slice()),
            Channel::CellSel => bytemuck::cast_slice(self.cell_sel.as_slice()),
            Channel::CellFront => bytemuck::cast_slice(self.cell_front.as_slice()),
            Channel::CellGlyphs => bytemuck::cast_slice(self.cell_glyphs.as_slice()),
        }
    }

    /// Forget every channel's dirty ranges (the renderer does this after
    /// planning the uploads).
    pub fn clear_dirty(&mut self) {
        self.quads.dirty.clear();
        self.glyphs.dirty.clear();
        self.cell_back.dirty.clear();
        self.cell_sel.dirty.clear();
        self.cell_front.dirty.clear();
        self.cell_glyphs.dirty.clear();
    }

    /// Drop every instance (a full rebuild follows).
    pub fn clear(&mut self) {
        self.quads.clear();
        self.glyphs.clear();
        self.clear_cells();
        self.bump();
    }

    /// Drop the cell instances only.
    pub fn clear_cells(&mut self) {
        self.cell_back.clear();
        self.cell_sel.clear();
        self.cell_front.clear();
        self.cell_glyphs.clear();
        self.bump();
    }

    /// Append a quad.
    pub fn push_quad(&mut self, q: QuadInstance) {
        self.quads.push(q);
        self.bump();
    }

    /// Append a glyph.
    pub fn push_glyph(&mut self, g: GlyphInstance) {
        self.glyphs.push(g);
        self.bump();
    }

    /// Resize both free instance arrays to fixed slot counts, filling new
    /// slots with empty instances. Marks the new slots dirty.
    pub fn reserve_slots(&mut self, quads: usize, glyphs: usize) {
        let a = self.quads.resize_slots(quads);
        let b = self.glyphs.resize_slots(glyphs);
        if a || b {
            self.bump();
        }
    }

    /// Overwrite quads starting at `start` in place; only that range is uploaded.
    ///
    /// # Panics
    /// When the write runs past the reserved slots.
    pub fn write_quads(&mut self, start: usize, src: &[QuadInstance]) {
        if self.quads.write(start, src) {
            self.bump();
        }
    }

    /// Overwrite glyphs starting at `start` in place; only that range is uploaded.
    ///
    /// # Panics
    /// When the write runs past the reserved slots.
    pub fn write_glyphs(&mut self, start: usize, src: &[GlyphInstance]) {
        if self.glyphs.write(start, src) {
            self.bump();
        }
    }

    /// Overwrite cell quads of `layer` in place.
    ///
    /// # Panics
    /// When the write runs past the layer's length.
    pub fn write_cell_quads(&mut self, layer: CellLayer, start: usize, src: &[CellQuad]) {
        if self.layer_mut(layer).write(start, src) {
            self.bump();
        }
    }

    /// Append cell quads to `layer`; returns the index of the first.
    pub fn append_cell_quads(&mut self, layer: CellLayer, src: &[CellQuad]) -> usize {
        let start = self.layer_mut(layer).append(src);
        if !src.is_empty() {
            self.bump();
        }
        start
    }

    /// Replace the whole `layer` (a no-op when identical).
    pub fn replace_cell_quads(&mut self, layer: CellLayer, src: &[CellQuad]) {
        if self.layer_mut(layer).replace(src) {
            self.bump();
        }
    }

    /// Overwrite cell glyphs in place.
    ///
    /// # Panics
    /// When the write runs past the glyph array's length.
    pub fn write_cell_glyphs(&mut self, start: usize, src: &[CellGlyph]) {
        if self.cell_glyphs.write(start, src) {
            self.bump();
        }
    }

    /// Append cell glyphs; returns the index of the first.
    pub fn append_cell_glyphs(&mut self, src: &[CellGlyph]) -> usize {
        let start = self.cell_glyphs.append(src);
        if !src.is_empty() {
            self.bump();
        }
        start
    }

    /// Replace every cell glyph (a no-op when identical).
    pub fn replace_cell_glyphs(&mut self, src: &[CellGlyph]) {
        if self.cell_glyphs.replace(src) {
            self.bump();
        }
    }

    /// Make this list a single solid rect (a modal's dim layer, a panel
    /// background); a no-op when unchanged.
    pub fn set_solid(&mut self, rect: Rect, color: Rgba) {
        self.reserve_slots(1, 0);
        self.write_quads(0, &[QuadInstance::solid(rect, color)]);
    }

    /// Everything the renderer puts in the list's uniform.
    pub fn uniform(&self) -> ListUniform {
        let g = self.grid.unwrap_or_default();
        let c = self.clip.unwrap_or_default();
        ListUniform {
            translate: self.translate,
            opacity: self.opacity,
            clip_radius: if self.clip.is_some() {
                self.clip_radius
            } else {
                0.0
            },
            clip_rect: [c.x, c.y, c.w, c.h],
            cell: g.cell,
            rows: g.rows,
            row_offset: g.row_offset,
            baseline: g.baseline,
            _pad: [0.0; 3],
        }
    }
}

/// One of a list's instance buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    /// Free [`QuadInstance`]s.
    Quads,
    /// Free [`GlyphInstance`]s.
    Glyphs,
    /// [`CellQuad`] backgrounds.
    CellBack,
    /// [`CellQuad`] highlights.
    CellSel,
    /// [`CellQuad`] decorations.
    CellFront,
    /// [`CellGlyph`]s.
    CellGlyphs,
}

impl Channel {
    /// Every channel, in draw order.
    pub const ALL: [Channel; 6] = [
        Self::Quads,
        Self::CellBack,
        Self::CellSel,
        Self::CellFront,
        Self::Glyphs,
        Self::CellGlyphs,
    ];

    /// Bytes per instance.
    pub const fn stride(self) -> usize {
        match self {
            Self::Quads => size_of::<QuadInstance>(),
            Self::Glyphs => size_of::<GlyphInstance>(),
            Self::CellBack | Self::CellSel | Self::CellFront => size_of::<CellQuad>(),
            Self::CellGlyphs => size_of::<CellGlyph>(),
        }
    }

    /// Index into per-channel arrays.
    pub const fn index(self) -> usize {
        match self {
            Self::Quads => 0,
            Self::CellBack => 1,
            Self::CellSel => 2,
            Self::CellFront => 3,
            Self::Glyphs => 4,
            Self::CellGlyphs => 5,
        }
    }
}

/// The retained scene: display lists keyed by [`ListId`].
#[derive(Debug, Default)]
pub struct Scene {
    lists: BTreeMap<ListId, DisplayList>,
}

impl Scene {
    /// An empty scene.
    pub fn new() -> Self {
        Self::default()
    }

    /// The list for `id`, created empty on first use.
    pub fn list_mut(&mut self, id: ListId) -> &mut DisplayList {
        self.lists.entry(id).or_default()
    }

    /// The list for `id`, if present.
    pub fn list(&self, id: ListId) -> Option<&DisplayList> {
        self.lists.get(&id)
    }

    /// Remove a list (its GPU buffers are dropped on the next prepare).
    pub fn remove(&mut self, id: ListId) -> Option<DisplayList> {
        self.lists.remove(&id)
    }

    /// Every list, by id.
    pub fn lists(&self) -> impl Iterator<Item = (ListId, &DisplayList)> {
        self.lists.iter().map(|(k, v)| (*k, v))
    }

    pub(crate) fn lists_mut(&mut self) -> impl Iterator<Item = (ListId, &mut DisplayList)> {
        self.lists.iter_mut().map(|(k, v)| (*k, v))
    }

    /// A full-viewport dim layer beneath a modal: one solid quad in list
    /// `id` at `z`. Fade it in and out with [`DisplayList::opacity`] (a
    /// uniform write; no instance upload).
    pub fn dim_layer(
        &mut self,
        id: ListId,
        z: i32,
        viewport: Rect,
        color: Rgba,
    ) -> &mut DisplayList {
        let l = self.list_mut(id);
        l.z = z;
        l.clip = None;
        l.set_solid(viewport, color);
        l
    }

    /// Ids in painter's order: `(z, id)` ascending.
    pub fn draw_order(&self) -> Vec<ListId> {
        let mut out = Vec::new();
        self.draw_order_into(&mut out);
        out
    }

    /// [`Self::draw_order`] into a reused vector (no allocation once warm).
    pub fn draw_order_into(&self, out: &mut Vec<ListId>) {
        out.clear();
        out.extend(self.lists.keys().copied());
        // Ids are already sorted (BTreeMap); a stable sort by z keeps ties in id order.
        out.sort_by_key(|id| self.lists[id].z);
    }

    /// A stable text dump of every non-empty instance, in draw order, for
    /// golden tests. Floats are printed with two decimals.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        for id in self.draw_order() {
            let l = &self.lists[&id];
            let clip = l.clip.map_or_else(
                || "none".to_string(),
                |c| format!("{:.2},{:.2} {:.2}x{:.2}", c.x, c.y, c.w, c.h),
            );
            let _ = write!(
                out,
                "list {id:?} z={} clip={clip} translate={:.2},{:.2}",
                l.z, l.translate[0], l.translate[1]
            );
            if l.opacity != 1.0 {
                let _ = write!(out, " opacity={:.2}", l.opacity);
            }
            if l.clip_radius != 0.0 {
                let _ = write!(out, " clip_radius={:.2}", l.clip_radius);
            }
            if let Some(g) = l.grid {
                let _ = write!(
                    out,
                    " grid={}x{} rows={} off={} base={}",
                    g.cell[0], g.cell[1], g.rows, g.row_offset, g.baseline
                );
            }
            out.push('\n');
            for (i, q) in l.quads().iter().enumerate().filter(|(_, q)| !q.is_empty()) {
                let _ = writeln!(
                    out,
                    "  q{i} rect={} fill={} border={} bw={:.2} r={:.2} x={:.2} s={}",
                    f4(&q.rect),
                    f4(&q.fill.0),
                    f4(&q.border.0),
                    q.params[0],
                    q.params[1],
                    q.params[2],
                    q.params[3]
                );
            }
            for (name, layer) in [
                ("cb", CellLayer::Back),
                ("cs", CellLayer::Sel),
                ("cf", CellLayer::Front),
            ] {
                for (i, q) in l
                    .cell_quads(layer)
                    .iter()
                    .enumerate()
                    .filter(|(_, q)| !q.is_empty())
                {
                    let _ = writeln!(
                        out,
                        "  {name}{i} cell={},{} span={} d={},{} wh={},{} style={} p={} color={:08x}",
                        q.col(),
                        q.slot(),
                        q.span(),
                        q.dx(),
                        q.dy(),
                        q.w(),
                        q.h(),
                        q.style(),
                        q.param(),
                        q.color
                    );
                }
            }
            for (i, g) in l.glyphs().iter().enumerate().filter(|(_, g)| !g.is_empty()) {
                let _ = writeln!(
                    out,
                    "  g{i} rect={} uv={} color={} kind={}",
                    f4(&g.rect),
                    f4(&g.uv),
                    f4(&g.color.0),
                    g.kind[0]
                );
            }
            for (i, g) in l
                .cell_glyphs()
                .iter()
                .enumerate()
                .filter(|(_, g)| !g.is_empty())
            {
                let _ = writeln!(
                    out,
                    "  cg{i} cell={},{} d={},{} wh={},{} uv={},{} color={:06x} flags={}",
                    g.col(),
                    g.slot(),
                    g.dx(),
                    g.dy(),
                    g.w(),
                    g.h(),
                    g.uv().0,
                    g.uv().1,
                    g.color().pack() & 0x00ff_ffff,
                    g.flags()
                );
            }
        }
        out
    }
}

fn f4(v: &[f32; 4]) -> String {
    format!("{:.2},{:.2},{:.2},{:.2}", v[0], v[1], v[2], v[3])
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    #[test]
    fn write_of_identical_data_is_not_a_change() {
        let mut l = DisplayList::default();
        l.reserve_slots(4, 4);
        let _ = l.take_dirty();
        let g = l.generation();
        l.write_quads(1, &[QuadInstance::default()]);
        assert_eq!(l.generation(), g);
        assert_eq!(l.dirty(), (None, None));
    }

    #[test]
    fn distant_writes_stay_separate_dirty_ranges() {
        let mut l = DisplayList::default();
        l.reserve_slots(1000, 0);
        l.clear_dirty();
        let q = QuadInstance::solid(Rect::new(0.0, 0.0, 1.0, 1.0), Rgba::rgb8(1, 2, 3));
        l.write_quads(2, &[q]);
        l.write_quads(6, &[q, q]);
        // Close together: one range.
        assert_eq!(l.dirty_ranges(Channel::Quads), &[2..8]);
        // Far apart: a second range, not one 900-instance span.
        l.write_quads(900, &[q]);
        assert_eq!(l.dirty_ranges(Channel::Quads), &[2..8, 900..901]);
        assert_eq!(
            l.dirty().0,
            Some(2..901),
            "the legacy view is the bounding range"
        );
        assert_eq!(l.take_dirty().0, Some(2..901));
        assert_eq!(l.dirty().0, None);
    }

    #[test]
    fn dirty_ranges_merge_overlaps_and_cap_their_count() {
        let mut d = DirtyRanges::default();
        d.add(100..110);
        d.add(0..5);
        d.add(104..130);
        assert_eq!(d.ranges(), &[0..5, 100..130]);
        d.add(5..100);
        assert_eq!(
            d.ranges(),
            &[0..130],
            "a bridge merges everything it touches"
        );
        let mut d = DirtyRanges::default();
        for i in 0..40 {
            d.add(i * 1000..i * 1000 + 1);
        }
        assert!(d.ranges().len() <= DirtyRanges::MAX);
        assert_eq!(d.bounds(), Some(0..39_001));
        // Merging only ever widens: every original range is still covered.
        for i in 0..40 {
            assert!(
                d.ranges()
                    .iter()
                    .any(|r| r.start <= i * 1000 && r.end > i * 1000)
            );
        }
    }

    #[test]
    fn draw_order_is_z_then_id() {
        let mut s = Scene::new();
        s.list_mut(ListId::Zone(1)).z = 5;
        s.list_mut(ListId::Pane(9)).z = 0;
        s.list_mut(ListId::Zone(0)).z = 0;
        assert_eq!(
            s.draw_order(),
            vec![ListId::Zone(0), ListId::Pane(9), ListId::Zone(1)]
        );
    }

    #[test]
    fn a_recreated_list_never_repeats_a_generation() {
        let mut s = Scene::new();
        s.list_mut(ListId::Zone(0))
            .push_quad(QuadInstance::default());
        let g1 = s.list(ListId::Zone(0)).unwrap().generation();
        s.remove(ListId::Zone(0));
        s.list_mut(ListId::Zone(0))
            .push_quad(QuadInstance::default());
        assert_ne!(s.list(ListId::Zone(0)).unwrap().generation(), g1);
    }

    #[test]
    fn cell_instances_are_sixteen_bytes_and_round_trip() {
        assert_eq!(size_of::<CellQuad>(), 16);
        assert_eq!(size_of::<CellGlyph>(), 16);
        assert_eq!(size_of::<ListUniform>(), 64);
        let c = Rgba::rgb8(10, 200, 30);
        let q = CellQuad::new(300, 59, 7, 3, 4, 2, 5, CELL_CURLY, 9, c);
        assert_eq!(
            (
                q.col(),
                q.slot(),
                q.span(),
                q.dx(),
                q.dy(),
                q.w(),
                q.h(),
                q.style(),
                q.param()
            ),
            (300, 59, 7, 3, 4, 2, 5, CELL_CURLY, 9)
        );
        assert_eq!(Rgba::unpack(q.color), c);
        let g = CellGlyph::new(
            5,
            6,
            -3,
            -20,
            9,
            17,
            1000,
            2000,
            c,
            CELL_GLYPH_COLOR | CELL_GLYPH_RAW,
        );
        assert_eq!(
            (
                g.col(),
                g.slot(),
                g.dx(),
                g.dy(),
                g.w(),
                g.h(),
                g.uv(),
                g.flags()
            ),
            (5, 6, -3, -20, 9, 17, (1000, 2000), 3)
        );
        assert_eq!(g.color(), c);
        assert!(CellQuad::default().is_empty() && CellGlyph::default().is_empty());
        assert!(!CellQuad::run(0, 0, 1, c).is_empty());
    }

    #[test]
    fn grid_geometry_ring_maps_slots_to_screen_rows() {
        let g = GridGeometry {
            cell: [8.0, 16.0],
            rows: 5,
            row_offset: 2,
            baseline: 12.0,
        };
        for row in 0..5 {
            assert_eq!(g.screen_row(g.slot_of(row)), row);
        }
        // Scrolling content up by one line moves screen row 3 to row 2.
        let before = GridGeometry { row_offset: 0, ..g };
        let after = GridGeometry { row_offset: 1, ..g };
        assert_eq!(before.screen_row(3), 3);
        assert_eq!(after.screen_row(3), 2);
        // The slot that held the top row now shows at the bottom.
        assert_eq!(after.screen_row(0), 4);
    }

    #[test]
    fn cell_layer_writes_bump_only_on_change_and_uniform_changes_do_not() {
        let mut l = DisplayList::default();
        let q = CellQuad::run(1, 2, 3, Rgba::rgb8(1, 1, 1));
        assert_eq!(l.append_cell_quads(CellLayer::Back, &[q, q]), 0);
        let g = l.generation();
        l.write_cell_quads(CellLayer::Back, 0, &[q]);
        assert_eq!(l.generation(), g, "identical data is not a change");
        l.replace_cell_quads(CellLayer::Back, &[q, q]);
        assert_eq!(l.generation(), g);
        l.grid = Some(GridGeometry {
            cell: [8.0, 16.0],
            rows: 4,
            row_offset: 1,
            baseline: 12.0,
        });
        l.opacity = 0.5;
        l.translate = [3.0, 4.0];
        assert_eq!(
            l.generation(),
            g,
            "uniform-only edits never touch the instances"
        );
        let u = l.uniform();
        assert_eq!(
            (
                u.opacity,
                u.translate,
                u.rows,
                u.row_offset,
                u.cell,
                u.baseline
            ),
            (0.5, [3.0, 4.0], 4, 1, [8.0, 16.0], 12.0)
        );
        l.replace_cell_quads(CellLayer::Back, &[q]);
        assert_ne!(l.generation(), g);
    }

    #[test]
    fn rounded_clip_reaches_the_uniform_only_with_a_clip() {
        let mut l = DisplayList {
            clip_radius: 8.0,
            ..DisplayList::default()
        };
        assert_eq!(l.uniform().clip_radius, 0.0);
        l.clip = Some(Rect::new(1.0, 2.0, 30.0, 40.0));
        let u = l.uniform();
        assert_eq!((u.clip_radius, u.clip_rect), (8.0, [1.0, 2.0, 30.0, 40.0]));
    }

    #[test]
    fn dim_layer_is_one_quad_and_stable() {
        let mut s = Scene::new();
        let vp = Rect::new(0.0, 0.0, 800.0, 600.0);
        let dim = Rgba::rgba8(0, 0, 0, 160);
        s.dim_layer(ListId::Zone(99), 50, vp, dim);
        let g = s.list(ListId::Zone(99)).unwrap().generation();
        s.dim_layer(ListId::Zone(99), 50, vp, dim).opacity = 0.5;
        let l = s.list(ListId::Zone(99)).unwrap();
        assert_eq!(
            l.generation(),
            g,
            "re-applying the same dim, or fading it, uploads nothing"
        );
        assert_eq!((l.z, l.quads().len(), l.opacity), (50, 1, 0.5));
    }

    #[test]
    fn rgba_pack_and_mix() {
        let c = Rgba::rgba8(255, 128, 0, 64);
        assert_eq!(Rgba::unpack(c.pack()), c);
        let m = Rgba::rgb8(200, 200, 200).mix(Rgba::rgb8(0, 0, 0), 0.5);
        assert!((m.0[0] - 100.0 / 255.0).abs() < 1e-6 && m.0[3] == 1.0);
        assert!(
            Rgba::rgb8(255, 255, 255).luminance() > 0.99 && Rgba::rgb8(0, 0, 0).luminance() == 0.0
        );
    }

    #[test]
    fn shadow_quad_covers_three_sigma_around_the_shifted_caster() {
        let q = QuadInstance::shadow(
            Rect::new(10.0, 10.0, 100.0, 50.0),
            [0.0, 4.0],
            6.0,
            8.0,
            Rgba::rgba8(0, 0, 0, 120),
        );
        assert_eq!(q.rect, [-8.0, -4.0, 136.0, 86.0]);
        assert_eq!(
            (q.params[1], q.params[2], q.params[3]),
            (8.0, 6.0, QUAD_SHADOW as f32)
        );
    }
}
