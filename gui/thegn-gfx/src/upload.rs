//! The upload planner: decides, with no GPU in sight, exactly which bytes a
//! frame must send. [`crate::Renderer`] executes the plan; tests assert on it.
//!
//! Per display list it tracks the generation last uploaded, the GPU buffer
//! capacity of each [`Channel`] and the list's uniform slot:
//!
//! - generation unchanged ⇒ nothing (the list is not even looked at again);
//! - changed and fits ⇒ write only the channel's dirty instance ranges —
//!   **one op per range**, so a cursor row plus a bottom row do not upload
//!   everything between;
//! - changed and outgrew its buffer ⇒ reallocate (power-of-two growth) and
//!   write everything;
//! - uniform (translate, opacity, clip, grid ring offset) changed ⇒ one
//!   small uniform write, no instance traffic at all.
//!
//! [`PinTracker`] additionally records which atlas rows each list draws from,
//! so the atlas never evicts a glyph a retained list still shows.

use std::collections::HashMap;
use std::ops::Range;

use crate::atlas::RowSet;
use crate::scene::{Channel, DisplayList, ListId, ListUniform, Scene};

/// Which instance buffer of a list an op targets.
pub type Instances = Channel;

/// One buffer write (and maybe a reallocation first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadOp {
    /// The list.
    pub list: ListId,
    /// Which of its buffers.
    pub which: Instances,
    /// Reallocate to this many bytes first.
    pub realloc: Option<u64>,
    /// Instance range to write.
    pub range: Range<usize>,
}

/// What [`UploadTracker::plan`] decided for one frame.
#[derive(Clone, Debug, Default)]
pub struct UploadPlan {
    /// Instance writes, in order.
    pub ops: Vec<UploadOp>,
    /// `(slot, uniform)` writes.
    pub transforms: Vec<(u32, ListUniform)>,
    /// Lists dropped from the scene (free their buffers).
    pub removed: Vec<ListId>,
    /// Lists whose generation was unchanged.
    pub lists_skipped: u32,
    /// Lists with any instance write.
    pub lists_uploaded: u32,
    /// Lists whose instances were (re)planned this frame.
    pub lists_changed: Vec<ListId>,
    /// Total instance bytes the ops write.
    pub instance_bytes: u64,
}

impl UploadPlan {
    fn clear(&mut self) {
        self.ops.clear();
        self.transforms.clear();
        self.removed.clear();
        self.lists_changed.clear();
        self.lists_skipped = 0;
        self.lists_uploaded = 0;
        self.instance_bytes = 0;
    }
}

#[derive(Clone, Debug)]
struct Tracked {
    generation: Option<u64>,
    cap: [u64; 6],
    slot: u32,
    uniform: Option<ListUniform>,
    seen: bool,
}

/// Remembers what the GPU holds for every list.
#[derive(Clone, Debug, Default)]
pub struct UploadTracker {
    lists: HashMap<ListId, Tracked>,
    free_slots: Vec<u32>,
    next_slot: u32,
}

/// Smallest buffer the planner allocates, in bytes.
pub const MIN_BUFFER_BYTES: u64 = 1024;

fn plan_channel(
    id: ListId,
    ch: Channel,
    list: &DisplayList,
    cap: &mut u64,
    plan: &mut UploadPlan,
) -> bool {
    let len = list.channel_len(ch);
    let stride = ch.stride() as u64;
    let need = len as u64 * stride;
    if need == 0 {
        return false;
    }
    if need > *cap {
        *cap = need.next_power_of_two().max(MIN_BUFFER_BYTES);
        plan.instance_bytes += need;
        plan.ops.push(UploadOp {
            list: id,
            which: ch,
            realloc: Some(*cap),
            range: 0..len,
        });
        return true;
    }
    let mut any = false;
    for r in list.dirty_ranges(ch) {
        let range = r.start.min(len)..r.end.min(len);
        if range.is_empty() {
            continue;
        }
        plan.instance_bytes += (range.end - range.start) as u64 * stride;
        plan.ops.push(UploadOp {
            list: id,
            which: ch,
            realloc: None,
            range,
        });
        any = true;
    }
    any
}

impl UploadTracker {
    /// The uniform slot of `list`, if it has been planned.
    pub fn slot(&self, list: ListId) -> Option<u32> {
        self.lists.get(&list).map(|t| t.slot)
    }

    /// Slots in use (the uniform buffer must hold at least this many).
    pub fn slot_count(&self) -> u32 {
        self.next_slot
    }

    /// Every list's current `(slot, uniform)` — rewritten after the uniform
    /// buffer is reallocated.
    pub fn all_transforms(&self) -> impl Iterator<Item = (u32, ListUniform)> + '_ {
        self.lists
            .values()
            .map(|t| (t.slot, t.uniform.unwrap_or_default()))
    }

    /// Plan this frame's uploads into `plan` (cleared first; its vectors are
    /// reused, so a steady state allocates nothing). Takes each uploaded
    /// list's dirty ranges.
    pub fn plan(&mut self, scene: &mut Scene, plan: &mut UploadPlan) {
        plan.clear();
        for t in self.lists.values_mut() {
            t.seen = false;
        }
        for (id, list) in scene.lists_mut() {
            let t = self.lists.entry(id).or_insert_with(|| {
                let slot = self.free_slots.pop().unwrap_or_else(|| {
                    self.next_slot += 1;
                    self.next_slot - 1
                });
                Tracked {
                    generation: None,
                    cap: [0; 6],
                    slot,
                    uniform: None,
                    seen: false,
                }
            });
            t.seen = true;
            let u = list.uniform();
            if t.uniform != Some(u) {
                t.uniform = Some(u);
                plan.transforms.push((t.slot, u));
            }
            if t.generation == Some(list.generation()) {
                plan.lists_skipped += 1;
                continue;
            }
            let mut any = false;
            for ch in Channel::ALL {
                any |= plan_channel(id, ch, list, &mut t.cap[ch.index()], plan);
            }
            list.clear_dirty();
            if any {
                plan.lists_uploaded += 1;
            }
            plan.lists_changed.push(id);
            t.generation = Some(list.generation());
        }
        let free = &mut self.free_slots;
        let removed = &mut plan.removed;
        self.lists.retain(|id, t| {
            if !t.seen {
                free.push(t.slot);
                removed.push(*id);
            }
            t.seen
        });
    }
}

/// Which atlas rows each list's glyph instances draw from, merged across
/// lists — what [`crate::GlyphAtlas::set_pins`] needs so a shelf a retained
/// list still shows is never evicted. A list is re-scanned only when its
/// generation moved (it appears in [`UploadPlan::lists_changed`]), so an
/// unchanged scene costs nothing.
#[derive(Debug, Default)]
pub struct PinTracker {
    per_list: HashMap<ListId, [RowSet; 2]>,
    merged: [RowSet; 2],
    stale: bool,
}

impl PinTracker {
    /// Re-scan `list`'s glyphs.
    pub fn refresh(&mut self, id: ListId, list: &DisplayList) {
        let sets = self.per_list.entry(id).or_default();
        sets[0].clear();
        sets[1].clear();
        for g in list.glyphs() {
            if !g.is_empty() {
                sets[(g.kind[0] == crate::scene::GLYPH_KIND_COLOR) as usize].insert(g.uv[1] as u32);
            }
        }
        for g in list.cell_glyphs() {
            if !g.is_empty() {
                sets[usize::from(g.flags() & crate::scene::CELL_GLYPH_COLOR != 0)]
                    .insert(u32::from(g.uv().1));
            }
        }
        self.stale = true;
    }

    /// Forget a removed list.
    pub fn remove(&mut self, id: ListId) {
        if self.per_list.remove(&id).is_some() {
            self.stale = true;
        }
    }

    /// The merged `(mask, colour)` rows when anything changed since the last
    /// call, else `None`.
    pub fn take_merged(&mut self) -> Option<&[RowSet; 2]> {
        if !self.stale {
            return None;
        }
        self.stale = false;
        for m in &mut self.merged {
            m.clear();
        }
        for sets in self.per_list.values() {
            self.merged[0].union_with(&sets[0]);
            self.merged[1].union_with(&sets[1]);
        }
        Some(&self.merged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{QuadInstance, Rect, Rgba};

    fn q(x: f32) -> QuadInstance {
        QuadInstance::solid(Rect::new(x, 0.0, 1.0, 1.0), Rgba::rgb8(1, 1, 1))
    }

    #[test]
    fn unchanged_scene_plans_zero_bytes() {
        let mut s = Scene::new();
        s.list_mut(ListId::Zone(0)).push_quad(q(0.0));
        let mut t = UploadTracker::default();
        let mut p = UploadPlan::default();
        t.plan(&mut s, &mut p);
        assert_eq!(p.lists_uploaded, 1);
        assert!(p.instance_bytes > 0);
        t.plan(&mut s, &mut p);
        assert_eq!(
            (p.lists_uploaded, p.lists_skipped, p.instance_bytes),
            (0, 1, 0)
        );
        assert!(p.ops.is_empty() && p.transforms.is_empty());
    }

    #[test]
    fn edit_in_place_writes_only_the_dirty_subrange() {
        let mut s = Scene::new();
        let l = s.list_mut(ListId::Pane(1));
        l.reserve_slots(100, 0);
        let mut t = UploadTracker::default();
        let mut p = UploadPlan::default();
        t.plan(&mut s, &mut p);
        s.list_mut(ListId::Pane(1))
            .write_quads(40, &[q(1.0), q(2.0)]);
        t.plan(&mut s, &mut p);
        assert_eq!(
            p.ops,
            vec![UploadOp {
                list: ListId::Pane(1),
                which: Instances::Quads,
                realloc: None,
                range: 40..42
            }]
        );
        assert_eq!(p.instance_bytes, 2 * size_of::<QuadInstance>() as u64);
    }

    #[test]
    fn growth_reallocates_power_of_two_and_writes_all() {
        let mut s = Scene::new();
        let mut t = UploadTracker::default();
        let mut p = UploadPlan::default();
        for i in 0..100 {
            s.list_mut(ListId::Zone(0)).push_quad(q(i as f32));
        }
        t.plan(&mut s, &mut p);
        let need = 100 * size_of::<QuadInstance>() as u64;
        assert_eq!(p.ops[0].realloc, Some(need.next_power_of_two()));
        assert_eq!(p.ops[0].range, 0..100);
    }

    #[test]
    fn scrolling_is_a_transform_write_not_an_upload() {
        let mut s = Scene::new();
        s.list_mut(ListId::Pane(3)).push_quad(q(0.0));
        let mut t = UploadTracker::default();
        let mut p = UploadPlan::default();
        t.plan(&mut s, &mut p);
        s.list_mut(ListId::Pane(3)).translate = [0.0, -48.0];
        t.plan(&mut s, &mut p);
        assert_eq!(p.instance_bytes, 0);
        assert_eq!(
            p.transforms
                .iter()
                .map(|(s, u)| (*s, u.translate))
                .collect::<Vec<_>>(),
            vec![(t.slot(ListId::Pane(3)).unwrap(), [0.0, -48.0])]
        );
    }

    #[test]
    fn removed_lists_free_their_slot() {
        let mut s = Scene::new();
        s.list_mut(ListId::Zone(0));
        s.list_mut(ListId::Zone(1));
        let mut t = UploadTracker::default();
        let mut p = UploadPlan::default();
        t.plan(&mut s, &mut p);
        let freed = t.slot(ListId::Zone(0)).unwrap();
        s.remove(ListId::Zone(0));
        t.plan(&mut s, &mut p);
        assert_eq!(p.removed, vec![ListId::Zone(0)]);
        s.list_mut(ListId::Zone(7));
        t.plan(&mut s, &mut p);
        assert_eq!(t.slot(ListId::Zone(7)), Some(freed));
        assert_eq!(t.slot_count(), 2);
    }
}
