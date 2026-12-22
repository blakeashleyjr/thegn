//! The hit map: what is clickable, where — registered **in the same pass
//! that paints it**.
//!
//! A [`Painter`](super::painter::Painter) pushes a [`Region`] for every
//! interactive element it draws, into the zone being built. When the zone is
//! committed its regions replace the zone's entry here. Painting and
//! hit-testing therefore cannot drift: there is one set of rectangles, and a
//! zone that is not rebuilt keeps both its instances and its regions.
//!
//! Regions live in their zone's **content space**; a scrolling zone (the
//! sidebar rows) carries its list `translate`, applied at query time, so a
//! scroll moves hit targets exactly as far as it moves pixels without any
//! rebuild. The topmost thing wins: zones by `z` then id (descending), and
//! within a zone the *last* registered region (it was painted last). A modal
//! layer captures every query: only its zone is consulted and a miss is
//! [`Probe::Outside`] (a click there dismisses it).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use thegn_gfx::Rect;

use super::id::ElementId;
use crate::hit::Hit;
use crate::layout::contains;

/// One interactive rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    /// Who.
    pub id: ElementId,
    /// Where, in the zone's content space (physical px).
    pub rect: Rect,
    /// What a click on it means to the app.
    pub hit: Hit,
    /// Disabled regions are inert and transparent: the query falls through
    /// to whatever is below.
    pub enabled: bool,
    /// Whether keyboard focus can land here (tab order = registration order).
    pub focusable: bool,
}

/// What a screen reader is told about one region, recorded by the painter
/// beside the pixels (so the spoken text is the drawn text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spoken {
    /// The region.
    pub id: ElementId,
    /// Its name; empty when only a state was recorded.
    pub name: Box<str>,
    /// On or off, for a switch.
    pub checked: Option<bool>,
}

/// One zone's regions and where the zone sits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ZoneHits {
    /// Painter's order (the display list's `z`).
    pub z: i32,
    /// The zone's scissor: nothing outside it is hittable.
    pub clip: Option<Rect>,
    /// The zone's list transform.
    pub translate: [f32; 2],
    /// Regions in paint order.
    pub regions: Vec<Region>,
    /// The spoken name of some regions, recorded by the painter from the same
    /// text it draws (only while accessibility names are wanted; empty
    /// otherwise). A region with no entry here gets a generic name.
    pub names: Vec<Spoken>,
    /// The text drawn in a zone that is read rather than operated (the
    /// panel, the status bar), when names are wanted; empty otherwise.
    pub text: Vec<super::painter::TextRun>,
}

/// The answer to a point query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Probe<'a> {
    /// An enabled region.
    Hit(&'a Region),
    /// A modal layer is open and the point is outside everything it owns.
    Outside,
    /// No region.
    Miss,
}

/// Every zone's regions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HitMap {
    zones: BTreeMap<u32, ZoneHits>,
    modal: Option<u32>,
    stamp: u64,
}

impl HitMap {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace a zone's regions and placement.
    pub fn set_zone(&mut self, zone: u32, hits: ZoneHits) {
        #[cfg(debug_assertions)]
        {
            let mut seen = std::collections::HashSet::new();
            for r in &hits.regions {
                debug_assert!(
                    seen.insert(r.id),
                    "zone {zone}: two elements registered with the same id {:?}",
                    r.id
                );
            }
        }
        self.zones.insert(zone, hits);
    }

    /// Move a zone without touching its regions (a scroll, a re-clip).
    pub fn place_zone(&mut self, zone: u32, z: i32, clip: Option<Rect>, translate: [f32; 2]) {
        if let Some(h) = self.zones.get_mut(&zone) {
            h.z = z;
            h.clip = clip;
            h.translate = translate;
        }
    }

    /// Forget a zone (its list was removed).
    pub fn remove_zone(&mut self, zone: u32) {
        self.zones.remove(&zone);
        if self.modal == Some(zone) {
            self.modal = None;
        }
    }

    /// The painter-recorded name and state of region `id` in `zone`, if any.
    pub fn spoken(&self, zone: u32, id: ElementId) -> Option<&Spoken> {
        self.zones
            .get(&zone)?
            .names
            .iter()
            .rev()
            .find(|s| s.id == id)
    }

    /// The text a read-only zone drew (see [`ZoneHits::text`]).
    pub fn zone_text(&self, zone: u32) -> &[super::painter::TextRun] {
        self.zones.get(&zone).map_or(&[], |z| z.text.as_slice())
    }

    /// The zone, if registered.
    pub fn zone(&self, zone: u32) -> Option<&ZoneHits> {
        self.zones.get(&zone)
    }

    /// Make `zone` capture every query (`None`: nothing modal).
    pub fn set_modal(&mut self, zone: Option<u32>) {
        self.modal = zone;
    }

    /// The modal zone, if any.
    pub fn modal(&self) -> Option<u32> {
        self.modal
    }

    /// The layout stamp the map was built under (see `Layout::stamp`).
    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    /// Record the layout stamp.
    pub fn set_stamp(&mut self, stamp: u64) {
        self.stamp = stamp;
    }

    /// Whether anything is registered.
    pub fn is_empty(&self) -> bool {
        self.zones.values().all(|z| z.regions.is_empty())
    }

    /// Every region with its on-screen rectangle (translate applied).
    pub fn iter(&self) -> impl Iterator<Item = (u32, &Region, Rect)> {
        self.zones.iter().flat_map(|(zone, h)| {
            h.regions.iter().map(move |r| {
                let screen = Rect::new(
                    r.rect.x + h.translate[0],
                    r.rect.y + h.translate[1],
                    r.rect.w,
                    r.rect.h,
                );
                (*zone, r, screen)
            })
        })
    }

    /// What is at `(x, y)`.
    pub fn probe(&self, x: f32, y: f32) -> Probe<'_> {
        if let Some(m) = self.modal {
            return match self.zones.get(&m).and_then(|h| Self::in_zone(h, x, y)) {
                Some(r) => Probe::Hit(r),
                None => Probe::Outside,
            };
        }
        // The topmost zone that has a region under the point: (z, id) highest.
        let mut best: Option<((i32, u32), &Region)> = None;
        for (id, h) in &self.zones {
            if let Some(r) = Self::in_zone(h, x, y) {
                let key = (h.z, *id);
                if best.is_none_or(|(k, _)| key > k) {
                    best = Some((key, r));
                }
            }
        }
        if let Some((_, r)) = best {
            return Probe::Hit(r);
        }
        Probe::Miss
    }

    fn in_zone(h: &ZoneHits, x: f32, y: f32) -> Option<&Region> {
        if h.clip.is_some_and(|c| !contains(&c, x, y)) {
            return None;
        }
        let (cx, cy) = (x - h.translate[0], y - h.translate[1]);
        h.regions
            .iter()
            .rev()
            .find(|r| r.enabled && contains(&r.rect, cx, cy))
    }

    /// The focusable regions of `zone`, in tab order.
    pub fn focus_order(&self, zone: u32) -> Vec<ElementId> {
        self.zones
            .get(&zone)
            .map(|h| {
                h.regions
                    .iter()
                    .filter(|r| r.focusable && r.enabled)
                    .map(|r| r.id)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// A map shared between the view (which writes it as it paints) and the app
/// (which reads it on pointer events). One UI thread owns both, so the lock
/// is never contended; it exists so neither side needs `&mut` to the other.
#[derive(Clone, Debug, Default)]
pub struct SharedHitMap(Arc<Mutex<HitMap>>);

impl SharedHitMap {
    /// A new, empty shared map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Lock the map. A poisoned lock is recovered: the map is rebuilt by the
    /// next paint, so stale contents are harmless.
    pub fn lock(&self) -> MutexGuard<'_, HitMap> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PartialEq for SharedHitMap {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(key: &str, r: Rect, hit: Hit) -> Region {
        Region {
            id: ElementId::new(1, key),
            rect: r,
            hit,
            enabled: true,
            focusable: true,
        }
    }

    fn zone(z: i32, regions: Vec<Region>) -> ZoneHits {
        ZoneHits {
            z,
            clip: None,
            translate: [0.0, 0.0],
            regions,
            names: Vec::new(),
            text: Vec::new(),
        }
    }

    #[test]
    fn the_last_registered_region_is_on_top_within_a_zone() {
        let mut m = HitMap::new();
        m.set_zone(
            1,
            zone(
                0,
                vec![
                    region("bg", Rect::new(0.0, 0.0, 100.0, 30.0), Hit::Masthead),
                    region("btn", Rect::new(10.0, 5.0, 20.0, 20.0), Hit::MastPanel),
                ],
            ),
        );
        assert!(matches!(m.probe(15.0, 10.0), Probe::Hit(r) if r.hit == Hit::MastPanel));
        assert!(matches!(m.probe(60.0, 10.0), Probe::Hit(r) if r.hit == Hit::Masthead));
        assert_eq!(m.probe(60.0, 80.0), Probe::Miss);
    }

    #[test]
    fn higher_zones_win_and_clip_bounds_a_zone() {
        let mut m = HitMap::new();
        m.set_zone(
            1,
            zone(
                0,
                vec![region(
                    "under",
                    Rect::new(0.0, 0.0, 100.0, 100.0),
                    Hit::Center,
                )],
            ),
        );
        m.set_zone(
            2,
            ZoneHits {
                z: 2,
                clip: Some(Rect::new(0.0, 0.0, 50.0, 50.0)),
                translate: [0.0, 0.0],
                regions: vec![region(
                    "over",
                    Rect::new(0.0, 0.0, 100.0, 100.0),
                    Hit::Status,
                )],
                names: Vec::new(),
                text: Vec::new(),
            },
        );
        assert!(matches!(m.probe(10.0, 10.0), Probe::Hit(r) if r.hit == Hit::Status));
        assert!(
            matches!(m.probe(70.0, 70.0), Probe::Hit(r) if r.hit == Hit::Center),
            "outside the clip falls through"
        );
    }

    #[test]
    fn a_scrolled_zone_moves_its_targets_without_a_rebuild() {
        let mut m = HitMap::new();
        m.set_zone(
            1,
            zone(
                0,
                vec![region(
                    "row",
                    Rect::new(0.0, 100.0, 50.0, 20.0),
                    Hit::SidebarRow(3),
                )],
            ),
        );
        assert_eq!(m.probe(10.0, 50.0), Probe::Miss);
        m.place_zone(1, 0, None, [0.0, -60.0]);
        assert!(matches!(m.probe(10.0, 50.0), Probe::Hit(r) if r.hit == Hit::SidebarRow(3)));
        assert_eq!(m.probe(10.0, 110.0), Probe::Miss);
    }

    #[test]
    fn disabled_regions_are_transparent() {
        let mut m = HitMap::new();
        let mut off = region("off", Rect::new(0.0, 0.0, 20.0, 20.0), Hit::MastPanel);
        off.enabled = false;
        m.set_zone(
            1,
            zone(
                0,
                vec![
                    region("bg", Rect::new(0.0, 0.0, 100.0, 30.0), Hit::Masthead),
                    off,
                ],
            ),
        );
        assert!(matches!(m.probe(5.0, 5.0), Probe::Hit(r) if r.hit == Hit::Masthead));
    }

    #[test]
    fn a_modal_zone_captures_every_query() {
        let mut m = HitMap::new();
        m.set_zone(
            1,
            zone(
                0,
                vec![region(
                    "under",
                    Rect::new(0.0, 0.0, 500.0, 500.0),
                    Hit::Center,
                )],
            ),
        );
        m.set_zone(
            9,
            zone(
                10,
                vec![region(
                    "item",
                    Rect::new(100.0, 100.0, 50.0, 20.0),
                    Hit::PaletteItem(0),
                )],
            ),
        );
        m.set_modal(Some(9));
        assert!(matches!(m.probe(110.0, 110.0), Probe::Hit(r) if r.hit == Hit::PaletteItem(0)));
        assert_eq!(
            m.probe(10.0, 10.0),
            Probe::Outside,
            "the pane below is unreachable"
        );
        m.remove_zone(9);
        assert_eq!(m.modal(), None);
        assert!(matches!(m.probe(10.0, 10.0), Probe::Hit(r) if r.hit == Hit::Center));
    }

    #[test]
    fn focus_order_is_registration_order_and_skips_inert_regions() {
        let mut m = HitMap::new();
        let mut a = region("a", Rect::new(0.0, 0.0, 1.0, 1.0), Hit::Tab(0));
        let b = region("b", Rect::new(2.0, 0.0, 1.0, 1.0), Hit::Tab(1));
        let mut c = region("c", Rect::new(4.0, 0.0, 1.0, 1.0), Hit::Tab(2));
        c.enabled = false;
        a.focusable = true;
        m.set_zone(1, zone(0, vec![a, b, c]));
        assert_eq!(m.focus_order(1), vec![a.id, b.id]);
        assert!(m.focus_order(7).is_empty());
    }

    #[test]
    fn the_shared_handle_is_one_map() {
        let h = SharedHitMap::new();
        let h2 = h.clone();
        h.lock().set_stamp(7);
        assert_eq!(h2.lock().stamp(), 7);
        assert_eq!(h, h2);
    }
}
