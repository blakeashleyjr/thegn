//! Overlay layers: palette, menus, modals, toasts, tooltips.
//!
//! A [`Layer`] is a zone that floats above the page. The stack decides how a
//! layer interacts with the rest:
//!
//! | kind      | captures pointer | click outside | takes focus |
//! |-----------|------------------|---------------|-------------|
//! | `Modal`   | yes (scrim)      | dismisses     | traps       |
//! | `Menu`    | yes              | dismisses     | traps       |
//! | `Toast`   | no               | —             | no          |
//! | `Tooltip` | no               | —             | no          |
//!
//! Each layer has its own display list, so the panes underneath stay
//! incremental while one is open. The topmost capturing layer is installed
//! as the hit map's modal zone, and its focusable regions form the focus
//! scope Tab cycles within (a **focus trap**).

use super::hit_map::{HitMap, Probe};
use super::id::ElementId;

/// What a layer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerKind {
    /// A dialog or the palette: scrim, captures everything, traps focus.
    Modal,
    /// A popup menu: captures the pointer and focus until dismissed.
    Menu,
    /// A transient notice: never captures.
    Toast,
    /// A hover hint: never captures.
    Tooltip,
}

impl LayerKind {
    /// Whether pointer events outside the layer are swallowed.
    pub fn captures(self) -> bool {
        matches!(self, Self::Modal | Self::Menu)
    }

    /// Whether a click outside closes it.
    pub fn dismisses_on_outside(self) -> bool {
        self.captures()
    }

    /// Whether focus is confined to it.
    pub fn traps_focus(self) -> bool {
        self.captures()
    }
}

/// One floating layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layer {
    /// The zone number of the layer's content (its hit-map zone).
    pub zone: u32,
    /// What it is.
    pub kind: LayerKind,
    /// Painter's order (`tokens::z`).
    pub z: i32,
}

/// The ordered stack of open layers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerStack {
    layers: Vec<Layer>,
}

/// What a pointer press means to the layers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Routed {
    /// Not captured: the page below handles it.
    Pass,
    /// Inside a layer's own content.
    Inside,
    /// Outside the capturing layer and it dismisses: close this zone's layer.
    Dismiss(u32),
    /// Outside the capturing layer, which stays open; the press is swallowed.
    Swallow,
}

impl LayerStack {
    /// An empty stack.
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a layer (kept sorted by `z`, then insertion order).
    pub fn push(&mut self, layer: Layer) {
        self.layers.retain(|l| l.zone != layer.zone);
        let at = self.layers.partition_point(|l| l.z <= layer.z);
        self.layers.insert(at, layer);
    }

    /// Close the layer of `zone`.
    pub fn close(&mut self, zone: u32) {
        self.layers.retain(|l| l.zone != zone);
    }

    /// Layers bottom to top.
    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }

    /// The topmost layer that captures the pointer.
    pub fn capturing(&self) -> Option<&Layer> {
        self.layers.iter().rev().find(|l| l.kind.captures())
    }

    /// Install the capturing layer on the hit map.
    pub fn apply(&self, map: &mut HitMap) {
        map.set_modal(self.capturing().map(|l| l.zone));
    }

    /// Route a press that probed as `probe`.
    pub fn route(&self, probe: Probe<'_>) -> Routed {
        let Some(top) = self.capturing() else {
            return Routed::Pass;
        };
        match probe {
            Probe::Hit(_) => Routed::Inside,
            Probe::Outside | Probe::Miss if top.kind.dismisses_on_outside() => {
                Routed::Dismiss(top.zone)
            }
            Probe::Outside | Probe::Miss => Routed::Swallow,
        }
    }

    /// The focus scope of the topmost focus-trapping layer.
    pub fn focus_scope(&self, map: &HitMap) -> Option<FocusScope> {
        let top = self.layers.iter().rev().find(|l| l.kind.traps_focus())?;
        Some(FocusScope::new(map.focus_order(top.zone)))
    }
}

/// An ordered set of focusable elements; moving past either end wraps, so
/// focus cannot leave it.
#[derive(Clone, Debug, PartialEq)]
pub struct FocusScope {
    order: Vec<ElementId>,
}

impl FocusScope {
    /// A scope over `order`.
    pub fn new(order: Vec<ElementId>) -> Self {
        Self { order }
    }

    /// The members.
    pub fn members(&self) -> &[ElementId] {
        &self.order
    }

    /// Whether `id` is inside.
    pub fn contains(&self, id: ElementId) -> bool {
        self.order.contains(&id)
    }

    /// The element after (or, `reverse`, before) `current`, wrapping. From
    /// outside the scope — or no focus — it enters at the first (last).
    pub fn step(&self, current: Option<ElementId>, reverse: bool) -> Option<ElementId> {
        let n = self.order.len();
        if n == 0 {
            return None;
        }
        let at = current.and_then(|c| self.order.iter().position(|x| *x == c));
        let i = match (at, reverse) {
            (None, false) => 0,
            (None, true) => n - 1,
            (Some(i), false) => (i + 1) % n,
            (Some(i), true) => (i + n - 1) % n,
        };
        Some(self.order[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hit::Hit;
    use crate::ui::hit_map::{Region, ZoneHits};
    use thegn_gfx::Rect;

    fn region(key: &str, x: f32, hit: Hit) -> Region {
        Region {
            id: ElementId::new(9, key),
            rect: Rect::new(x, 0.0, 10.0, 10.0),
            hit,
            enabled: true,
            focusable: true,
        }
    }

    fn modal_map() -> (HitMap, LayerStack) {
        let mut map = HitMap::new();
        map.set_zone(
            1,
            ZoneHits {
                z: 0,
                clip: None,
                translate: [0.0; 2],
                regions: vec![region("page", 0.0, Hit::Center)],
                names: Vec::new(),
                text: Vec::new(),
            },
        );
        map.set_zone(
            9,
            ZoneHits {
                z: 10,
                clip: None,
                translate: [0.0; 2],
                regions: vec![
                    region("a", 100.0, Hit::PaletteItem(0)),
                    region("b", 120.0, Hit::PaletteItem(1)),
                    region("c", 140.0, Hit::PaletteItem(2)),
                ],
                names: Vec::new(),
                text: Vec::new(),
            },
        );
        let mut s = LayerStack::new();
        s.push(Layer {
            zone: 9,
            kind: LayerKind::Modal,
            z: 10,
        });
        s.apply(&mut map);
        (map, s)
    }

    #[test]
    fn layers_stay_sorted_by_z_and_a_zone_opens_once() {
        let mut s = LayerStack::new();
        s.push(Layer {
            zone: 3,
            kind: LayerKind::Tooltip,
            z: 12,
        });
        s.push(Layer {
            zone: 1,
            kind: LayerKind::Modal,
            z: 10,
        });
        s.push(Layer {
            zone: 2,
            kind: LayerKind::Menu,
            z: 8,
        });
        s.push(Layer {
            zone: 1,
            kind: LayerKind::Modal,
            z: 10,
        });
        let zones: Vec<u32> = s.layers().iter().map(|l| l.zone).collect();
        assert_eq!(zones, vec![2, 1, 3]);
        assert_eq!(
            s.capturing().map(|l| l.zone),
            Some(1),
            "the tooltip never captures"
        );
        s.close(1);
        assert_eq!(s.capturing().map(|l| l.zone), Some(2));
        s.close(2);
        assert_eq!(s.capturing(), None);
    }

    #[test]
    fn a_modal_swallows_the_page_and_a_click_outside_dismisses_it() {
        let (map, s) = modal_map();
        assert_eq!(
            s.route(map.probe(5.0, 5.0)),
            Routed::Dismiss(9),
            "the page below is out of reach; the click closes the layer"
        );
        assert_eq!(s.route(map.probe(101.0, 5.0)), Routed::Inside);
        assert_eq!(s.route(map.probe(500.0, 500.0)), Routed::Dismiss(9));
        let mut m = map.clone();
        m.set_modal(None);
        assert_eq!(
            LayerStack::new().route(m.probe(5.0, 5.0)),
            Routed::Pass,
            "no layers: the page handles it"
        );
    }

    #[test]
    fn the_layer_kind_table() {
        for k in [LayerKind::Modal, LayerKind::Menu] {
            assert!(k.captures() && k.dismisses_on_outside() && k.traps_focus());
        }
        for k in [LayerKind::Toast, LayerKind::Tooltip] {
            assert!(!k.captures() && !k.dismisses_on_outside() && !k.traps_focus());
        }
    }

    #[test]
    fn focus_is_trapped_inside_the_modal_and_wraps() {
        let (map, s) = modal_map();
        let scope = s.focus_scope(&map).unwrap();
        let (a, b, c) = (
            ElementId::new(9, "a"),
            ElementId::new(9, "b"),
            ElementId::new(9, "c"),
        );
        assert_eq!(scope.members(), &[a, b, c]);
        assert_eq!(scope.step(None, false), Some(a), "enters at the first");
        assert_eq!(
            scope.step(None, true),
            Some(c),
            "shift-tab enters at the last"
        );
        assert_eq!(scope.step(Some(a), false), Some(b));
        assert_eq!(scope.step(Some(c), false), Some(a), "wraps forward");
        assert_eq!(scope.step(Some(a), true), Some(c), "wraps back");
        let page = ElementId::new(1, "page");
        assert!(!scope.contains(page));
        assert_eq!(
            scope.step(Some(page), false),
            Some(a),
            "focus that was outside is pulled in"
        );
    }

    #[test]
    fn no_trapping_layer_means_no_scope() {
        let (map, _) = modal_map();
        let mut s = LayerStack::new();
        s.push(Layer {
            zone: 9,
            kind: LayerKind::Tooltip,
            z: 12,
        });
        assert!(s.focus_scope(&map).is_none());
        assert_eq!(FocusScope::new(vec![]).step(None, false), None);
    }
}
