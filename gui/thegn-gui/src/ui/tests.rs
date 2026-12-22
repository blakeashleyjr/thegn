//! Cross-module tests of the widget layer: painter and hit map agree,
//! zones memoise, and the engine catches a forgotten input.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use thegn_gfx::{CosmicText, GlyphAtlas, ListId, Rect, Scene};

use super::hash::InputHasher;
use super::hit_map::{HitMap, Probe, SharedHitMap, ZoneHits};
use super::painter::{Interaction, Painter};
use super::testkit::Harness;
use super::tokens::{Tokens, z};
use super::widgets::{Control, Icon};
use super::zone::{BuildCx, Engine, Placement, Zone};
use crate::app::{App, UiEvent};
use crate::hit::Hit;
use crate::theme::Theme;
use crate::view::StatusFacts;

/// A small deterministic generator (no external crate needed).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, n: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % u64::from(n)) as u32
    }
}

/// Property: for random scenes of interactive elements, every painted
/// element has exactly one registered region, that region contains the
/// painted rectangle's centre, and the hit map resolves that centre to it.
#[test]
fn every_painted_interactive_element_has_exactly_one_region_containing_its_centre() {
    let mut rng = Lcg(0x5eed);
    for scale in [1.0f32, 1.5, 2.65] {
        for scene in 0..20 {
            let mut h = Harness::new(scale);
            // Elements on a grid with a 56 px pitch so grown hit targets never overlap.
            let n = 1 + rng.next(40) as usize;
            let mut placed: Vec<(Rect, Hit)> = Vec::new();
            for i in 0..n {
                let (col, row) = ((i % 8) as f32, (i / 8) as f32);
                let side = 8.0 + rng.next(40) as f32; // 8..48: some below the minimum hit size
                let jx = rng.next(8) as f32;
                let r = Rect::new(
                    (col * 56.0 + jx) * scale,
                    (row * 56.0 + jx) * scale,
                    side * scale,
                    side * scale,
                );
                placed.push((r, Hit::Tab(i)));
            }
            let kinds: Vec<u32> = (0..n).map(|_| rng.next(3)).collect();
            h.paint(|p| {
                for (i, (r, hit)) in placed.iter().enumerate() {
                    let c = Control::new(p.id(&("e", i)), *r, *hit);
                    match kinds[i] {
                        0 => {
                            p.icon_button(c, Icon::Plus, p.roles().text_2);
                        }
                        1 => {
                            p.toggle(c, i % 2 == 0);
                        }
                        _ => {
                            p.chip(c, "x", p.roles().info, false);
                        }
                    }
                }
            });
            let mut map = HitMap::new();
            map.set_zone(
                1,
                ZoneHits {
                    z: 0,
                    clip: None,
                    translate: [0.0; 2],
                    regions: h.regions.clone(),
                    names: Vec::new(),
                    text: Vec::new(),
                },
            );
            assert_eq!(
                h.regions.len(),
                n,
                "scale {scale} scene {scene}: one region per element"
            );
            for (i, (r, hit)) in placed.iter().enumerate() {
                let id = ElementIdOf::of(&h, i);
                let mine: Vec<_> = h.regions.iter().filter(|g| g.id == id).collect();
                assert_eq!(mine.len(), 1, "element {i} has exactly one region");
                let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
                assert!(
                    mine[0].rect.x <= cx
                        && cx < mine[0].rect.x + mine[0].rect.w
                        && mine[0].rect.y <= cy
                        && cy < mine[0].rect.y + mine[0].rect.h,
                    "element {i}: region {:?} contains the centre of {r:?}",
                    mine[0].rect
                );
                assert!(
                    matches!(map.probe(cx, cy), Probe::Hit(g) if g.hit == *hit && g.id == id),
                    "element {i} resolves at its centre"
                );
            }
        }
    }
}

/// Recomputes the id a scene element was registered under.
struct ElementIdOf;

impl ElementIdOf {
    fn of(_h: &Harness, i: usize) -> super::id::ElementId {
        super::id::ElementId::new(1, &("e", i))
    }
}

#[test]
fn small_controls_grow_to_the_minimum_hit_target_but_never_past_their_bounds() {
    let mut h = Harness::new(1.0);
    h.paint(|p| {
        let id = p.id("small");
        p.icon_button(
            Control::new(id, Rect::new(100.0, 100.0, 20.0, 20.0), Hit::NewTab),
            Icon::Plus,
            p.roles().text,
        );
    });
    let r = h.regions[0].rect;
    assert_eq!(
        (r.w, r.h),
        (24.0, 24.0),
        "20 px icon button is a 24 px target"
    );
    assert_eq!((r.x, r.y), (98.0, 98.0), "grown around its centre");
    // Bounded by the zone clip.
    let mut h2 = Harness::new(1.0);
    let bounds = Rect::new(100.0, 100.0, 20.0, 20.0);
    h2.list.clear();
    {
        let mut p = Painter::new(
            1,
            &h2.tokens,
            &h2.ix,
            &mut h2.cache,
            &mut h2.text,
            &mut h2.atlas,
            &mut h2.list,
            &mut h2.regions,
            Some(bounds),
        );
        let id = p.id("clipped");
        p.icon_button(
            Control::new(id, bounds, Hit::NewTab),
            Icon::Plus,
            p.roles().text,
        );
    }
    assert_eq!(h2.regions[0].rect, bounds);
}

/// A zone whose output depends on a shared cell; whether it declares the
/// dependency is the point of the test.
struct Toy {
    cell: Rc<Cell<f32>>,
    declare: bool,
    translate: [f32; 2],
}

impl Zone for Toy {
    fn list(&self) -> ListId {
        ListId::Zone(77)
    }
    fn name(&self) -> &'static str {
        "toy"
    }
    fn placement(&mut self, _cx: &BuildCx<'_>) -> Option<Placement> {
        Some(Placement {
            z: z::CHROME,
            clip: None,
            translate: self.translate,
        })
    }
    fn inputs(&mut self, _cx: &BuildCx<'_>, h: &mut InputHasher) {
        if self.declare {
            h.f32(self.cell.get());
        }
    }
    fn build(&mut self, p: &mut Painter<'_>, _cx: &BuildCx<'_>) {
        let c = p.roles().accent;
        p.fill(Rect::new(0.0, 0.0, 10.0 + self.cell.get(), 10.0), c);
        let id = p.id("btn");
        p.area(id, Rect::new(0.0, 0.0, 10.0, 10.0), Hit::Masthead);
    }
}

struct EngineRig {
    engine: Engine,
    scene: Scene,
    text: CosmicText,
    atlas: GlyphAtlas,
    app: App,
    tokens: Tokens,
}

impl EngineRig {
    fn new() -> Self {
        let mut app = App::new(Theme::default(), true);
        app.update(UiEvent::Resized {
            width: 800,
            height: 600,
        });
        let tokens = Tokens::new(1.0, &app.theme);
        Self {
            engine: Engine::new(SharedHitMap::new()),
            scene: Scene::new(),
            text: CosmicText::new(),
            atlas: GlyphAtlas::default(),
            app,
            tokens,
        }
    }

    fn run(&mut self, zone: &mut dyn Zone) {
        let layout = self.app.layout();
        let facts = StatusFacts::default();
        let ix = Interaction::default();
        let panes = HashMap::new();
        let cx = BuildCx {
            app: &self.app,
            layout: &layout,
            facts: &facts,
            tokens: &self.tokens,
            ix: &ix,
            panes: &panes,
            base_px: 14.0,
            tooltip: None,
        };
        self.engine.begin(&self.text, &self.atlas, 0);
        self.engine
            .run(zone, &cx, &mut self.text, &mut self.atlas, &mut self.scene);
    }

    fn generation(&self) -> u64 {
        self.scene
            .list(ListId::Zone(77))
            .map_or(0, |l| l.generation())
    }
}

#[test]
fn unchanged_inputs_leave_the_list_untouched_and_changed_inputs_rebuild() {
    let mut r = EngineRig::new();
    let cell = Rc::new(Cell::new(0.0));
    let mut z = Toy {
        cell: cell.clone(),
        declare: true,
        translate: [0.0; 2],
    };
    r.run(&mut z);
    let gen0 = r.generation();
    assert_eq!((r.engine.built, r.engine.skipped), (1, 0));
    for _ in 0..5 {
        r.run(&mut z);
    }
    assert_eq!(
        (r.engine.built, r.engine.skipped),
        (1, 5),
        "five unchanged frames build nothing"
    );
    assert_eq!(
        r.generation(),
        gen0,
        "unchanged inputs => list untouched => zero uploads"
    );
    cell.set(4.0);
    r.run(&mut z);
    assert_eq!(r.engine.built, 2);
    assert_ne!(r.generation(), gen0);
}

#[test]
fn moving_a_zone_updates_its_transform_and_hit_regions_without_a_rebuild() {
    let mut r = EngineRig::new();
    let cell = Rc::new(Cell::new(0.0));
    let mut z = Toy {
        cell,
        declare: true,
        translate: [0.0; 2],
    };
    r.run(&mut z);
    let gen0 = r.generation();
    z.translate = [0.0, -40.0];
    r.run(&mut z);
    assert_eq!(r.engine.built, 1, "a scroll is not a rebuild");
    assert_eq!(r.generation(), gen0);
    assert_eq!(
        r.scene.list(ListId::Zone(77)).unwrap().translate,
        [0.0, -40.0]
    );
    let map = r.engine.hits.lock();
    assert!(
        matches!(map.probe(5.0, -35.0), Probe::Hit(g) if g.hit == Hit::Masthead),
        "the region rode the transform"
    );
    assert_eq!(map.probe(5.0, 5.0), Probe::Miss);
}

#[test]
#[should_panic(expected = "memoised as unchanged")]
fn verify_mode_catches_a_zone_that_forgot_an_input() {
    let mut r = EngineRig::new();
    r.engine.verify = true;
    let cell = Rc::new(Cell::new(0.0));
    let mut z = Toy {
        cell: cell.clone(),
        declare: false,
        translate: [0.0; 2],
    };
    r.run(&mut z);
    cell.set(9.0);
    r.run(&mut z);
}

#[test]
fn verify_mode_passes_a_zone_that_declares_its_inputs() {
    let mut r = EngineRig::new();
    r.engine.verify = true;
    let cell = Rc::new(Cell::new(0.0));
    let mut z = Toy {
        cell: cell.clone(),
        declare: true,
        translate: [0.0; 2],
    };
    r.run(&mut z);
    cell.set(9.0);
    r.run(&mut z);
    r.run(&mut z);
}

#[test]
fn an_absent_zone_drops_its_list_and_regions() {
    struct Gone;
    impl Zone for Gone {
        fn list(&self) -> ListId {
            ListId::Zone(77)
        }
        fn name(&self) -> &'static str {
            "gone"
        }
        fn placement(&mut self, _: &BuildCx<'_>) -> Option<Placement> {
            None
        }
        fn inputs(&mut self, _: &BuildCx<'_>, _: &mut InputHasher) {}
        fn build(&mut self, _: &mut Painter<'_>, _: &BuildCx<'_>) {}
    }
    let mut r = EngineRig::new();
    let mut z = Toy {
        cell: Rc::new(Cell::new(0.0)),
        declare: true,
        translate: [0.0; 2],
    };
    r.run(&mut z);
    assert!(r.scene.list(ListId::Zone(77)).is_some() && r.engine.hits.lock().zone(77).is_some());
    r.run(&mut Gone);
    assert!(r.scene.list(ListId::Zone(77)).is_none() && r.engine.hits.lock().zone(77).is_none());
}

#[test]
fn a_changed_atlas_epoch_or_token_epoch_invalidates_every_memo() {
    let mut r = EngineRig::new();
    let mut z = Toy {
        cell: Rc::new(Cell::new(0.0)),
        declare: true,
        translate: [0.0; 2],
    };
    r.run(&mut z);
    r.run(&mut z);
    assert_eq!(r.engine.built, 1);
    // A different token epoch (scale or theme change) rebuilds.
    let layout = r.app.layout();
    let facts = StatusFacts::default();
    let ix = Interaction::default();
    let panes = HashMap::new();
    let cx = BuildCx {
        app: &r.app,
        layout: &layout,
        facts: &facts,
        tokens: &r.tokens,
        ix: &ix,
        panes: &panes,
        base_px: 14.0,
        tooltip: None,
    };
    r.engine.begin(&r.text, &r.atlas, 1);
    r.engine
        .run(&mut z, &cx, &mut r.text, &mut r.atlas, &mut r.scene);
    assert_eq!(r.engine.built, 2);
}
