//! Shaped UI text, cached.
//!
//! The terminal grid has its own per-cluster cache in `thegn-gfx`; this one
//! serves proportional UI text. Its contract:
//!
//! - **The key is everything that changes shaping**: text, family, size,
//!   weight and slant ([`StyleKey`]). (Keying on size alone once let Sans and
//!   Mono share a slot and mis-sized every PTY after one zoom step.)
//! - **A hit allocates nothing.** The key is hashed from borrowed parts
//!   (`&str` plus the style) and compared in place; only a miss builds a
//!   `Box<str>`.
//! - **Bounded without a hitch.** Two generations: a hit in the old one
//!   promotes the entry, and when the young one is full it becomes the old
//!   one. Nothing is ever dropped wholesale mid-frame.
//! - **Eliding to a width does not reshape every candidate prefix.** Each
//!   character is shaped once per style (cached, also what tabular numerals
//!   draw from); a cut is found by binary search over the summed advances and
//!   verified with at most a few real shapings, then the result is cached per
//!   `(text, style, max width)`.
//! - **Invalidated by what invalidates glyphs**: the text system's
//!   `generation` (a font was registered) and the atlas `epoch` (slots were
//!   evicted and may be reused). `sync` handles that at frame start; an
//!   eviction can also happen *during* a frame (a later insert evicts a shelf
//!   an earlier-cached run points at), so every hit touches its glyphs (the
//!   shelf is then not evictable this frame) and, once the epoch has moved,
//!   checks them for liveness first and reshapes a run whose slot died.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::LazyLock;

use thegn_gfx::{FontFamily, GlyphAtlas, LineMetrics, ShapedText, TextStyle, TextSystem};

use super::hash::hash_of;

/// The ellipsis drawn where text is cut.
pub const ELLIPSIS: char = '…';

/// Everything about a [`TextStyle`] that changes shaping or metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StyleKey {
    family: FontFamily,
    size_bits: u32,
    bold: bool,
    italic: bool,
}

impl From<&TextStyle> for StyleKey {
    fn from(s: &TextStyle) -> Self {
        Self {
            family: s.family,
            size_bits: s.size_px.to_bits(),
            bold: s.bold,
            italic: s.italic,
        }
    }
}

/// A hasher for keys that are already hashes.
#[derive(Default)]
struct Identity(u64);

impl Hasher for Identity {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 << 8) | u64::from(*b);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}

type Buckets<E> = HashMap<u64, Vec<E>, BuildHasherDefault<Identity>>;

/// Two-generation bounded map keyed by a precomputed hash; the caller's
/// predicate settles collisions.
struct Memo<E> {
    young: Buckets<E>,
    old: Buckets<E>,
    n_young: usize,
    cap: usize,
}

impl<E> Memo<E> {
    fn new(cap: usize) -> Self {
        Self {
            young: Buckets::default(),
            old: Buckets::default(),
            n_young: 0,
            cap,
        }
    }

    fn clear(&mut self) {
        self.young.clear();
        self.old.clear();
        self.n_young = 0;
    }

    fn len(&self) -> usize {
        self.young
            .values()
            .chain(self.old.values())
            .map(Vec::len)
            .sum()
    }

    /// The slot of the entry under hash `h` matching `eq`; an entry found
    /// in the old generation is promoted. (A slot, not a reference, so a
    /// caller can fall through to the miss path without a borrow in flight.)
    fn find(&mut self, h: u64, eq: impl Fn(&E) -> bool) -> Option<(u64, usize)> {
        if let Some(i) = self.young.get(&h).and_then(|b| b.iter().position(&eq)) {
            return Some((h, i));
        }
        let promoted = {
            let bucket = self.old.get_mut(&h)?;
            let i = bucket.iter().position(&eq)?;
            let e = bucket.swap_remove(i);
            if bucket.is_empty() {
                self.old.remove(&h);
            }
            e
        };
        self.insert(h, promoted);
        let i = self.young.get(&h).map_or(0, |b| b.len() - 1);
        Some((h, i))
    }

    /// The entry at a slot [`Self::find`] just returned.
    fn at(&self, (h, i): (u64, usize)) -> &E {
        &self.young[&h][i]
    }

    /// Drop the entry at a slot [`Self::find`] just returned.
    fn remove(&mut self, (h, i): (u64, usize)) {
        if let Some(b) = self.young.get_mut(&h) {
            b.swap_remove(i);
            if b.is_empty() {
                self.young.remove(&h);
            }
            self.n_young = self.n_young.saturating_sub(1);
        }
    }

    fn insert(&mut self, h: u64, e: E) -> &E {
        if self.n_young >= self.cap {
            self.old = std::mem::take(&mut self.young);
            self.n_young = 0;
        }
        self.n_young += 1;
        let bucket = self.young.entry(h).or_default();
        bucket.push(e);
        &bucket[bucket.len() - 1]
    }
}

struct Run {
    text: Box<str>,
    style: StyleKey,
    shaped: ShapedText,
}

struct Elided {
    text: Box<str>,
    display: Box<str>,
    style: StyleKey,
    max_bits: u32,
    shaped: ShapedText,
}

static EMPTY: LazyLock<ShapedText> = LazyLock::new(ShapedText::default);

/// Marks that attach to the previous character: never a place to cut.
fn is_combining(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036f}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{1ab0}'..='\u{1aff}' | '\u{20d0}'..='\u{20ff}')
}

/// Mark `shaped`'s shelves used this frame so they cannot be evicted before
/// it ends. With `check`, first require every slot to still be live: false
/// means a slot was evicted and the run must be reshaped.
fn revive(shaped: &ShapedText, atlas: &mut GlyphAtlas, check: bool) -> bool {
    if check && !shaped.glyphs.iter().all(|g| atlas.is_live(&g.slot)) {
        return false;
    }
    for g in &shaped.glyphs {
        atlas.touch(&g.slot);
    }
    true
}

fn run_hash(s: &str, style: &StyleKey) -> u64 {
    hash_of(&(s, style))
}

/// The UI text cache.
pub struct TextCache {
    runs: Memo<Run>,
    elided: Memo<Elided>,
    chars: HashMap<(char, StyleKey), ShapedText>,
    metrics: HashMap<StyleKey, LineMetrics>,
    generation: u64,
    epoch: u64,
    /// Shaping calls made (a warm frame makes none).
    pub misses: u64,
}

impl Default for TextCache {
    fn default() -> Self {
        Self::with_capacity(Self::DEFAULT_CAP)
    }
}

impl TextCache {
    /// Entries per generation.
    pub const DEFAULT_CAP: usize = 4096;
    const CHAR_CAP: usize = 4096;

    /// A cache keeping up to `cap` entries per generation (two generations).
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            runs: Memo::new(cap),
            elided: Memo::new(cap),
            chars: HashMap::new(),
            metrics: HashMap::new(),
            generation: 0,
            epoch: 0,
            misses: 0,
        }
    }

    /// Entries currently held (both generations).
    pub fn len(&self) -> usize {
        self.runs.len() + self.elided.len() + self.chars.len()
    }

    /// Whether nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drop everything made under an older font set or an evicted atlas.
    /// Returns whether it did (zone memos must then rebuild too).
    pub fn sync(&mut self, text: &dyn TextSystem, atlas: &GlyphAtlas) -> bool {
        if self.generation == text.generation() && self.epoch == atlas.epoch() {
            return false;
        }
        self.generation = text.generation();
        self.epoch = atlas.epoch();
        self.runs.clear();
        self.elided.clear();
        self.chars.clear();
        self.metrics.clear();
        true
    }

    /// Line metrics for `style`.
    pub fn metrics(&mut self, text: &mut dyn TextSystem, style: &TextStyle) -> LineMetrics {
        if self.generation != text.generation() {
            // `View::cell_size` can request metrics immediately after a font
            // change, before the next paint calls `sync` with the atlas.
            self.metrics.clear();
        }
        *self
            .metrics
            .entry(StyleKey::from(style))
            .or_insert_with(|| text.metrics(style))
    }

    /// `s` shaped in `style`.
    pub fn get(
        &mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        s: &str,
        style: &TextStyle,
    ) -> &ShapedText {
        let key = StyleKey::from(style);
        let h = run_hash(s, &key);
        let check = atlas.epoch() != self.epoch;
        // `find` returns a borrow tied to `self`; check presence first so the
        // miss path can mutate.
        if let Some(slot) = self.runs.find(h, |r| r.style == key && &*r.text == s) {
            if revive(&self.runs.at(slot).shaped, atlas, check) {
                return &self.runs.at(slot).shaped;
            }
            self.runs.remove(slot);
        }
        self.misses += 1;
        let shaped = text.shape(s, style, atlas);
        &self
            .runs
            .insert(
                h,
                Run {
                    text: s.into(),
                    style: key,
                    shaped,
                },
            )
            .shaped
    }

    /// The horizontal advance of `s`.
    pub fn advance(
        &mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        s: &str,
        style: &TextStyle,
    ) -> f32 {
        self.get(text, atlas, s, style).advance
    }

    /// One character shaped alone (what tabular numerals and elision are
    /// built from).
    pub fn glyph(
        &mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        c: char,
        style: &TextStyle,
    ) -> &ShapedText {
        let key = (c, StyleKey::from(style));
        let check = atlas.epoch() != self.epoch;
        if self
            .chars
            .get(&key)
            .is_some_and(|sh| !revive(sh, atlas, check))
        {
            self.chars.remove(&key);
        }
        if !self.chars.contains_key(&key) {
            if self.chars.len() >= Self::CHAR_CAP {
                self.chars.clear();
            }
            self.misses += 1;
            let mut buf = [0u8; 4];
            let shaped = text.shape(c.encode_utf8(&mut buf), style, atlas);
            self.chars.insert(key, shaped);
        }
        &self.chars[&key]
    }

    /// `s` cut with an ellipsis to fit `max_w`: `s` itself when it fits, the
    /// longest prefix whose ellipsised run fits when it does not, and nothing
    /// when not even the ellipsis fits.
    pub fn fit(
        &mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        s: &str,
        style: &TextStyle,
        max_w: f32,
    ) -> &ShapedText {
        if max_w <= 0.0 || s.is_empty() {
            return &EMPTY;
        }
        let key = StyleKey::from(style);
        let max_bits = max_w.to_bits();
        let h = hash_of(&(s, &key, max_bits));
        let check = atlas.epoch() != self.epoch;
        if let Some(slot) = self.elided.find(h, |e| {
            e.style == key && e.max_bits == max_bits && &*e.text == s
        }) {
            if revive(&self.elided.at(slot).shaped, atlas, check) {
                return &self.elided.at(slot).shaped;
            }
            self.elided.remove(slot);
        }
        if self.get(text, atlas, s, style).advance <= max_w {
            return self.get(text, atlas, s, style);
        }
        let (shaped, display) = self.elide(text, atlas, s, style, max_w);
        &self
            .elided
            .insert(
                h,
                Elided {
                    text: s.into(),
                    display: display.into(),
                    style: key,
                    max_bits,
                    shaped,
                },
            )
            .shaped
    }

    /// Like [`Self::fit`], also returning the exact string that was shaped.
    /// Recording uses this so its text projection matches the visible elision.
    pub fn fit_with_display<'a>(
        &'a mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        s: &str,
        style: &TextStyle,
        max_w: f32,
    ) -> (&'a ShapedText, String) {
        if max_w <= 0.0 || s.is_empty() {
            return (&EMPTY, String::new());
        }
        let key = StyleKey::from(style);
        let max_bits = max_w.to_bits();
        let h = hash_of(&(s, &key, max_bits));
        let check = atlas.epoch() != self.epoch;
        if let Some(slot) = self.elided.find(h, |e| {
            e.style == key && e.max_bits == max_bits && &*e.text == s
        }) {
            if revive(&self.elided.at(slot).shaped, atlas, check) {
                let entry = self.elided.at(slot);
                return (&entry.shaped, entry.display.to_string());
            }
            self.elided.remove(slot);
        }
        if self.get(text, atlas, s, style).advance <= max_w {
            return (self.get(text, atlas, s, style), s.to_string());
        }
        let (shaped, display) = self.elide(text, atlas, s, style, max_w);
        let entry = self.elided.insert(
            h,
            Elided {
                text: s.into(),
                display: display.into(),
                style: key,
                max_bits,
                shaped,
            },
        );
        (&entry.shaped, entry.display.to_string())
    }

    /// Cut points (byte offset, summed advance before it), at every place a
    /// cluster may be split.
    fn cut_points(
        &mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        s: &str,
        style: &TextStyle,
    ) -> Vec<(usize, f32)> {
        let mut out = Vec::with_capacity(s.len() + 1);
        let mut acc = 0.0f32;
        for (i, c) in s.char_indices() {
            if !is_combining(c) {
                out.push((i, acc));
            }
            acc += self.glyph(text, atlas, c, style).advance;
        }
        out
    }

    fn elide(
        &mut self,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        s: &str,
        style: &TextStyle,
        max_w: f32,
    ) -> (ShapedText, String) {
        let ell = self.glyph(text, atlas, ELLIPSIS, style).advance;
        if ell > max_w {
            return (ShapedText::default(), String::new());
        }
        let cuts = self.cut_points(text, atlas, s, style);
        // Binary search the estimate: the last cut whose summed prefix plus
        // the ellipsis fits.
        let mut k = cuts
            .partition_point(|(_, w)| w + ell <= max_w)
            .saturating_sub(1);
        let mut real = |me: &mut Self, k: usize| -> (ShapedText, String) {
            let mut cand = String::with_capacity(cuts[k].0 + ELLIPSIS.len_utf8());
            cand.push_str(&s[..cuts[k].0]);
            cand.push(ELLIPSIS);
            me.misses += 1;
            (text.shape(&cand, style, atlas), cand)
        };
        // Kerning and ligatures make the sum approximate: settle it against
        // the real shaping, shrinking while it overflows, then growing while
        // the next cut still fits.
        let mut cur = real(self, k);
        while cur.0.advance > max_w && k > 0 {
            k -= 1;
            cur = real(self, k);
        }
        while k + 1 < cuts.len() {
            let next = real(self, k + 1);
            if next.0.advance <= max_w {
                k += 1;
                cur = next;
            } else {
                break;
            }
        }
        if cur.0.advance > max_w {
            (ShapedText::default(), String::new())
        } else {
            cur
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_gfx::CosmicText;

    fn rig() -> (CosmicText, GlyphAtlas, TextCache) {
        (
            CosmicText::new(),
            GlyphAtlas::default(),
            TextCache::default(),
        )
    }

    #[test]
    fn fitted_projection_text_is_the_elided_string_that_was_shaped() {
        let (mut text, mut atlas, mut cache) = rig();
        let style = TextStyle::new(FontFamily::Sans, 14.0);
        let (_, fitted) = cache.fit_with_display(
            &mut text,
            &mut atlas,
            "visible prefix hidden suffix",
            &style,
            60.0,
        );
        assert!(fitted.starts_with("visible"), "{fitted:?}");
        assert!(fitted.ends_with(ELLIPSIS), "{fitted:?}");
        assert!(!fitted.contains("hidden suffix"), "{fitted:?}");
    }

    #[test]
    fn sans_and_mono_never_share_a_cache_slot() {
        let (mut text, mut atlas, mut cache) = rig();
        let sans = TextStyle::new(FontFamily::Sans, 13.0);
        let mono = TextStyle::new(FontFamily::Mono, 13.0);
        // Sans first (what the first chrome frame does), then Mono at the same px.
        let ms = cache.metrics(&mut text, &sans);
        let mm = cache.metrics(&mut text, &mono);
        assert_ne!(
            ms.cell_advance, mm.cell_advance,
            "the two faces have different 'M' advances"
        );
        assert_eq!(
            mm,
            text.metrics(&mono),
            "Mono metrics come from the Mono face"
        );
        let a = cache.get(&mut text, &mut atlas, "Mmm", &sans).advance;
        let b = cache.get(&mut text, &mut atlas, "Mmm", &mono).advance;
        assert_ne!(a, b);
        assert_eq!(a, text.shape("Mmm", &sans, &mut atlas).advance);
        assert_eq!(b, text.shape("Mmm", &mono, &mut atlas).advance);
        // Weight and slant are part of the key as well.
        let bold = TextStyle { bold: true, ..mono };
        let italic = TextStyle {
            italic: true,
            ..mono
        };
        assert_eq!(
            cache.get(&mut text, &mut atlas, "Mmm", &bold).advance,
            text.shape("Mmm", &bold, &mut atlas).advance
        );
        assert_eq!(
            cache.get(&mut text, &mut atlas, "Mmm", &italic).advance,
            text.shape("Mmm", &italic, &mut atlas).advance
        );
        assert_eq!(
            cache.misses, 4,
            "four distinct styles of one string are four shapings"
        );
        // And a second pass is all hits.
        for st in [sans, mono, bold, italic] {
            cache.get(&mut text, &mut atlas, "Mmm", &st);
        }
        assert_eq!(cache.misses, 4);
    }

    #[test]
    fn a_hit_allocates_nothing() {
        let (mut text, mut atlas, mut cache) = rig();
        let st = TextStyle::new(FontFamily::Sans, 13.0);
        cache.get(&mut text, &mut atlas, "worktrees", &st);
        cache.fit(
            &mut text,
            &mut atlas,
            "a branch name far too long to fit",
            &st,
            60.0,
        );
        let n = crate::ui::alloc_probe::count(|| {
            for _ in 0..50 {
                cache.get(&mut text, &mut atlas, "worktrees", &st);
                cache.fit(
                    &mut text,
                    &mut atlas,
                    "a branch name far too long to fit",
                    &st,
                    60.0,
                );
                cache.fit(&mut text, &mut atlas, "worktrees", &st, 600.0);
            }
        });
        assert_eq!(n, 0, "warm lookups must not allocate");
    }

    #[test]
    fn the_cache_is_bounded_and_keeps_recent_entries_across_a_rotation() {
        let (mut text, mut atlas, _) = rig();
        let mut cache = TextCache::with_capacity(4);
        let st = TextStyle::new(FontFamily::Sans, 12.0);
        for i in 0..40 {
            cache.get(&mut text, &mut atlas, &format!("row {i}"), &st);
        }
        assert!(cache.runs.len() <= 8, "two generations of 4");
        // The newest entry survives; an old one was dropped and is reshaped.
        let m = cache.misses;
        cache.get(&mut text, &mut atlas, "row 39", &st);
        assert_eq!(cache.misses, m);
        cache.get(&mut text, &mut atlas, "row 0", &st);
        assert_eq!(cache.misses, m + 1);
        // An entry in the old generation is promoted by a hit and so survives
        // the next rotation.
        cache.get(&mut text, &mut atlas, "row 39", &st);
        for i in 100..103 {
            cache.get(&mut text, &mut atlas, &format!("row {i}"), &st);
        }
        let m = cache.misses;
        cache.get(&mut text, &mut atlas, "row 39", &st);
        assert_eq!(cache.misses, m, "a recently used entry outlives rotation");
    }

    #[test]
    fn fitting_text_is_returned_whole_and_long_text_is_cut_with_an_ellipsis() {
        let (mut text, mut atlas, mut cache) = rig();
        let st = TextStyle::new(FontFamily::Sans, 13.0);
        let full = cache.advance(&mut text, &mut atlas, "feature/sidebar", &st);
        assert_eq!(
            cache
                .fit(&mut text, &mut atlas, "feature/sidebar", &st, full)
                .advance,
            full
        );
        let cut = cache
            .fit(&mut text, &mut atlas, "feature/sidebar", &st, full - 1.0)
            .clone();
        assert!(cut.advance <= full - 1.0 && cut.advance > 0.0);
        assert_eq!(
            cache
                .fit(&mut text, &mut atlas, "feature/sidebar", &st, 0.0)
                .glyphs
                .len(),
            0
        );
        assert_eq!(
            cache
                .fit(&mut text, &mut atlas, "feature/sidebar", &st, 1.0)
                .glyphs
                .len(),
            0,
            "not even the ellipsis fits"
        );
    }

    /// The cut is the longest prefix that really fits, checked by brute force.
    #[test]
    fn the_elided_run_is_the_longest_prefix_that_fits() {
        let (mut text, mut atlas, mut cache) = rig();
        for style in [
            TextStyle::new(FontFamily::Sans, 13.0),
            TextStyle::new(FontFamily::Mono, 12.0),
            TextStyle {
                bold: true,
                ..TextStyle::new(FontFamily::Sans, 17.0)
            },
        ] {
            for s in [
                "AVATAR WAVE To Yo",
                "The quick brown fox jumps over the lazy dog",
                "wwwwwwwwwwwwwwwwwwww",
                "iiiiiiiiiiiiiiiiiiii",
                "path/to/some/file.rs",
            ] {
                let chars: Vec<char> = s.chars().collect();
                for max_w in [30.0f32, 57.5, 96.0, 140.0, 203.0] {
                    let got = cache.fit(&mut text, &mut atlas, s, &style, max_w).advance;
                    let mut want = 0.0f32;
                    let mut any = false;
                    for k in 0..chars.len() {
                        let cand: String = chars[..k].iter().collect::<String>() + "…";
                        let w = text.shape(&cand, &style, &mut atlas).advance;
                        if w <= max_w {
                            want = w;
                            any = true;
                        }
                    }
                    let whole = text.shape(s, &style, &mut atlas).advance;
                    if whole <= max_w {
                        assert_eq!(got, whole);
                    } else if any {
                        assert_eq!(got, want, "{s:?} at {max_w} in {style:?}");
                    } else {
                        assert_eq!(got, 0.0);
                    }
                }
            }
        }
    }

    #[test]
    fn elision_does_not_reshape_every_candidate_prefix() {
        let (mut text, mut atlas, mut cache) = rig();
        let st = TextStyle::new(FontFamily::Sans, 13.0);
        let s = "a very long branch name that keeps going and going well past any sidebar width";
        // Warm the per-character shapes (a real UI has them from the full string).
        for c in s.chars().chain(std::iter::once(ELLIPSIS)) {
            cache.glyph(&mut text, &mut atlas, c, &st);
        }
        let before = cache.misses;
        cache.fit(&mut text, &mut atlas, s, &st, 150.0);
        let shaped = cache.misses - before;
        assert!(
            shaped <= 5,
            "log n would be 7 for {} chars; this takes {shaped}",
            s.chars().count()
        );
        // Dragging the width reuses the per-character table.
        let before = cache.misses;
        for w in [151.0, 152.0, 153.0, 154.0, 155.0, 156.0] {
            cache.fit(&mut text, &mut atlas, s, &st, w);
        }
        assert!(cache.misses - before <= 6 * 5);
    }

    /// One 14x4 glyph per run, packed into the real atlas, so a 16x16 page
    /// (three one-glyph shelves) is evicted by the fourth distinct run.
    struct OneShelfEach;
    impl TextSystem for OneShelfEach {
        fn shape(&mut self, text: &str, _: &TextStyle, atlas: &mut GlyphAtlas) -> ShapedText {
            let slot = atlas
                .insert(thegn_gfx::AtlasPage::Mask, 14, 4, &[text.as_bytes()[0]; 56])
                .expect("a shelf to evict");
            ShapedText {
                glyphs: vec![thegn_gfx::text::PlacedGlyph { x: 0, y: -4, slot }],
                advance: 6.0,
            }
        }
        fn metrics(&mut self, _: &TextStyle) -> LineMetrics {
            LineMetrics {
                line_height: 10.0,
                baseline: 8.0,
                cell_advance: 6.0,
            }
        }
    }

    /// R4 F2, the UI side: a hit must not hand out a run whose shelf an
    /// earlier insert of the same frame evicted, and a hit must keep its
    /// shelf from being evicted by a later one.
    #[test]
    fn a_hit_touches_its_shelf_and_a_run_whose_shelf_died_is_reshaped() {
        let (mut text, mut atlas, mut cache) =
            (OneShelfEach, GlyphAtlas::new(16), TextCache::default());
        let st = TextStyle::new(FontFamily::Sans, 13.0);
        for s in ["a", "b", "c"] {
            cache.get(&mut text, &mut atlas, s, &st);
        }
        atlas.advance_frame();
        // A hit on "b" touches its shelf, so the evicting insert below takes another one.
        let b = cache.get(&mut text, &mut atlas, "b", &st).glyphs[0].slot;
        cache.get(&mut text, &mut atlas, "d", &st);
        assert!(atlas.is_live(&b), "the touched shelf survived the eviction");
        // "a" lost its shelf to "d": a hit must reshape it rather than hand out the dead slot.
        let misses = cache.misses;
        let a = cache.get(&mut text, &mut atlas, "a", &st).glyphs[0].slot;
        assert_eq!(cache.misses, misses + 1, "reshaped");
        assert!(atlas.is_live(&a));
        let (bytes, stride) = atlas.page_bytes(thegn_gfx::AtlasPage::Mask);
        assert_eq!(
            bytes[(a.y * stride + a.x) as usize],
            b'a',
            "the slot holds 'a', not whatever reused the shelf"
        );
    }

    #[test]
    fn combining_marks_are_never_cut_from_their_base() {
        let (mut text, mut atlas, mut cache) = rig();
        let st = TextStyle::new(FontFamily::Sans, 13.0);
        let s = "e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}";
        let cuts = cache.cut_points(&mut text, &mut atlas, s, &st);
        assert!(
            cuts.iter()
                .all(|(i, _)| !is_combining(s[*i..].chars().next().unwrap()))
        );
        assert_eq!(cuts.len(), 8);
    }

    #[test]
    fn registering_a_font_or_evicting_the_atlas_invalidates_the_cache() {
        let (mut text, mut atlas, mut cache) = rig();
        let st = TextStyle::new(FontFamily::Sans, 13.0);
        assert!(!cache.sync(&text, &atlas), "nothing changed");
        cache.get(&mut text, &mut atlas, "abc", &st);
        assert!(!cache.is_empty());
        assert!(!cache.sync(&text, &atlas));
        // A text system whose generation moves.
        struct Bumped<'a>(&'a mut CosmicText);
        impl TextSystem for Bumped<'_> {
            fn shape(&mut self, t: &str, s: &TextStyle, a: &mut GlyphAtlas) -> ShapedText {
                self.0.shape(t, s, a)
            }
            fn metrics(&mut self, _: &TextStyle) -> LineMetrics {
                LineMetrics {
                    line_height: 42.0,
                    baseline: 31.0,
                    cell_advance: 17.0,
                }
            }
            fn generation(&self) -> u64 {
                1
            }
        }
        cache.metrics(&mut text, &st);
        assert_eq!(
            cache.metrics(&mut Bumped(&mut text), &st).line_height,
            42.0,
            "metrics refresh before the next paint sync"
        );
        assert!(
            cache.sync(&Bumped(&mut text), &atlas),
            "a new font set drops every shaping"
        );
        assert!(cache.is_empty());
    }
}
