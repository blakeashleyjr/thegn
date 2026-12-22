//! Which panes should be materialized: the host spawns lazily, so the reducer
//! must not spawn eagerly.
//!
//! In the host a leaf can exist with no process. The active tab materializes
//! off-thread, plus a pre-warm radius of one (`panes::prewarm_requests`): the
//! tabs adjacent to the active one within the active worktree, and the
//! neighbouring worktrees' remembered active tabs. A resurrected group, a
//! worktree-creation placeholder (`handlers/creating.rs`) and a warm-adopted
//! group spawn nothing until they are shown.
//!
//! [`SessionModel::materialize_plan`] is that rule as a pure function of the
//! model. The reducer derives [`AuthorityEffect::Spawn`](super::AuthorityEffect::Spawn)
//! from it: after every op, a `Spawn` for each pane that is in the plan now
//! and was not before. So switching to a background group, selecting a tab,
//! splitting in the shown tab, or finishing a placeholder all spawn exactly
//! what the host would, and appending a background group spawns nothing.

use std::collections::BTreeSet;

use crate::center::PaneId;

use super::{GroupId, SessionModel, TabId};

/// The host's `PREWARM_RADIUS`: immediate neighbours only, "so we never fork
/// a child per tab on a large session".
pub const PREWARM_RADIUS: usize = 1;

/// One pane the authority should have a runtime for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MaterializeTarget {
    pub group: GroupId,
    pub tab: TabId,
    pub pane: PaneId,
}

impl SessionModel {
    /// Every pane that should be live: the active group's active tab and the
    /// tabs within [`PREWARM_RADIUS`] of it, and the active tab remembered by
    /// each group within [`PREWARM_RADIUS`] of the active group. Groups still
    /// `creating` contribute nothing. Pure and idempotent: the authority diffs
    /// it against the runtimes it already holds (a periodic pre-warm pass is
    /// this call and nothing else).
    pub fn materialize_plan(&self) -> Vec<MaterializeTarget> {
        self.materialize_set().into_iter().collect()
    }

    pub(crate) fn materialize_set(&self) -> BTreeSet<MaterializeTarget> {
        let mut out = BTreeSet::new();
        let Some(active) = self.groups.get(self.active_group) else {
            return out;
        };
        let near = |center: usize, len: usize| {
            let lo = center.saturating_sub(PREWARM_RADIUS);
            let hi = center
                .saturating_add(PREWARM_RADIUS)
                .min(len.saturating_sub(1));
            lo..=hi
        };
        let mut add_tab = |gi: usize, ti: usize| {
            if let Some(g) = self.groups.get(gi)
                && !g.creating
                && let Some(t) = g.tabs.get(ti)
            {
                out.extend(t.panes.keys().map(|pane| MaterializeTarget {
                    group: g.id,
                    tab: t.id,
                    pane: *pane,
                }));
            }
        };
        // The host clamps a stale active index in its getters.
        let clamp = |g: &super::Group| g.active_tab.min(g.tabs.len().saturating_sub(1));
        let at = clamp(active);
        for ti in near(at, active.tabs.len()) {
            add_tab(self.active_group, ti);
        }
        for gi in near(self.active_group, self.groups.len()) {
            if gi != self.active_group
                && let Some(g) = self.groups.get(gi)
            {
                add_tab(gi, clamp(g));
            }
        }
        out
    }
}
