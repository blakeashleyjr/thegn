//! Zones: the unit of retained rendering, with memoisation.
//!
//! A [`Zone`] owns one display list (and the hit regions registered beside
//! it). Before building, the [`Engine`] asks the zone to hash **everything its
//! output depends on** ([`Zone::inputs`]); if the hash equals the last build's
//! the zone is not rebuilt at all — no painting, no text lookups, no scratch
//! copy, no list touched — which is cheaper than build-then-compare and is
//! what makes an unchanged `Full` frame upload nothing.
//!
//! A forgotten input would show a stale pixel, so the engine has a **verify
//! mode** (on in every test): a memo hit is built anyway and compared with
//! what the scene holds; a mismatch panics naming the zone. The zone's
//! placement (z, clip, translate) is *not* an input — a scroll or re-clip
//! updates the list and the hit map in place without a rebuild.

use std::collections::{BTreeMap, HashMap};

use thegn_gfx::{DisplayList, GlyphAtlas, ListId, Rect, Scene, TextSystem};
use thegn_ui_core::PaneId;

use super::hash::InputHasher;
use super::hit_map::{Region, SharedHitMap, Spoken, ZoneHits};
use super::painter::{Interaction, Painter, TextRun};
use super::text_cache::TextCache;
use super::tokens::Tokens;
use crate::app::App;
use crate::layout::Layout;
use crate::view::{StatusFacts, ViewStats};

/// Zones whose drawn text is read, not operated (the panel, the status bar):
/// their text runs are kept for the accessibility tree while names are on.
pub const READ_ONLY_ZONES: [u32; 2] = [16, 17];

/// What the pane painter drew for a pane (fit-to-pane may shrink the font).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaneDrawn {
    /// Font size actually used (physical px).
    pub px: f32,
    /// Cell size at that font.
    pub cell: (f32, f32),
}

/// Everything a zone may read while hashing and building.
pub struct BuildCx<'a> {
    /// The app state.
    pub app: &'a App,
    /// The layout for it.
    pub layout: &'a Layout,
    /// What the shell knows (status bar).
    pub facts: &'a StatusFacts,
    /// Tokens for this scale and theme.
    pub tokens: &'a Tokens,
    /// Hover / press / focus.
    pub ix: &'a Interaction,
    /// Each visible pane's drawn font and cell.
    pub panes: &'a HashMap<PaneId, PaneDrawn>,
    /// The base terminal font size (physical px).
    pub base_px: f32,
    /// The element whose tooltip is showing and where it was painted.
    pub tooltip: Option<(crate::hit::Hit, Rect)>,
}

/// Where a zone's list sits (not an input: changing it never rebuilds).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// Painter's order.
    pub z: i32,
    /// Scissor.
    pub clip: Option<Rect>,
    /// List transform.
    pub translate: [f32; 2],
}

/// The per-list uniform state a zone animates: never a build input.
#[derive(Clone, Copy)]
struct Look {
    opacity: f32,
    offset: [f32; 2],
}

/// A retained, memoised chunk of UI.
pub trait Zone {
    /// The list (and hit-map zone) this zone owns.
    fn list(&self) -> ListId;

    /// A name for diagnostics.
    fn name(&self) -> &'static str;

    /// Where the list sits now, or `None` when the zone has nothing to show
    /// (its list and regions are dropped).
    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement>;

    /// Hash every input of [`Self::build`]. `&mut self` so a zone can keep
    /// change detectors (a version that bumps when a cloned value differs).
    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher);

    /// Paint the zone and register its interactive elements.
    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>);

    /// The list's opacity (a fade). Like [`Placement`] it is a per-list
    /// uniform, never a build input: animating it rebuilds nothing.
    fn opacity(&mut self, _cx: &BuildCx<'_>) -> f32 {
        1.0
    }

    /// A purely visual offset added to the list's translate (a slide-in).
    /// Hit regions do **not** follow it: a click during a 160 ms slide lands
    /// where the element is about to be, and the hit map keeps agreeing with
    /// the layout.
    fn motion_offset(&mut self, _cx: &BuildCx<'_>) -> [f32; 2] {
        [0.0, 0.0]
    }
}

/// A value whose changes are detected by comparison: [`Tracked::version`]
/// bumps whenever the observed value differs from the last one seen. Lets a
/// zone put a large input (the sidebar rows, the panel data) into its hash
/// without a `Hash` impl.
#[derive(Clone, Debug, Default)]
pub struct Tracked<T> {
    last: Option<T>,
    version: u64,
}

impl<T: PartialEq + Clone> Tracked<T> {
    /// A fresh tracker.
    pub fn new() -> Self {
        Self {
            last: None,
            version: 0,
        }
    }

    /// Observe `v`; the version after observing.
    pub fn observe(&mut self, v: &T) -> u64 {
        if self.last.as_ref() != Some(v) {
            self.last = Some(v.clone());
            self.version += 1;
        }
        self.version
    }
}

/// The retained-rendering engine: caches, the scratch list, the memo and the
/// shared hit map.
pub struct Engine {
    /// UI text.
    pub cache: TextCache,
    scratch: DisplayList,
    regions: Vec<Region>,
    memo: HashMap<ListId, u64>,
    /// The hit map, shared with the app.
    pub hits: SharedHitMap,
    /// Build a memo hit anyway and compare (tests).
    pub verify: bool,
    trace_on: bool,
    trace_scratch: Vec<TextRun>,
    traces: BTreeMap<ListId, Vec<TextRun>>,
    salt: u64,
    /// Whether painters record region names (a screen reader is listening, or
    /// a test wants them).
    names_on: bool,
    names: Vec<Spoken>,
    transcript: Vec<TextRun>,
    /// Zones rebuilt into scratch.
    pub built: u64,
    /// Zones whose instances changed.
    pub changed: u64,
    /// Zones skipped by their memo.
    pub skipped: u64,
}

impl Engine {
    /// An engine writing hit regions into `hits`.
    pub fn new(hits: SharedHitMap) -> Self {
        Self {
            cache: TextCache::default(),
            scratch: DisplayList::default(),
            regions: Vec::new(),
            memo: HashMap::new(),
            hits,
            verify: false,
            trace_on: false,
            trace_scratch: Vec::new(),
            traces: BTreeMap::new(),
            salt: 0,
            names_on: false,
            names: Vec::new(),
            transcript: Vec::new(),
            built: 0,
            changed: 0,
            skipped: 0,
        }
    }

    /// Record region names while painting. Part of the memo salt, so turning
    /// it on rebuilds every zone on the next frame.
    pub fn set_names(&mut self, on: bool) {
        self.names_on = on;
    }

    /// Record every zone's text runs (goldens).
    pub fn set_trace(&mut self, on: bool) {
        if on && !self.trace_on {
            // Capture needs every retained list, including memoized zones, to
            // be painted once with the recorder listening.
            self.memo.clear();
        }
        self.trace_on = on;
        self.traces.clear();
    }

    /// The text runs of the last build of `list` (when tracing).
    pub fn trace(&self, list: ListId) -> &[TextRun] {
        self.traces.get(&list).map_or(&[], Vec::as_slice)
    }

    /// The most recently painted text inputs, keyed by retained display list.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn traces(&self) -> impl Iterator<Item = (ListId, &[TextRun])> {
        self.traces.iter().map(|(id, runs)| (*id, runs.as_slice()))
    }

    /// Start a frame: drop what the text system or atlas invalidated, and
    /// every memo with it (their lists hold glyph slots). `token_epoch`
    /// changes with the scale or theme.
    pub fn begin(&mut self, text: &dyn TextSystem, atlas: &GlyphAtlas, token_epoch: u64) {
        self.cache.sync(text, atlas);
        let salt = {
            let mut h = InputHasher::new();
            h.put(&text.generation())
                .put(&atlas.epoch())
                .put(&token_epoch)
                .put(&self.names_on);
            h.finish()
        };
        if salt != self.salt {
            self.salt = salt;
            self.memo.clear();
        }
    }

    /// Update one zone: skip it, or rebuild and commit it.
    pub fn run(
        &mut self,
        zone: &mut dyn Zone,
        cx: &BuildCx<'_>,
        text: &mut dyn TextSystem,
        atlas: &mut GlyphAtlas,
        scene: &mut Scene,
    ) {
        let id = zone.list();
        let ListId::Zone(n) = id else { return };
        let Some(place) = zone.placement(cx) else {
            scene.remove(id);
            self.memo.remove(&id);
            self.hits.lock().remove_zone(n);
            return;
        };
        let look = Look {
            opacity: zone.opacity(cx),
            offset: zone.motion_offset(cx),
        };
        let key = {
            let mut h = InputHasher::new();
            h.put(&self.salt);
            zone.inputs(cx, &mut h);
            h.finish()
        };
        let memo_hit = self.memo.get(&id) == Some(&key) && scene.list(id).is_some();
        if memo_hit && !self.verify {
            self.skipped += 1;
            self.place(scene, n, id, place, look);
            return;
        }

        self.scratch.clear();
        self.regions.clear();
        self.names.clear();
        self.transcript.clear();
        self.trace_scratch.clear();
        {
            let mut p = Painter::new(
                n,
                cx.tokens,
                cx.ix,
                &mut self.cache,
                text,
                atlas,
                &mut self.scratch,
                &mut self.regions,
                place.clip,
            )
            .with_trace(self.trace_on.then_some(&mut self.trace_scratch))
            .with_names(self.names_on.then_some(&mut self.names))
            .with_transcript(
                (self.names_on && READ_ONLY_ZONES.contains(&n)).then_some(&mut self.transcript),
            );
            zone.build(&mut p, cx);
        }

        if memo_hit {
            // Verify mode: the memo said "unchanged"; prove it.
            self.skipped += 1;
            let list = scene.list(id);
            let same_list = list.is_some_and(|l| {
                l.quads() == self.scratch.quads() && l.glyphs() == self.scratch.glyphs()
            });
            let same_hits = self
                .hits
                .lock()
                .zone(n)
                .is_some_and(|h| h.regions == self.regions);
            assert!(
                same_list && same_hits,
                "zone `{}` was memoised as unchanged but its output differs (list equal: {same_list}, hit regions equal: {same_hits}); \
                 a build input is missing from `inputs`",
                zone.name()
            );
            self.place(scene, n, id, place, look);
            return;
        }

        self.built += 1;
        let list = scene.list_mut(id);
        list.z = place.z;
        list.clip = place.clip;
        list.translate = [
            place.translate[0] + look.offset[0],
            place.translate[1] + look.offset[1],
        ];
        list.opacity = look.opacity;
        if list.quads() != self.scratch.quads() || list.glyphs() != self.scratch.glyphs() {
            self.changed += 1;
            list.clear();
            for q in self.scratch.quads() {
                list.push_quad(*q);
            }
            for g in self.scratch.glyphs() {
                list.push_glyph(*g);
            }
        }
        self.hits.lock().set_zone(
            n,
            ZoneHits {
                z: place.z,
                clip: place.clip,
                translate: place.translate,
                regions: std::mem::take(&mut self.regions),
                names: std::mem::take(&mut self.names),
                text: std::mem::take(&mut self.transcript),
            },
        );
        if self.trace_on {
            self.traces
                .insert(id, std::mem::take(&mut self.trace_scratch));
        }
        self.memo.insert(id, key);
    }

    fn place(&mut self, scene: &mut Scene, n: u32, id: ListId, place: Placement, look: Look) {
        let list = scene.list_mut(id);
        list.z = place.z;
        list.clip = place.clip;
        list.translate = [
            place.translate[0] + look.offset[0],
            place.translate[1] + look.offset[1],
        ];
        list.opacity = look.opacity;
        self.hits
            .lock()
            .place_zone(n, place.z, place.clip, place.translate);
    }

    /// Forget a list (and its regions) without a placement.
    pub fn drop_zone(&mut self, scene: &mut Scene, id: ListId) {
        if let ListId::Zone(n) = id {
            scene.remove(id);
            self.memo.remove(&id);
            self.hits.lock().remove_zone(n);
        }
    }

    /// Mirror the counters into view stats.
    pub fn fill_stats(&self, s: &mut ViewStats) {
        s.zones_built = self.built;
        s.zones_changed = self.changed;
        s.zones_skipped = self.skipped;
        s.shaped = self.cache.misses;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_versions_bump_only_when_the_value_changes() {
        let mut t: Tracked<Vec<u32>> = Tracked::new();
        let v1 = t.observe(&vec![1, 2]);
        assert_eq!(t.observe(&vec![1, 2]), v1, "same value, same version");
        let v2 = t.observe(&vec![1, 2, 3]);
        assert_ne!(v2, v1);
        assert_eq!(t.observe(&vec![1, 2, 3]), v2);
        assert_ne!(t.observe(&vec![1, 2]), v2, "going back is still a change");
    }
}
