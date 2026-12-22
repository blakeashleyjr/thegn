//! The glyph atlas: two shelf-packed pages, CPU-side, that grow and evict.
//!
//! - the **mask** page (`R8Unorm`) holds alpha coverage for ordinary glyphs,
//!   tinted per instance;
//! - the **colour** page (`Rgba8Unorm`) holds colour bitmaps (emoji).
//!
//! The atlas itself is GPU-free: it packs rectangles into a CPU mirror of
//! each page; [`crate::Renderer`] uploads each page's dirty **strips** (one
//! per shelf that gained glyphs, at most [`MAX_UPLOAD_STRIPS`]) with
//! `queue.write_texture` calls before drawing. That keeps the packer
//! unit-testable and the display-list goldens independent of an adapter.
//!
//! # Growth, then eviction
//!
//! Instances address the atlas in **integer texels** (`textureLoad`, never
//! normalised UVs), so enlarging a page leaves every existing slot and every
//! retained instance valid. A full page therefore first **grows** (doubling,
//! up to [`GlyphAtlas::with_limits`]'s maximum — the renderer clamps it to the
//! device's texture limit), and only at the ceiling **evicts**.
//!
//! Eviction drops whole *shelves* (rows of the packer), least-recently-used
//! first. A shelf is never evicted when
//!
//! - it was touched in the current frame (see [`GlyphAtlas::advance_frame`]), or
//! - a retained display list still references it (the renderer publishes that
//!   set after every `prepare`; see [`GlyphAtlas::set_pins`]).
//!
//! so **no instance in any retained list can ever point at evicted texels**.
//! What *can* hold a stale slot is a CPU cache of [`AtlasSlot`]s (shaped
//! text, the grid's shape cache). Every slot carries the **generation** of
//! the shelf it was packed on; [`GlyphAtlas::is_live`] tells a cache whether
//! to re-rasterise, and [`GlyphAtlas::epoch`] changes whenever any shelf was
//! evicted, so a cache need only look when the epoch moved.

/// Which page a slot lives on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtlasPage {
    /// `R8Unorm` coverage.
    Mask,
    /// `Rgba8Unorm` colour (straight alpha).
    Color,
}

/// A packed rectangle in atlas texels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasSlot {
    /// Page the pixels live on.
    pub page: AtlasPage,
    /// Left texel.
    pub x: u32,
    /// Top texel.
    pub y: u32,
    /// Width in texels.
    pub w: u32,
    /// Height in texels.
    pub h: u32,
    /// Generation of the shelf the slot was packed on; the slot is valid
    /// only while [`GlyphAtlas::is_live`] holds.
    pub era: u32,
}

impl AtlasSlot {
    /// A slot with generation 0 (tests and fakes that never evict).
    pub const fn new(page: AtlasPage, x: u32, y: u32, w: u32, h: u32) -> Self {
        Self {
            page,
            x,
            y,
            w,
            h,
            era: 0,
        }
    }
}

/// A rectangle of one page whose pixels changed since the last upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasRegion {
    /// Left texel.
    pub x: u32,
    /// Top texel.
    pub y: u32,
    /// Width in texels.
    pub w: u32,
    /// Height in texels.
    pub h: u32,
}

/// A set of page rows (texel `y` values), as a bitmap: the shelves that
/// retained display lists still draw from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowSet {
    words: Vec<u64>,
}

impl RowSet {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Remove every row (keeps the allocation).
    pub fn clear(&mut self) {
        self.words.iter_mut().for_each(|w| *w = 0);
    }

    /// Add row `y`.
    pub fn insert(&mut self, y: u32) {
        let (w, b) = ((y / 64) as usize, y % 64);
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        self.words[w] |= 1 << b;
    }

    /// True when any row in `y0..y1` is in the set.
    pub fn intersects(&self, y0: u32, y1: u32) -> bool {
        (y0..y1.min(self.words.len() as u32 * 64))
            .any(|y| self.words[(y / 64) as usize] >> (y % 64) & 1 == 1)
    }

    /// Add every row of `other`.
    pub fn union_with(&mut self, other: &Self) {
        if other.words.len() > self.words.len() {
            self.words.resize(other.words.len(), 0);
        }
        for (a, b) in self.words.iter_mut().zip(&other.words) {
            *a |= b;
        }
    }

    /// True when no row is set.
    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|w| *w == 0)
    }
}

#[derive(Clone, Debug)]
struct Shelf {
    y: u32,
    height: u32,
    next_x: u32,
    /// Bumped each time the shelf is evicted or re-cut.
    era: u32,
    /// Atlas frame in which a glyph on this shelf was last inserted or touched.
    last_used: u64,
}

/// A shelf (row) packer: each shelf has a fixed height; a rect goes on the
/// first shelf tall enough (and not too wasteful) with room left, else on a
/// new shelf, else on a re-cut run of evicted (empty) shelves.
#[derive(Clone, Debug)]
pub struct ShelfPacker {
    width: u32,
    height: u32,
    shelves: Vec<Shelf>,
}

/// Padding between packed rects, so linear sampling never bleeds (we sample
/// with `textureLoad`, but keep it for safety if that changes).
const PAD: u32 = 1;

impl ShelfPacker {
    /// An empty packer for a `width × height` page.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            shelves: Vec::new(),
        }
    }

    /// Enlarge the page. Existing shelves keep their position, so every
    /// packed rect stays where it is.
    pub fn grow(&mut self, width: u32, height: u32) {
        self.width = self.width.max(width);
        self.height = self.height.max(height);
    }

    /// Reserve a `w × h` rect; `None` when the page is full.
    pub fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        self.alloc_stamped(w, h, 0).map(|(x, y, _)| (x, y))
    }

    /// [`Self::alloc`] that also stamps the shelf's `last_used` and returns
    /// its generation.
    fn alloc_stamped(&mut self, w: u32, h: u32, frame: u64) -> Option<(u32, u32, u32)> {
        let (pw, ph) = (w + PAD, h + PAD);
        if pw > self.width || ph > self.height {
            return None;
        }
        // Best fit among shelves: the shortest shelf that fits and wastes at
        // most half its height (keeps tiny glyphs off tall shelves).
        let mut best: Option<usize> = None;
        for (i, s) in self.shelves.iter().enumerate() {
            if s.height >= ph
                && s.height <= ph * 2
                && self.width - s.next_x >= pw
                && best.is_none_or(|b| self.shelves[b].height > s.height)
            {
                best = Some(i);
            }
        }
        if let Some(i) = best {
            return Some(self.place(i, pw, frame));
        }
        let y = self.shelves.last().map_or(0, |s| s.y + s.height);
        if y + ph <= self.height {
            self.shelves.push(Shelf {
                y,
                height: ph,
                next_x: 0,
                era: 0,
                last_used: frame,
            });
            return Some(self.place(self.shelves.len() - 1, pw, frame));
        }
        let i = self.recut_empty_run(ph)?;
        Some(self.place(i, pw, frame))
    }

    fn place(&mut self, i: usize, pw: u32, frame: u64) -> (u32, u32, u32) {
        let s = &mut self.shelves[i];
        let x = s.next_x;
        s.next_x += pw;
        s.last_used = frame;
        (x, s.y, s.era)
    }

    /// Merge a run of consecutive empty (evicted) shelves that is at least
    /// `ph` tall into one shelf of height `ph`, leaving any remainder as a
    /// further empty shelf. Returns the new shelf's index.
    fn recut_empty_run(&mut self, ph: u32) -> Option<usize> {
        let mut i = 0;
        while i < self.shelves.len() {
            if self.shelves[i].next_x != 0 {
                i += 1;
                continue;
            }
            let mut j = i;
            let mut total = 0;
            while j < self.shelves.len() && self.shelves[j].next_x == 0 && total < ph {
                total += self.shelves[j].height;
                j += 1;
            }
            if total >= ph {
                let (y, era) = (
                    self.shelves[i].y,
                    self.shelves[i..j].iter().map(|s| s.era).max().unwrap_or(0) + 1,
                );
                let mut replacement = vec![Shelf {
                    y,
                    height: ph,
                    next_x: 0,
                    era,
                    last_used: 0,
                }];
                if total > ph {
                    replacement.push(Shelf {
                        y: y + ph,
                        height: total - ph,
                        next_x: 0,
                        era,
                        last_used: 0,
                    });
                }
                let first_new = i;
                self.shelves.splice(i..j, replacement);
                return Some(first_new);
            }
            i = j;
        }
        None
    }

    /// Index of the shelf containing row `y`.
    fn shelf_at(&self, y: u32) -> Option<usize> {
        let i = self.shelves.partition_point(|s| s.y + s.height <= y);
        self.shelves.get(i).filter(|s| s.y <= y).map(|_| i)
    }

    /// Drop the least-recently-used shelf that holds glyphs, was last used
    /// before `frame` and does not intersect `pinned`. Returns its row range.
    fn evict_lru(&mut self, frame: u64, pinned: &RowSet) -> Option<(u32, u32)> {
        let victim = self
            .shelves
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                s.next_x > 0 && s.last_used < frame && !pinned.intersects(s.y, s.y + s.height)
            })
            .min_by_key(|(_, s)| s.last_used)
            .map(|(i, _)| i)?;
        let s = &mut self.shelves[victim];
        s.next_x = 0;
        s.era += 1;
        Some((s.y, s.y + s.height))
    }
}

/// Side length of each atlas page, in texels, for [`GlyphAtlas::default`].
pub const ATLAS_SIZE: u32 = 1024;

/// Default ceiling a default atlas grows to before it evicts.
pub const ATLAS_MAX_SIZE: u32 = 4096;

/// The colour page is 4 bytes per texel; it never grows past this.
const COLOR_MAX_SIZE: u32 = 2048;

/// The most `write_texture` calls one page costs per frame. Glyphs inserted
/// on distant shelves in one frame (a recut shelf at the top, a new one at the
/// bottom) would otherwise upload their bounding box, up to the whole page
/// (16 MB at 4096²); beyond this many strips the closest pair is merged.
pub const MAX_UPLOAD_STRIPS: usize = 8;

/// A rectangle `(x0, y0, x1, y1)`, exclusive at the far edges.
type Box4 = (u32, u32, u32, u32);

fn union(a: Box4, b: Box4) -> Box4 {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

fn area(b: Box4) -> u64 {
    u64::from(b.2 - b.0) * u64::from(b.3 - b.1)
}

/// One page: packer, CPU mirror of its pixels, and the dirty strips.
#[derive(Debug)]
struct Page {
    size: u32,
    max: u32,
    packer: ShelfPacker,
    bpp: u32,
    /// Allocated on first insert (the colour page is 4 MiB and often unused).
    data: Vec<u8>,
    /// Pixels written since the last upload, one box per shelf (keyed by the
    /// shelf's top row).
    dirty: Vec<(u32, Box4)>,
    /// The whole page is dirty (it grew): `dirty` is not consulted.
    all_dirty: bool,
}

impl Page {
    fn new(size: u32, max: u32, bpp: u32) -> Self {
        Self {
            size,
            max: max.max(size),
            packer: ShelfPacker::new(size, size),
            bpp,
            data: Vec::new(),
            dirty: Vec::new(),
            all_dirty: false,
        }
    }

    fn has_dirty(&self) -> bool {
        self.all_dirty || !self.dirty.is_empty()
    }

    /// Take the dirty strips, merged down to at most `max`.
    fn drain_dirty(&mut self, max: usize, out: &mut Vec<AtlasRegion>) {
        out.clear();
        let mut boxes: Vec<Box4> = if self.all_dirty {
            vec![(0, 0, self.size, self.size)]
        } else {
            self.dirty.iter().map(|d| d.1).collect()
        };
        self.all_dirty = false;
        self.dirty.clear();
        boxes.sort_unstable_by_key(|b| (b.1, b.0));
        let max = max.max(1);
        while boxes.len() > max {
            // Merge the neighbouring pair whose union wastes the least.
            let (i, _) = boxes
                .windows(2)
                .enumerate()
                .map(|(i, w)| {
                    (
                        i,
                        area(union(w[0], w[1])) as i64 - area(w[0]) as i64 - area(w[1]) as i64,
                    )
                })
                .min_by_key(|&(_, waste)| waste)
                .unwrap_or((0, 0));
            let merged = union(boxes[i], boxes[i + 1]);
            boxes[i] = merged;
            boxes.remove(i + 1);
        }
        out.extend(boxes.into_iter().map(|b| AtlasRegion {
            x: b.0,
            y: b.1,
            w: b.2 - b.0,
            h: b.3 - b.1,
        }));
    }

    /// Double the page (up to its ceiling); the whole mirror is marked dirty.
    fn grow(&mut self) -> bool {
        let next = (self.size * 2).min(self.max);
        if next == self.size {
            return false;
        }
        if !self.data.is_empty() {
            let (old, new) = (
                self.size as usize * self.bpp as usize,
                next as usize * self.bpp as usize,
            );
            let mut data = vec![0; new * next as usize];
            for (dst, src) in data.chunks_exact_mut(new).zip(self.data.chunks_exact(old)) {
                dst[..old].copy_from_slice(src);
            }
            self.data = data;
        }
        self.size = next;
        self.packer.grow(next, next);
        self.dirty.clear();
        self.all_dirty = true;
        true
    }

    /// Record pixels written at `(x, y)` on the shelf starting at row `shelf`.
    fn mark(&mut self, shelf: u32, x: u32, y: u32, w: u32, h: u32) {
        if self.all_dirty {
            return;
        }
        let b = (x, y, x + w, y + h);
        match self.dirty.iter_mut().find(|d| d.0 == shelf) {
            Some(d) => d.1 = union(d.1, b),
            None => self.dirty.push((shelf, b)),
        }
    }
}

/// Counters for tests, the debug overlay and the perf rollup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtlasStats {
    /// Glyph rects packed over the lifetime.
    pub inserted: u64,
    /// Page doublings.
    pub grown: u32,
    /// Shelves evicted.
    pub evicted_shelves: u64,
    /// Inserts refused because nothing could be evicted.
    pub refused: u64,
}

/// The two-page glyph atlas (CPU side).
///
/// Each page keeps a CPU mirror; inserts copy into it and grow a per-page
/// dirty box. The renderer uploads each dirty box with **one**
/// `queue.write_texture` per page per frame (straight from the mirror, no
/// staging copy), however many glyphs were rasterised that frame.
#[derive(Debug)]
pub struct GlyphAtlas {
    mask: Page,
    color: Page,
    frame: u64,
    epoch: u64,
    pins: [RowSet; 2],
    stats: AtlasStats,
    full_warned: bool,
}

impl Default for GlyphAtlas {
    fn default() -> Self {
        Self::with_limits(ATLAS_SIZE, ATLAS_MAX_SIZE)
    }
}

impl GlyphAtlas {
    /// An empty atlas with fixed `size × size` pages (no growth: a full page
    /// evicts).
    pub fn new(size: u32) -> Self {
        Self::with_limits(size, size)
    }

    /// An atlas that starts at `initial × initial` and doubles a full page
    /// until `max` (the colour page stops at 2048) before it evicts.
    pub fn with_limits(initial: u32, max: u32) -> Self {
        Self {
            mask: Page::new(initial, max, 1),
            color: Page::new(initial, max.min(COLOR_MAX_SIZE), 4),
            frame: 0,
            epoch: 0,
            pins: [RowSet::new(), RowSet::new()],
            stats: AtlasStats::default(),
            full_warned: false,
        }
    }

    /// Current side length of the mask page in texels (it can grow).
    pub fn size(&self) -> u32 {
        self.mask.size
    }

    /// Current side length of `page` in texels.
    pub fn page_size(&self, page: AtlasPage) -> u32 {
        self.page(page).size
    }

    /// Lower the growth ceiling to the device's texture limit. Never shrinks
    /// a page that is already larger.
    pub fn clamp_max_size(&mut self, device_limit: u32) {
        for p in [&mut self.mask, &mut self.color] {
            p.max = p.max.min(device_limit).max(p.size);
        }
    }

    fn page(&self, page: AtlasPage) -> &Page {
        match page {
            AtlasPage::Mask => &self.mask,
            AtlasPage::Color => &self.color,
        }
    }

    fn page_mut(&mut self, page: AtlasPage) -> &mut Page {
        match page {
            AtlasPage::Mask => &mut self.mask,
            AtlasPage::Color => &mut self.color,
        }
    }

    /// Frames elapsed (see [`Self::advance_frame`]).
    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// Start the next frame: shelves used in the frame just ended become
    /// evictable. [`crate::Renderer::prepare`] calls this after uploading.
    pub fn advance_frame(&mut self) {
        self.frame += 1;
    }

    /// Changes whenever any shelf was evicted. A cache of [`AtlasSlot`]s
    /// compares it with the value it last saw and, when it moved, re-checks
    /// its slots with [`Self::is_live`].
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Counters.
    pub fn stats(&self) -> AtlasStats {
        self.stats
    }

    /// True while `slot`'s texels still hold its glyph (its shelf has not
    /// been evicted since it was packed).
    pub fn is_live(&self, slot: &AtlasSlot) -> bool {
        let p = self.page(slot.page);
        p.packer
            .shelf_at(slot.y)
            .is_some_and(|i| p.packer.shelves[i].era == slot.era)
    }

    /// Mark `slot`'s shelf as used this frame, so it is not evicted before
    /// the next [`Self::advance_frame`]. A no-op for a dead slot.
    pub fn touch(&mut self, slot: &AtlasSlot) {
        let frame = self.frame;
        let p = self.page_mut(slot.page);
        if let Some(i) = p.packer.shelf_at(slot.y)
            && p.packer.shelves[i].era == slot.era
        {
            p.packer.shelves[i].last_used = frame;
        }
    }

    /// Publish the rows retained display lists still draw from (mask page,
    /// colour page); those shelves are never evicted until the next call.
    pub fn set_pins(&mut self, mask: &RowSet, color: &RowSet) {
        self.pins[0].clear();
        self.pins[0].union_with(mask);
        self.pins[1].clear();
        self.pins[1].union_with(color);
    }

    /// Pack `data` (`w × h`, tightly packed rows: 1 byte per texel for the
    /// mask page, 4 for colour) into the CPU mirror and mark it dirty.
    ///
    /// A full page grows, then evicts least-recently-used shelves; `None`
    /// only when the rect is larger than the page ceiling or every shelf is
    /// in use this frame or pinned by a retained list.
    pub fn insert(&mut self, page: AtlasPage, w: u32, h: u32, data: &[u8]) -> Option<AtlasSlot> {
        let frame = self.frame;
        let pins = match page {
            AtlasPage::Mask => 0,
            AtlasPage::Color => 1,
        };
        debug_assert_eq!(data.len(), (w * h * self.page(page).bpp) as usize);
        let mut evicted = 0u64;
        let placed = loop {
            let p = self.page_mut(page);
            if let Some(a) = p.packer.alloc_stamped(w, h, frame) {
                break Some(a);
            }
            if p.grow() {
                self.stats.grown += 1;
                continue;
            }
            let p = match page {
                AtlasPage::Mask => &mut self.mask,
                AtlasPage::Color => &mut self.color,
            };
            match p.packer.evict_lru(frame, &self.pins[pins]) {
                Some(_) => evicted += 1,
                None => break None,
            }
        };
        if evicted > 0 {
            self.epoch += 1;
            self.stats.evicted_shelves += evicted;
        }
        let Some((x, y, era)) = placed else {
            self.stats.refused += 1;
            if !self.full_warned {
                self.full_warned = true;
                log::warn!(
                    "glyph atlas {page:?} page full and nothing is evictable; dropping glyphs"
                );
            }
            return None;
        };
        self.stats.inserted += 1;
        let p = self.page_mut(page);
        if p.data.is_empty() {
            p.data = vec![0; (p.size * p.size * p.bpp) as usize];
        }
        let (stride, row) = ((p.size * p.bpp) as usize, (w * p.bpp) as usize);
        for r in 0..h as usize {
            let dst = (y as usize + r) * stride + x as usize * p.bpp as usize;
            p.data[dst..dst + row].copy_from_slice(&data[r * row..(r + 1) * row]);
        }
        p.mark(y, x, y, w, h);
        Some(AtlasSlot {
            page,
            x,
            y,
            w,
            h,
            era,
        })
    }

    /// Take what was written to `page` since the last call as a **single
    /// bounding box** (`None` when clean). Convenient for tests; the renderer
    /// uses [`Self::drain_dirty`], which does not upload the gap between
    /// distant shelves.
    pub fn take_dirty(&mut self, page: AtlasPage) -> Option<AtlasRegion> {
        let mut out = Vec::new();
        self.page_mut(page).drain_dirty(1, &mut out);
        out.pop()
    }

    /// Take what was written to `page` since the last call as at most `max`
    /// strips (one per shelf that gained glyphs; the whole page after a grow)
    /// into `out`, which is cleared first. Empty when clean.
    pub fn drain_dirty(&mut self, page: AtlasPage, max: usize, out: &mut Vec<AtlasRegion>) {
        self.page_mut(page).drain_dirty(max, out);
    }

    /// True when either page has pixels waiting for upload.
    pub fn has_uploads(&self) -> bool {
        self.mask.has_dirty() || self.color.has_dirty()
    }

    /// The whole CPU mirror of `page` (empty until the first insert) and its
    /// bytes per row; upload a region by offsetting into it.
    pub fn page_bytes(&self, page: AtlasPage) -> (&[u8], u32) {
        let p = self.page(page);
        (&p.data, p.size * p.bpp)
    }

    /// Bytes per texel of `page`.
    pub fn bytes_per_texel(&self, page: AtlasPage) -> u32 {
        self.page(page).bpp
    }

    /// A text dump of the atlas for a debug overlay or a bug report: page
    /// sizes, counters, and one line per shelf (row range, fill, generation,
    /// last-used frame, pinned).
    pub fn dump(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(
            out,
            "atlas frame={} epoch={} inserted={} grown={} evicted_shelves={} refused={}",
            self.frame,
            self.epoch,
            self.stats.inserted,
            self.stats.grown,
            self.stats.evicted_shelves,
            self.stats.refused
        );
        for (name, p, pins) in [
            ("mask", &self.mask, &self.pins[0]),
            ("color", &self.color, &self.pins[1]),
        ] {
            let used: u64 = p
                .packer
                .shelves
                .iter()
                .map(|s| u64::from(s.next_x) * u64::from(s.height))
                .sum();
            let total = u64::from(p.size) * u64::from(p.size);
            let _ = writeln!(
                out,
                "{name} {0}x{0} (max {1}) {2:.1}% packed, {3} shelves",
                p.size,
                p.max,
                used as f64 * 100.0 / total.max(1) as f64,
                p.packer.shelves.len()
            );
            for s in &p.packer.shelves {
                let _ = writeln!(
                    out,
                    "  y={:<5} h={:<3} x={:<5}/{} era={} last={}{}",
                    s.y,
                    s.height,
                    s.next_x,
                    p.size,
                    s.era,
                    s.last_used,
                    if pins.intersects(s.y, s.y + s.height) {
                        " pinned"
                    } else {
                        ""
                    }
                );
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_left_to_right_then_new_shelf() {
        let mut p = ShelfPacker::new(20, 20);
        assert_eq!(p.alloc(8, 5), Some((0, 0)));
        assert_eq!(p.alloc(8, 5), Some((9, 0)));
        // No room on the first shelf: opens a second one under it.
        assert_eq!(p.alloc(8, 5), Some((0, 6)));
    }

    #[test]
    fn small_rect_does_not_take_a_tall_shelf() {
        let mut p = ShelfPacker::new(100, 100);
        assert_eq!(p.alloc(5, 20), Some((0, 0)));
        // 3 tall would waste >half of a 21-high shelf: new shelf.
        assert_eq!(p.alloc(5, 3), Some((0, 21)));
    }

    #[test]
    fn full_page_refuses() {
        let mut p = ShelfPacker::new(10, 10);
        assert!(p.alloc(9, 9).is_some());
        assert_eq!(p.alloc(1, 1), None);
        assert_eq!(p.alloc(11, 1), None);
    }

    #[test]
    fn inserts_batch_into_one_dirty_region_per_page() {
        let mut a = GlyphAtlas::new(64);
        let s = a.insert(AtlasPage::Mask, 2, 3, &[7; 6]).unwrap();
        assert_eq!((s.x, s.y, s.w, s.h), (0, 0, 2, 3));
        let t = a.insert(AtlasPage::Mask, 4, 2, &[9; 8]).unwrap();
        assert_eq!((t.x, t.y), (3, 0));
        assert!(a.has_uploads());
        assert_eq!(
            a.take_dirty(AtlasPage::Mask),
            Some(AtlasRegion {
                x: 0,
                y: 0,
                w: 7,
                h: 3
            })
        );
        assert_eq!(a.take_dirty(AtlasPage::Mask), None);
        assert_eq!(a.take_dirty(AtlasPage::Color), None);
        assert!(!a.has_uploads());
        let (bytes, stride) = a.page_bytes(AtlasPage::Mask);
        assert_eq!(stride, 64);
        assert_eq!(bytes[64 + 1], 7);
        assert_eq!(bytes[64 + 3], 9);
        assert!(
            a.page_bytes(AtlasPage::Color).0.is_empty(),
            "colour page allocated lazily"
        );
    }

    /// Glyphs inserted on two distant shelves are two small strips, not the
    /// page-tall bounding box between them (the F3 finding: up to 16 MB a frame).
    #[test]
    fn distant_shelves_upload_as_strips_with_a_byte_ceiling() {
        let mut a = GlyphAtlas::new(512);
        // Fill the page with 25 shelves of height 20 (one 500-wide rect each).
        let mut slots = Vec::new();
        for _ in 0..25 {
            slots.push(
                a.insert(AtlasPage::Mask, 500, 19, &vec![1; 500 * 19])
                    .unwrap(),
            );
        }
        let mut out = Vec::new();
        a.drain_dirty(AtlasPage::Mask, MAX_UPLOAD_STRIPS, &mut out);
        assert!(out.len() <= MAX_UPLOAD_STRIPS, "{out:?}");
        a.advance_frame();
        // Touch everything but the first and the last shelf so those two are the LRU victims.
        for s in &slots[1..24] {
            a.touch(s);
        }
        a.advance_frame();
        let first = a
            .insert(AtlasPage::Mask, 400, 19, &vec![2; 400 * 19])
            .unwrap();
        let last = a
            .insert(AtlasPage::Mask, 400, 19, &vec![3; 400 * 19])
            .unwrap();
        assert!(
            first.y.abs_diff(last.y) > 200,
            "the two inserts landed far apart: {first:?} {last:?}"
        );
        let bbox_bytes = 512 * (last.y + last.h - first.y);
        a.drain_dirty(AtlasPage::Mask, MAX_UPLOAD_STRIPS, &mut out);
        assert_eq!(out.len(), 2, "{out:?}");
        let bytes: u32 = out.iter().map(|r| r.w * r.h).sum();
        assert_eq!(bytes, 2 * 400 * 19);
        assert!(
            bytes * 8 < bbox_bytes,
            "strips ({bytes} B) are far below the bounding box ({bbox_bytes} B)"
        );
        // The legacy single-box view still covers both.
        let mut b = GlyphAtlas::new(512);
        b.insert(AtlasPage::Mask, 4, 4, &[1; 16]).unwrap();
        assert_eq!(
            b.take_dirty(AtlasPage::Mask),
            Some(AtlasRegion {
                x: 0,
                y: 0,
                w: 4,
                h: 4
            })
        );
    }

    #[test]
    fn more_strips_than_the_cap_merge_the_closest_neighbours() {
        let mut a = GlyphAtlas::new(512);
        for i in 0..12u32 {
            // Heights 10 + i keep each insert on its own shelf (no shared shelf).
            a.insert(
                AtlasPage::Mask,
                100,
                10 + i * 3,
                &vec![1; (100 * (10 + i * 3)) as usize],
            )
            .unwrap();
        }
        let mut out = Vec::new();
        a.drain_dirty(AtlasPage::Mask, 4, &mut out);
        assert_eq!(out.len(), 4, "{out:?}");
        assert!(
            out.windows(2).all(|w| w[0].y + w[0].h <= w[1].y),
            "sorted and disjoint: {out:?}"
        );
        a.drain_dirty(AtlasPage::Mask, 4, &mut out);
        assert!(out.is_empty(), "drained");
    }

    #[test]
    fn colour_inserts_use_the_rgba_page() {
        let mut a = GlyphAtlas::new(32);
        let px: Vec<u8> = (0..2 * 2 * 4).map(|i| i as u8).collect();
        let s = a.insert(AtlasPage::Color, 2, 2, &px).unwrap();
        assert_eq!(s.page, AtlasPage::Color);
        assert_eq!(
            a.take_dirty(AtlasPage::Mask),
            None,
            "the mask page is untouched"
        );
        assert_eq!(
            a.take_dirty(AtlasPage::Color),
            Some(AtlasRegion {
                x: 0,
                y: 0,
                w: 2,
                h: 2
            })
        );
        let (bytes, stride) = a.page_bytes(AtlasPage::Color);
        assert_eq!(stride, 32 * 4);
        assert_eq!(&bytes[..8], &px[..8]);
        assert_eq!(&bytes[stride as usize..stride as usize + 8], &px[8..16]);
        assert_eq!(a.bytes_per_texel(AtlasPage::Color), 4);
    }

    #[test]
    fn a_full_page_grows_and_keeps_every_slot_valid() {
        let mut a = GlyphAtlas::with_limits(16, 64);
        let first = a.insert(AtlasPage::Mask, 10, 10, &[5; 100]).unwrap();
        let _ = a.take_dirty(AtlasPage::Mask);
        // Does not fit the 16x16 page next to the first: must grow, not evict.
        let second = a.insert(AtlasPage::Mask, 10, 10, &[6; 100]).unwrap();
        assert_eq!(a.page_size(AtlasPage::Mask), 32);
        assert_eq!(a.stats().grown, 1);
        assert_eq!(a.stats().evicted_shelves, 0);
        assert!(a.is_live(&first) && a.is_live(&second));
        let (bytes, stride) = a.page_bytes(AtlasPage::Mask);
        assert_eq!(stride, 32);
        assert_eq!(
            bytes[first.y as usize * 32 + first.x as usize],
            5,
            "old pixels survive the grow"
        );
        assert_eq!(bytes[second.y as usize * 32 + second.x as usize], 6);
        assert_eq!(
            a.take_dirty(AtlasPage::Mask),
            Some(AtlasRegion {
                x: 0,
                y: 0,
                w: 32,
                h: 32
            }),
            "grown page re-uploads whole"
        );
    }

    #[test]
    fn clamping_the_device_limit_stops_growth() {
        let mut a = GlyphAtlas::with_limits(16, 4096);
        a.clamp_max_size(16);
        a.insert(AtlasPage::Mask, 10, 10, &[1; 100]).unwrap();
        assert_eq!(a.page_size(AtlasPage::Mask), 16);
        assert!(a.page_size(AtlasPage::Color) <= 16);
    }

    /// Fill a fixed page, advance the frame, and the least-recently-used
    /// shelf goes first.
    #[test]
    fn eviction_drops_the_least_recently_used_shelf_and_invalidates_its_slots() {
        let mut a = GlyphAtlas::new(16);
        // Three 14-wide rects: one shelf each (a 16-wide page holds one).
        let s1 = a.insert(AtlasPage::Mask, 14, 4, &[1; 56]).unwrap();
        a.advance_frame();
        let s2 = a.insert(AtlasPage::Mask, 14, 4, &[2; 56]).unwrap();
        a.advance_frame();
        let s3 = a.insert(AtlasPage::Mask, 14, 4, &[3; 56]).unwrap();
        a.advance_frame();
        let epoch = a.epoch();
        // Keep s1 fresh; s2 is now the oldest.
        a.touch(&s1);
        a.advance_frame();
        let s4 = a.insert(AtlasPage::Mask, 14, 4, &[4; 56]).unwrap();
        assert!(a.epoch() > epoch);
        assert!(!a.is_live(&s2), "the LRU shelf was evicted");
        assert!(a.is_live(&s1) && a.is_live(&s3) && a.is_live(&s4));
        assert_eq!((s4.x, s4.y), (s2.x, s2.y), "the evicted shelf is reused");
        assert_ne!(s4.era, s2.era);
        assert_eq!(a.stats().evicted_shelves, 1);
    }

    #[test]
    fn shelves_used_this_frame_or_pinned_are_never_evicted() {
        let mut a = GlyphAtlas::new(16);
        let s1 = a.insert(AtlasPage::Mask, 14, 4, &[1; 56]).unwrap();
        let s2 = a.insert(AtlasPage::Mask, 14, 4, &[2; 56]).unwrap();
        let s3 = a.insert(AtlasPage::Mask, 14, 4, &[3; 56]).unwrap();
        // Same frame: nothing is evictable, so the insert is refused.
        assert!(a.insert(AtlasPage::Mask, 14, 4, &[4; 56]).is_none());
        assert_eq!(a.stats().refused, 1);
        a.advance_frame();
        // A retained list still draws from s1 and s3's rows.
        let mut rows = RowSet::new();
        rows.insert(s1.y);
        rows.insert(s3.y);
        a.set_pins(&rows, &RowSet::new());
        let s4 = a.insert(AtlasPage::Mask, 14, 4, &[4; 56]).unwrap();
        assert!(a.is_live(&s1) && a.is_live(&s3), "pinned shelves survive");
        assert!(!a.is_live(&s2));
        assert_eq!(s4.y, s2.y);
    }

    #[test]
    fn evicted_shelves_are_recut_for_a_different_height() {
        let mut a = GlyphAtlas::new(16);
        let tall = a.insert(AtlasPage::Mask, 14, 12, &[1; 168]).unwrap();
        a.advance_frame();
        // 14x2 would be too small a shelf (waste rule) and a new one would not fit.
        let flat = a.insert(AtlasPage::Mask, 14, 2, &[2; 28]).unwrap();
        a.advance_frame();
        assert!(a.is_live(&flat));
        // Needs 15 rows: evicting both shelves and merging them is the only way.
        let big = a.insert(AtlasPage::Mask, 14, 14, &[3; 196]).unwrap();
        assert!(!a.is_live(&tall) && !a.is_live(&flat));
        assert!(a.is_live(&big));
        let (bytes, stride) = a.page_bytes(AtlasPage::Mask);
        assert_eq!(bytes[big.y as usize * stride as usize + big.x as usize], 3);
    }

    #[test]
    fn rows_set_semantics() {
        let mut r = RowSet::new();
        assert!(r.is_empty() && !r.intersects(0, 100));
        r.insert(70);
        assert!(
            r.intersects(70, 71)
                && r.intersects(0, 200)
                && !r.intersects(0, 70)
                && !r.intersects(71, 200)
        );
        let mut u = RowSet::new();
        u.insert(3);
        u.union_with(&r);
        assert!(u.intersects(3, 4) && u.intersects(70, 71));
        u.clear();
        assert!(u.is_empty());
    }

    #[test]
    fn dump_names_pages_shelves_and_pins() {
        let mut a = GlyphAtlas::new(32);
        let s = a.insert(AtlasPage::Mask, 8, 6, &[1; 48]).unwrap();
        let mut rows = RowSet::new();
        rows.insert(s.y);
        a.set_pins(&rows, &RowSet::new());
        let d = a.dump();
        assert!(d.starts_with("atlas frame=0 epoch=0 inserted=1"), "{d}");
        assert!(
            d.contains("mask 32x32 (max 32)") && d.contains("color 32x32"),
            "{d}"
        );
        assert!(d.contains("y=0     h=7") && d.contains("pinned"), "{d}");
    }
}
