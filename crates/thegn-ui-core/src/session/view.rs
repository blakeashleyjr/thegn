//! Per-client view state and the geometry the client resolves before it emits
//! an op.
//!
//! The shared model holds *the* focus (what the TUI shows and persists). A GUI
//! window may look somewhere else, so what one client is looking at — its
//! group, tab, pane, a remembered focus per tab and its **zoom** per tab —
//! lives in a [`ClientView`], outside the model.
//!
//! **Who moves the shared pointers.** Only a *following* view (the TUI) does:
//! its navigation becomes [`SessionOp`]s. An *independent* view (a phone beside
//! the desktop) navigates locally and sends nothing, so it can never yank every
//! other client to another worktree. Both send ops for structural changes.
//!
//! Geometry (which pane is left of this one, which way is the smart split) is
//! resolved from the client's own layout rectangle by the pure helpers here,
//! and the resulting *ids* go into the op.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::center::{Branch, CenterTree, Dir, Grow, Move, PaneId, neighbor};
use crate::geom::Rect;

use super::{ClosePolicy, GroupId, SessionModel, SessionOp, Tab, TabId};

/// What one client is looking at. Never part of the shared model.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientView {
    /// The group on screen.
    pub group: Option<GroupId>,
    /// The tab on screen.
    pub tab: Option<TabId>,
    /// The pane that receives this client's input.
    pub pane: Option<PaneId>,
    /// Track the model's shared focus (the TUI's behaviour) instead of
    /// keeping an independent position.
    pub follow: bool,
    /// An independent view's own focused pane per tab, restored when it
    /// returns to a tab.
    pub focused: BTreeMap<TabId, PaneId>,
    /// This client's zoom per tab, remembered so leaving a worktree and coming
    /// back restores exactly the zoom (and pane) you left. Absent is tiled.
    pub grow: BTreeMap<TabId, Grow>,
}

/// A navigation the user asked for, before it is known whether it moves shared
/// state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Navigate {
    /// Keyboard focus onto `pane` (directional focus). Expands a collapsed
    /// stack member, as the host's `pane_zoom::activate_stack_member` does.
    KeyboardPane(PaneId),
    /// A click in a visible pane's content.
    ClickPane(PaneId),
    /// A tab chip.
    Tab { group: GroupId, tab: TabId },
    /// A group (sidebar row, next/prev worktree).
    Group(GroupId),
    /// next-tab / prev-tab over this view's group.
    CycleTab { forward: bool },
}

impl ClientView {
    /// A view that tracks the shared focus.
    pub fn following() -> ClientView {
        ClientView {
            follow: true,
            ..ClientView::default()
        }
    }

    /// This view's zoom of `tab`.
    pub fn grow_of(&self, tab: TabId) -> Grow {
        self.grow.get(&tab).copied().unwrap_or_default()
    }

    /// Set this view's zoom of `tab`. Local: zoom is never shared.
    pub fn set_grow(&mut self, tab: TabId, grow: Grow) {
        if grow == Grow::Tiled {
            self.grow.remove(&tab);
        } else {
            self.grow.insert(tab, grow);
        }
    }

    /// Step the zoom of `tab` through the `zoom` cycle.
    pub fn cycle_grow_of(&mut self, tab: TabId) {
        self.set_grow(tab, cycle_grow(self.grow_of(tab)));
    }

    /// The tab this view is on, if it is still in `model`.
    fn current<'m>(&self, model: &'m SessionModel) -> Option<(&'m super::Group, &'m Tab)> {
        match self.tab.and_then(|t| model.tab(t)) {
            Some(found) => Some(found),
            None => model.active().and_then(|g| g.active().map(|t| (g, t))),
        }
    }

    /// Resolve a navigation. A following view returns the op that moves the
    /// shared pointers (and changes nothing itself: it follows the model once
    /// the op lands). An independent view updates itself and returns `None`.
    pub fn navigate(&mut self, model: &SessionModel, nav: Navigate) -> Option<SessionOp> {
        let target = match nav {
            Navigate::KeyboardPane(p) | Navigate::ClickPane(p) => {
                model.pane(p).map(|(g, t)| (g.id, t.id, Some(p)))
            }
            Navigate::Tab { group, tab } => model
                .group(group)
                .filter(|g| g.tabs.iter().any(|t| t.id == tab))
                .map(|g| (g.id, tab, None)),
            Navigate::Group(group) => model
                .group(group)
                .and_then(|g| g.active().map(|t| (g.id, t.id, None))),
            Navigate::CycleTab { forward } => {
                self.cycle_target(model, forward).map(|(g, t)| (g, t, None))
            }
        }?;
        if !self.follow {
            let (group, tab, pane) = target;
            self.land(model, group, tab, pane);
            return None;
        }
        let (group, tab, _) = target;
        Some(match nav {
            Navigate::KeyboardPane(pane) => SessionOp::ActivateStackMember { pane },
            Navigate::ClickPane(pane) => SessionOp::FocusPane { pane },
            Navigate::Group(group) => SessionOp::ActivateGroup { group },
            Navigate::Tab { .. } | Navigate::CycleTab { .. } => SessionOp::SelectTab { group, tab },
        })
    }

    /// Put an independent view on `tab` of `group`, on `pane` or the pane it
    /// last had there.
    fn land(&mut self, model: &SessionModel, group: GroupId, tab: TabId, pane: Option<PaneId>) {
        let Some((_, t)) = model.tab(tab) else {
            return;
        };
        let pane = pane
            .or_else(|| self.focused.get(&tab).copied().filter(|p| t.has_pane(*p)))
            .unwrap_or(t.focused);
        self.group = Some(group);
        self.tab = Some(tab);
        self.pane = Some(pane);
        self.focused.insert(tab, pane);
    }

    /// The `(group, tab)` one step from this view's tab, wrapping.
    fn cycle_target(&self, model: &SessionModel, forward: bool) -> Option<(GroupId, TabId)> {
        let group = self
            .group
            .and_then(|g| model.group(g))
            .or_else(|| model.active())?;
        let n = group.tabs.len();
        if n <= 1 {
            return None;
        }
        let at = self
            .tab
            .and_then(|t| group.tabs.iter().position(|x| x.id == t))
            .unwrap_or_else(|| group.active_tab.min(n - 1));
        let next = if forward {
            (at + 1) % n
        } else {
            (at + n - 1) % n
        };
        group.tabs.get(next).map(|t| (group.id, t.id))
    }

    /// The op for "close" on this view: the focused pane if the tab is split,
    /// else the tab — the host's `close_smart`, resolved *here* so the wire
    /// never carries "the focused thing" (a GUI beside the TUI must not close
    /// the TUI's pane).
    pub fn close_focused(&self, model: &SessionModel) -> Option<SessionOp> {
        let (_, tab) = self.current(model)?;
        if tab.panes.len() > 1 {
            let pane = self
                .pane
                .filter(|p| tab.has_pane(*p))
                .unwrap_or(tab.focused);
            Some(SessionOp::ClosePane { pane })
        } else {
            Some(SessionOp::CloseTab {
                tab: tab.id,
                policy: ClosePolicy::Interactive,
            })
        }
    }

    /// Directional focus: resolve the neighbour of this view's focused pane
    /// over `center` (honouring this view's zoom) and navigate to it.
    pub fn focus_move(
        &mut self,
        model: &SessionModel,
        mv: Move,
        center: Rect,
    ) -> Option<SessionOp> {
        let (_, tab) = self.current(model)?;
        let from = self
            .pane
            .filter(|p| tab.has_pane(*p))
            .unwrap_or(tab.focused);
        let to = resolve_neighbor(tab, self.grow_of(tab.id), from, mv, center)?;
        self.navigate(model, Navigate::KeyboardPane(to))
    }
}

/// Repair `view` after the model changed: drop references to a group, tab or
/// pane that no longer exists, falling back to the nearest live one (the
/// group's active tab, the remembered or focused pane), and — when `follow` is
/// set — move to the model's shared focus. An empty model clears the view.
/// Returns whether the view changed.
pub fn reconcile(model: &SessionModel, view: &mut ClientView) -> bool {
    let before = view.clone();
    // Per-tab memory of tabs that no longer exist would grow without bound.
    view.focused.retain(|t, _| model.tab(*t).is_some());
    view.grow.retain(|t, _| model.tab(*t).is_some());
    if view.follow {
        let focus = model.focus();
        view.group = focus.map(|f| f.group);
        view.tab = focus.map(|f| f.tab);
        view.pane = focus.map(|f| f.pane);
        return *view != before;
    }
    let group = view
        .group
        .and_then(|id| model.group(id))
        .or_else(|| model.active());
    let tab = group.and_then(|g| {
        view.tab
            .and_then(|id| g.tabs.iter().find(|t| t.id == id))
            .or_else(|| g.active())
    });
    view.group = group.map(|g| g.id);
    view.tab = tab.map(|t| t.id);
    view.pane = tab.map(|t| {
        view.pane
            .filter(|p| t.has_pane(*p))
            .or_else(|| view.focused.get(&t.id).copied().filter(|p| t.has_pane(*p)))
            .unwrap_or(t.focused)
    });
    if let (Some(t), Some(p)) = (view.tab, view.pane) {
        view.focused.insert(t, p);
    }
    *view != before
}

/// The pane to focus when moving `mv` from `from`, over this client's `center`
/// rectangle — the host's directional-focus geometry (`nav_layout`). In a
/// grown tab (`grow` is this client's zoom: maximized/fullscreen) the panes are
/// a stack: a vertical move walks them in tree order, falling off either end;
/// every other move uses the tab's real split layout.
pub fn resolve_neighbor(
    tab: &Tab,
    grow: Grow,
    from: PaneId,
    mv: Move,
    center: Rect,
) -> Option<PaneId> {
    let vertical = matches!(mv, Move::Up | Move::Down);
    if vertical && grow != Grow::Tiled {
        let ids = tab.tree.pane_ids();
        let rows = ids.len().max(1).saturating_mul(2);
        let column = CenterTree::Split {
            dir: Dir::Col,
            children: ids
                .into_iter()
                .map(|p| Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(p),
                })
                .collect(),
        };
        return neighbor(&column.layout(Rect::full(2, rows)), from, mv);
    }
    neighbor(&tab.tree.layout(center), from, mv)
}

/// The pane `from` would swap with toward `mv`: the same walk as
/// [`resolve_neighbor`] but always over the real split layout, as the host's
/// `pane_geometry::swap` does.
pub fn resolve_swap_neighbor(tab: &Tab, from: PaneId, mv: Move, center: Rect) -> Option<PaneId> {
    neighbor(&tab.tree.layout(center), from, mv)
}

/// The host's auto-split heuristic: split along the pane's longer visual
/// dimension (a cell is ~2.4x taller than wide), so wide panes split right
/// (`Row`) and tall panes split down (`Col`).
pub fn smart_split_dir(cols: usize, rows: usize) -> Dir {
    if cols.saturating_mul(10) >= rows.saturating_mul(24) {
        Dir::Row
    } else {
        Dir::Col
    }
}

/// [`smart_split_dir`] for `pane` of `tab` over this client's `center`
/// rectangle, falling back to `Row` when the pane is not on screen — the
/// host's `new-pane` resolution.
pub fn resolve_smart_split(tab: &Tab, pane: PaneId, center: Rect) -> Dir {
    tab.tree
        .layout(center)
        .into_iter()
        .find(|(id, _)| *id == pane)
        .map_or(Dir::Row, |(_, r)| smart_split_dir(r.cols, r.rows))
}

/// The next zoom level in the `zoom` cycle: tiled, maximized, fullscreen, tiled.
pub fn cycle_grow(grow: Grow) -> Grow {
    match grow {
        Grow::Tiled => Grow::Maximized,
        Grow::Maximized => Grow::Fullscreen,
        Grow::Fullscreen => Grow::Tiled,
    }
}

/// The tree to lay out and draw for `tab` at this client's zoom `grow`: its
/// real tree when tiled, else a stack of all its panes with `focused`
/// expanded (the host's `grown_tree`). `focused` is the *view's* focused pane,
/// so a client's zoom follows its own focus.
pub fn displayed_tree(tab: &Tab, grow: Grow, focused: PaneId) -> CenterTree {
    if grow == Grow::Tiled {
        return tab.tree.clone();
    }
    let panes = tab.tree.pane_ids();
    let active = panes.iter().position(|p| *p == focused).unwrap_or(0);
    CenterTree::Stack { panes, active }
}
