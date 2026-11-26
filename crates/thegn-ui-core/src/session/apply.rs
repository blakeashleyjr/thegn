//! The reducer: [`SessionModel::apply`].
//!
//! Each handler first resolves and checks everything it needs, then mutates.
//! Tree edits are made on a clone and committed only if the result is still a
//! well-formed tree over exactly the expected leaves, so an error — including
//! one from a `CenterTree` edge case — never leaves a half-edited model.
//! Nothing here indexes or unwraps a value it did not just look up, and every
//! piece of arithmetic on a value that came from the model or the wire is
//! checked or saturating, so an op applied to a model that was *not* valid (a
//! hostile snapshot) can fail but never panics.
//!
//! Effects are not produced piecemeal by handlers alone: [`SessionModel::apply`]
//! adds the shared-focus change and the lazily-derived spawns after the
//! handler runs, so no handler can forget either.

use std::collections::BTreeSet;

use crate::center::{CenterTree, Dir, Move, PaneId, RESIZE_STEP, ResizeOutcome, Side};

use super::ids::LOCAL_ID_BASE;
use super::{
    AuthorityEffect, ClosePolicy, Effects, Group, GroupId, IdKind, MAX_GROUPS, MAX_PANES_PER_TAB,
    MAX_PIN_STRIP_RATIO, MAX_TABS_PER_GROUP, MAX_TEXT_LEN, MIN_PIN_STRIP_RATIO, NoEffect, OpError,
    PaneSlot, PersistWhen, PinnedPane, ReleaseMode, Seen, SessionId, SessionModel, SessionOp, Tab,
    TabId, TreeFault, ViewEffect, Violation, is_local_id,
};

type Done = Result<Effects, OpError>;

struct DrawerSessionGuard<'a> {
    expected_worktree: Option<&'a str>,
    occupant: Option<&'a str>,
    selection_generation: u64,
    session_generation: u64,
    expected_session: Option<&'a str>,
}

/// How new ids are checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdMode {
    /// The authority's model: new ids are the consecutive run from the
    /// counters, and placeholders are refused.
    Authoritative,
    /// A client's prediction: new ids are unused placeholders.
    Predicted,
}

impl SessionModel {
    /// Apply one op as the authority.
    ///
    /// Returns the [`Effects`] to perform. An op that changed the model returns
    /// at least one effect and bumps [`SessionModel::rev`]; an op that was
    /// already satisfied (focusing the focused pane) returns an empty `Effects`
    /// and changes nothing. An `Err` means nothing changed.
    ///
    /// Deterministic: the same op on equal models yields equal models and
    /// effects. New ids must be the real, consecutive ones — see
    /// [`ClientIds::resolve`](super::ClientIds::resolve) for turning a client's
    /// placeholders into them.
    pub fn apply(&mut self, op: &SessionOp) -> Result<Effects, OpError> {
        self.apply_in(op, IdMode::Authoritative)
    }

    /// Apply one op to a client's *prediction*, where new ids are placeholders
    /// ([`Replica`](super::Replica) drives this). Returns view effects only: a
    /// prediction never spawns, kills or persists anything.
    pub fn apply_predicted(&mut self, op: &SessionOp) -> Result<Vec<ViewEffect>, OpError> {
        self.apply_in(op, IdMode::Predicted).map(|fx| fx.view)
    }

    pub(crate) fn apply_in(&mut self, op: &SessionOp, mode: IdMode) -> Done {
        if self.rev == u64::MAX {
            return Err(OpError::RevisionExhausted);
        }
        let before_focus = self.focus();
        let before_plan = (mode == IdMode::Authoritative).then(|| self.materialize_set());
        let mut fx = self.dispatch(op, mode)?;
        if fx.is_empty() {
            return Ok(fx);
        }
        self.raise_counters();
        self.sync_workspace_active();
        let after_focus = self.focus();
        if before_focus != after_focus {
            fx.view
                .push(ViewEffect::FocusChanged { focus: after_focus });
        }
        if let Some(before) = before_plan {
            let already = fx.spawned();
            // Compared by pane id, not by `(group, tab, pane)`: a pane that
            // moved between tabs (`BreakPaneToTab`, `MovePaneToTab`) and was
            // eligible before is already live, so it is not spawned again.
            let was_eligible: BTreeSet<PaneId> = before.iter().map(|t| t.pane).collect();
            for t in self.materialize_set().difference(&before) {
                if !already.contains(&t.pane) && !was_eligible.contains(&t.pane) {
                    fx.authority.push(AuthorityEffect::Spawn {
                        group: t.group,
                        tab: t.tab,
                        pane: t.pane,
                    });
                }
            }
        }
        self.rev += 1;
        Ok(fx)
    }

    fn dispatch(&mut self, op: &SessionOp, mode: IdMode) -> Done {
        match op {
            SessionOp::AddTab {
                group,
                tab,
                pane,
                title,
                slot,
            } => self.add_tab(mode, *group, *tab, *pane, title.as_deref(), slot),
            SessionOp::CloseTab { tab, policy } => self.close_tab(*tab, *policy),
            SessionOp::ClosePane { pane } => self.remove_pane(*pane, ReleaseMode::Kill),
            SessionOp::DetachPane { pane } => self.remove_pane(*pane, ReleaseMode::Detach),
            SessionOp::PromotePaneToPin { pane } => self.promote_pane_to_pin(*pane),
            SessionOp::UnpinPane { pane } => self.unpin_pane(*pane),
            SessionOp::PromotePinToCenter { pane, tab } => self.promote_pin_to_center(*pane, *tab),
            SessionOp::TogglePinStrip => {
                self.pin_strip_visible = !self.pin_strip_visible;
                Ok(view(ViewEffect::PinStripChanged).persist_layout(PersistWhen::Now))
            }
            SessionOp::GrowPinStrip => self.adjust_pin_strip_ratio(0.04),
            SessionOp::ShrinkPinStrip => self.adjust_pin_strip_ratio(-0.04),
            SessionOp::SplitPane {
                pane,
                dir,
                new,
                slot,
            } => self.split_pane(mode, *pane, *dir, *new, slot),
            SessionOp::FocusPane { pane } => self.focus_pane(*pane),
            SessionOp::ActivateStackMember { pane } => self.activate_stack_member(*pane),
            SessionOp::ResizePane { pane, dir, drag } => self.resize_pane(*pane, *dir, *drag),
            SessionOp::SwapPanes { a, b } => self.swap_panes(*a, *b),
            SessionOp::AnchorPane {
                dragged,
                target,
                side,
            } => self.anchor_pane(*dragged, *target, *side),
            SessionOp::MoveTab { tab, before } => self.move_tab(*tab, *before),
            SessionOp::BreakPaneToTab { pane, tab } => self.break_pane_to_tab(mode, *pane, *tab),
            SessionOp::MovePaneToTab { pane, tab } => self.move_pane_to_tab(*pane, *tab),
            SessionOp::SelectTab { group, tab } => self.select_tab(*group, *tab),
            SessionOp::ActivateGroup { group } => self.activate_group(*group),
            SessionOp::AddGroup { group, activate } => self.add_group(mode, group, *activate),
            SessionOp::CloseGroup { group, mode: m } => self.close_group(*group, *m),
            SessionOp::RenameTab { tab, title } => self.rename_tab(*tab, title),
            SessionOp::RenamePane { pane, title } => self.rename_pane(*pane, title.as_deref()),
            SessionOp::RenameGroup { group, name, path } => {
                self.rename_group(*group, name, path.as_deref())
            }
            SessionOp::ReorderGroups { order } => self.reorder_groups(order),
            SessionOp::SetGroupCreating { group, creating } => {
                self.set_group_creating(*group, *creating)
            }
            SessionOp::SetDrawer {
                group,
                open,
                occupant,
            } => self.set_drawer(*group, *open, occupant.as_deref()),
            SessionOp::SetDrawerSession {
                group,
                expected_worktree,
                occupant,
                selection_generation,
                session_generation,
                expected_session,
                session,
            } => self.set_drawer_session(
                *group,
                DrawerSessionGuard {
                    expected_worktree: expected_worktree.as_deref(),
                    occupant: occupant.as_deref(),
                    selection_generation: *selection_generation,
                    session_generation: *session_generation,
                    expected_session: expected_session.as_deref(),
                },
                session.as_deref(),
            ),
            SessionOp::SetPaneSession { pane, session } => self.set_pane_session(*pane, session),
            SessionOp::RespawnPane { pane } => self.respawn_pane(*pane),
            SessionOp::ApplyLayout {
                tab,
                tree,
                panes,
                focused,
            } => self.apply_layout(mode, *tab, tree, panes, *focused),
        }
    }

    /// Raise each high-water counter past every real id in use. Only raises.
    fn raise_counters(&mut self) {
        let bump = |next: &mut u32, id: u32| {
            if id < LOCAL_ID_BASE {
                *next = (*next).max(id + 1);
            }
        };
        for g in &self.groups {
            bump(&mut self.next_group, g.id);
            for t in &g.tabs {
                bump(&mut self.next_tab, t.id);
                for p in t.panes.keys() {
                    bump(&mut self.next_pane, *p);
                }
            }
        }
    }

    /// Keep the per-workspace active-group memory in step with the active
    /// pointer: forget groups that are gone, remember the one now active.
    fn sync_workspace_active(&mut self) {
        let groups = &self.groups;
        self.workspace_active
            .retain(|w, id| groups.iter().any(|g| g.id == *id && g.workspace == *w));
        if let Some(g) = self.groups.get(self.active_group) {
            self.workspace_active.insert(g.workspace.clone(), g.id);
        }
    }

    /// The ids an op introduces, per kind, must be exactly the consecutive run
    /// from the counter (authoritative) or unused placeholders (predicted).
    fn introduce(&self, mode: IdMode, kind: IdKind, ids: &[u32]) -> Result<(), OpError> {
        let next = match kind {
            IdKind::Group => self.next_group,
            IdKind::Tab => self.next_tab,
            IdKind::Pane => self.next_pane,
        };
        let in_use = |id: u32| match kind {
            IdKind::Group => self.find_group(id).is_some(),
            IdKind::Tab => self.find_tab(id).is_some(),
            IdKind::Pane => self.owns_pane(id),
        };
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        for (i, id) in sorted.iter().copied().enumerate() {
            if id == u32::MAX {
                return Err(OpError::ReservedId { kind, id });
            }
            let fresh = match mode {
                IdMode::Authoritative => {
                    if is_local_id(id) {
                        return Err(OpError::UnresolvedId { kind, id });
                    }
                    let expected = u32::try_from(i)
                        .ok()
                        .and_then(|i| next.checked_add(i))
                        .filter(|e| *e < LOCAL_ID_BASE)
                        .ok_or(OpError::IdSpaceExhausted(kind))?;
                    id == expected
                }
                IdMode::Predicted => {
                    is_local_id(id) && i.checked_sub(1).is_none_or(|j| sorted[j] != id)
                }
            };
            if !fresh || in_use(id) {
                return Err(OpError::IdNotFresh { kind, id, next });
            }
        }
        Ok(())
    }

    /// No session in `slots` may be attached anywhere in the model or twice in
    /// `slots`.
    fn ensure_sessions_free<'a>(
        &self,
        slots: impl Iterator<Item = &'a PaneSlot>,
    ) -> Result<(), OpError> {
        let mut used: BTreeSet<&str> = self.sessions().map(String::as_str).collect();
        for session in slots.filter_map(|s| s.session.as_deref()) {
            if !used.insert(session) {
                return Err(OpError::SessionInUse(session.to_owned()));
            }
        }
        Ok(())
    }

    fn add_tab(
        &mut self,
        mode: IdMode,
        group: GroupId,
        tab: TabId,
        pane: PaneId,
        title: Option<&str>,
        slot: &PaneSlot,
    ) -> Done {
        let gi = self.find_group(group).ok_or(OpError::UnknownGroup(group))?;
        self.introduce(mode, IdKind::Tab, &[tab])?;
        self.introduce(mode, IdKind::Pane, &[pane])?;
        if title == Some("") {
            return Err(OpError::EmptyTitle);
        }
        title.map_or(Ok(()), check_text)?;
        self.ensure_sessions_free(std::iter::once(slot))?;
        let g = self
            .groups
            .get_mut(gi)
            .ok_or(OpError::UnknownGroup(group))?;
        if g.tabs.len() >= MAX_TABS_PER_GROUP {
            return Err(OpError::TabLimit { group });
        }
        let title = title.map_or_else(|| (g.tabs.len() + 1).to_string(), str::to_owned);
        g.tabs.push(Tab::single(tab, title, pane, slot.clone()));
        g.active_tab = g.tabs.len() - 1;
        Ok(view(ViewEffect::TabsChanged { group })
            .with_view(ViewEffect::LayoutChanged { tab })
            .persist_layout(PersistWhen::Debounced))
    }

    /// Remove a tab. See [`ClosePolicy`] for the two active-tab rules.
    fn close_tab(&mut self, tab: TabId, policy: ClosePolicy) -> Done {
        let (gi, ti) = self.find_tab(tab).ok_or(OpError::UnknownTab(tab))?;
        let g = self.groups.get_mut(gi).ok_or(OpError::UnknownTab(tab))?;
        if g.tabs.len() <= 1 {
            return Err(OpError::LastTab { group: g.id });
        }
        let group = g.id;
        let removed = g.tabs.remove(ti);
        if policy == ClosePolicy::Interactive && ti < g.active_tab {
            g.active_tab -= 1;
        }
        g.active_tab = g.active_tab.min(g.tabs.len() - 1);
        if policy == ClosePolicy::Interactive {
            renumber_titles(g);
        }
        let mut fx = view(ViewEffect::TabsChanged { group });
        release_all(&mut fx, &removed, ReleaseMode::Kill);
        Ok(fx.persist_layout(PersistWhen::Now))
    }

    /// Remove a group. The active group index follows the host's rule
    /// (`close_active_group`): the next group slides into the slot, clamped;
    /// closing an earlier group keeps the same group active.
    fn close_group(&mut self, group: GroupId, mode: ReleaseMode) -> Done {
        let gi = self.find_group(group).ok_or(OpError::UnknownGroup(group))?;
        let removed = self.groups.remove(gi);
        if gi < self.active_group {
            self.active_group -= 1;
        }
        self.active_group = self.active_group.min(self.groups.len().saturating_sub(1));
        let mut fx = view(ViewEffect::GroupsChanged);
        if let Some(session) = removed.drawer.session {
            fx.authority.push(AuthorityEffect::ReleaseDrawer {
                group,
                session,
                mode,
            });
        }
        for t in &removed.tabs {
            release_all(&mut fx, t, mode);
        }
        Ok(fx.persist_layout(PersistWhen::Now))
    }

    /// Remove a pane from its tab, ending its process (`Kill`, close-pane) or
    /// leaving it running for a new owner (`Detach`, promote-to-pin). If it
    /// held focus, focus goes to the first pane in tree order (the host's
    /// `close_pane`); otherwise focus is kept.
    fn remove_pane(&mut self, pane: PaneId, mode: ReleaseMode) -> Done {
        let (gi, ti) = self.find_pane(pane).ok_or(OpError::UnknownPane(pane))?;
        let tab = self
            .groups
            .get_mut(gi)
            .and_then(|g| g.tabs.get_mut(ti))
            .ok_or(OpError::UnknownPane(pane))?;
        if tab.panes.len() <= 1 {
            return Err(OpError::LastPane { tab: tab.id });
        }
        let mut tree = tab.tree.clone();
        let mut expected = keys(tab);
        expected.remove(&pane);
        if !tree.remove(pane) || !tree_ok(&tree, &expected) {
            return Err(OpError::NotRemovable(pane));
        }
        let slot = tab.panes.remove(&pane).unwrap_or_default();
        tab.tree = tree;
        let tab_id = tab.id;
        let mut fx = view(ViewEffect::LayoutChanged { tab: tab_id });
        if tab.focused == pane {
            tab.focused = tab.first_pane().unwrap_or(tab.focused);
            fx.view.push(ViewEffect::TabFocusChanged {
                tab: tab_id,
                pane: tab.focused,
            });
        }
        fx.release(pane, slot.session, mode);
        Ok(fx.persist_layout(PersistWhen::Now))
    }

    fn promote_pane_to_pin(&mut self, pane: PaneId) -> Done {
        let (gi, ti) = self.find_pane(pane).ok_or(OpError::UnknownPane(pane))?;
        let tab = self
            .groups
            .get_mut(gi)
            .and_then(|g| g.tabs.get_mut(ti))
            .ok_or(OpError::UnknownPane(pane))?;
        if tab.panes.len() <= 1 {
            return Err(OpError::LastPane { tab: tab.id });
        }
        let mut tree = tab.tree.clone();
        let mut expected = keys(tab);
        expected.remove(&pane);
        if !tree.remove(pane) || !tree_ok(&tree, &expected) {
            return Err(OpError::NotRemovable(pane));
        }
        let slot = tab.panes.remove(&pane).ok_or(OpError::UnknownPane(pane))?;
        tab.tree = tree;
        let tab_id = tab.id;
        let mut fx =
            view(ViewEffect::LayoutChanged { tab: tab_id }).with_view(ViewEffect::PinStripChanged);
        if tab.focused == pane {
            tab.focused = tab.first_pane().unwrap_or(tab.focused);
            fx.view.push(ViewEffect::TabFocusChanged {
                tab: tab_id,
                pane: tab.focused,
            });
        }
        fx.release(pane, slot.session.clone(), ReleaseMode::Detach);
        self.pins.push(PinnedPane { pane, slot });
        Ok(fx.persist_layout(PersistWhen::Now))
    }

    fn unpin_pane(&mut self, pane: PaneId) -> Done {
        let index = self
            .pins
            .iter()
            .position(|pin| pin.pane == pane)
            .ok_or(OpError::UnknownPane(pane))?;
        let pin = self.pins.remove(index);
        let mut fx = view(ViewEffect::PinStripChanged);
        fx.release(pane, pin.slot.session, ReleaseMode::Kill);
        Ok(fx.persist_layout(PersistWhen::Now))
    }

    fn promote_pin_to_center(&mut self, pane: PaneId, target_tab: TabId) -> Done {
        let pin_index = self
            .pins
            .iter()
            .position(|pin| pin.pane == pane)
            .ok_or(OpError::UnknownPane(pane))?;
        let (gi, ti) = self
            .find_tab(target_tab)
            .ok_or(OpError::UnknownTab(target_tab))?;
        let tab = self
            .groups
            .get_mut(gi)
            .and_then(|group| group.tabs.get_mut(ti))
            .ok_or(OpError::NoActiveTab)?;
        if tab.panes.len() >= MAX_PANES_PER_TAB {
            return Err(OpError::PaneLimit { tab: tab.id });
        }
        let target = if tab.has_pane(tab.focused) {
            tab.focused
        } else {
            tab.first_pane().ok_or(OpError::NoActiveTab)?
        };
        let mut tree = tab.tree.clone();
        let mut expected = keys(tab);
        expected.insert(pane);
        if !tree.split(target, Dir::Row, pane) || !tree_ok(&tree, &expected) {
            return Err(OpError::NotSplittable(target));
        }
        let pin = self.pins.remove(pin_index);
        tab.tree = tree;
        tab.panes.insert(pane, pin.slot);
        tab.focused = pane;
        Ok(view(ViewEffect::LayoutChanged { tab: tab.id })
            .with_view(ViewEffect::PinStripChanged)
            .with_view(ViewEffect::TabFocusChanged { tab: tab.id, pane })
            .persist_layout(PersistWhen::Now))
    }

    fn adjust_pin_strip_ratio(&mut self, step: f32) -> Done {
        let ratio = (self.pin_strip_ratio + step).clamp(MIN_PIN_STRIP_RATIO, MAX_PIN_STRIP_RATIO);
        if ratio == self.pin_strip_ratio {
            return Ok(Effects::default());
        }
        self.pin_strip_ratio = ratio;
        Ok(view(ViewEffect::PinStripChanged).persist_layout(PersistWhen::Now))
    }

    fn split_pane(
        &mut self,
        mode: IdMode,
        pane: PaneId,
        dir: Dir,
        new: PaneId,
        slot: &PaneSlot,
    ) -> Done {
        let (gi, ti) = self.find_pane(pane).ok_or(OpError::UnknownPane(pane))?;
        self.introduce(mode, IdKind::Pane, &[new])?;
        self.ensure_sessions_free(std::iter::once(slot))?;
        let tab = self
            .groups
            .get_mut(gi)
            .and_then(|g| g.tabs.get_mut(ti))
            .ok_or(OpError::UnknownPane(pane))?;
        if tab.panes.len() >= MAX_PANES_PER_TAB {
            return Err(OpError::PaneLimit { tab: tab.id });
        }
        let mut tree = tab.tree.clone();
        let mut expected = keys(tab);
        expected.insert(new);
        if !tree.split(pane, dir, new) || !tree_ok(&tree, &expected) {
            return Err(OpError::NotSplittable(pane));
        }
        tab.tree = tree;
        tab.panes.insert(new, slot.clone());
        tab.focused = new;
        Ok(view(ViewEffect::LayoutChanged { tab: tab.id })
            .with_view(ViewEffect::TabFocusChanged {
                tab: tab.id,
                pane: new,
            })
            .persist_layout(PersistWhen::Debounced))
    }

    /// Set the tab's focused pane. The host persists nothing on a focus move.
    fn focus_pane(&mut self, pane: PaneId) -> Done {
        let tab = self.tab_of_pane_mut(pane)?;
        if tab.focused == pane {
            return Ok(Effects::default());
        }
        tab.focused = pane;
        Ok(view(ViewEffect::TabFocusChanged { tab: tab.id, pane }))
    }

    fn resize_pane(&mut self, pane: PaneId, mv: Move, drag: bool) -> Done {
        let tab = self.tab_of_pane_mut(pane)?;
        let mut tree = tab.tree.clone();
        match tree.resize(pane, mv, RESIZE_STEP) {
            ResizeOutcome::Resized => {}
            ResizeOutcome::AtLimit => return Err(OpError::NoEffect(NoEffect::AtLimit)),
            ResizeOutcome::NoTarget => return Err(OpError::NoEffect(NoEffect::NoTarget)),
        }
        if !tree_ok(&tree, &keys(tab)) {
            return Err(OpError::NoEffect(NoEffect::NoTarget));
        }
        tab.tree = tree;
        let when = if drag {
            PersistWhen::Debounced
        } else {
            PersistWhen::Now
        };
        Ok(view(ViewEffect::LayoutChanged { tab: tab.id }).persist_layout(when))
    }

    /// Exchange two panes' positions. Focus does not move: the host's keyboard
    /// swap exchanges the *focused* pane (whose id does not change) and its
    /// mouse drag-swap leaves `focused_pane` alone (`run.rs` pane-lift commit).
    /// Two members of one stack trade places inside it.
    fn swap_panes(&mut self, a: PaneId, b: PaneId) -> Done {
        let pa = self.find_pane(a).ok_or(OpError::UnknownPane(a))?;
        let pb = self.find_pane(b).ok_or(OpError::UnknownPane(b))?;
        if pa != pb {
            return Err(OpError::CrossTab { a, b });
        }
        if a == b {
            return Err(OpError::NoEffect(NoEffect::SamePane));
        }
        let tab = self.tab_of_pane_mut(a)?;
        let mut tree = tab.tree.clone();
        if !tree.swap(a, b) || !tree_ok(&tree, &keys(tab)) {
            return Err(OpError::NoEffect(NoEffect::NotRearrangeable));
        }
        tab.tree = tree;
        Ok(view(ViewEffect::LayoutChanged { tab: tab.id }).persist_layout(PersistWhen::Now))
    }

    fn anchor_pane(&mut self, dragged: PaneId, target: PaneId, side: Side) -> Done {
        let pa = self
            .find_pane(dragged)
            .ok_or(OpError::UnknownPane(dragged))?;
        let pb = self.find_pane(target).ok_or(OpError::UnknownPane(target))?;
        if pa != pb {
            return Err(OpError::CrossTab {
                a: dragged,
                b: target,
            });
        }
        let tab = self.tab_of_pane_mut(dragged)?;
        let mut tree = tab.tree.clone();
        if !tree.anchor(dragged, target, side) || !tree_ok(&tree, &keys(tab)) {
            return Err(OpError::NoEffect(NoEffect::NotRearrangeable));
        }
        tab.tree = tree;
        Ok(view(ViewEffect::LayoutChanged { tab: tab.id }).persist_layout(PersistWhen::Now))
    }

    /// Expand `pane` in its stack and focus it. Focus moves even when the pane
    /// is not stacked, as the host's `activate_stack_member` does. Nothing is
    /// persisted (the host persists nothing here).
    fn activate_stack_member(&mut self, pane: PaneId) -> Done {
        let tab = self.tab_of_pane_mut(pane)?;
        let mut tree = tab.tree.clone();
        tree.activate_stack_member(pane);
        let tree_differs = tree != tab.tree;
        let focus_differs = tab.focused != pane;
        if !tree_differs && !focus_differs {
            return Ok(Effects::default());
        }
        tab.tree = tree;
        tab.focused = pane;
        let mut fx = Effects::default();
        if tree_differs {
            fx.view.push(ViewEffect::LayoutChanged { tab: tab.id });
        }
        if focus_differs {
            fx.view
                .push(ViewEffect::TabFocusChanged { tab: tab.id, pane });
        }
        Ok(fx)
    }

    /// Reorder `tab` within its group so it sits before `before` (last when
    /// `None`): the host's `move_active_tab` and `move_tab_to`, addressed by
    /// tab id so a stale op cannot move a tab somewhere it was not meant to
    /// go. The active tab stays the same *tab*, wherever it lands.
    fn move_tab(&mut self, tab: TabId, before: Option<TabId>) -> Done {
        let (gi, from) = self.find_tab(tab).ok_or(OpError::UnknownTab(tab))?;
        // The index `tab` ends up at in the list once it has been taken out.
        let g_len = self.groups.get(gi).map_or(0, |g| g.tabs.len());
        let to = match before {
            None => g_len.saturating_sub(1),
            Some(b) if b == tab => return Err(OpError::NoEffect(NoEffect::NotRearrangeable)),
            Some(b) => {
                let (bgi, bi) = self.find_tab(b).ok_or(OpError::UnknownTab(b))?;
                if bgi != gi {
                    return Err(OpError::NoEffect(NoEffect::NotRearrangeable));
                }
                if bi > from { bi - 1 } else { bi }
            }
        };
        if to == from {
            return Ok(Effects::default());
        }
        let g = self.groups.get_mut(gi).ok_or(OpError::UnknownTab(tab))?;
        let group = g.id;
        let active = g.tabs.get(g.active_tab).map(|t| t.id);
        let moved = g.tabs.remove(from);
        g.tabs.insert(to, moved);
        if let Some(i) = active.and_then(|id| g.tabs.iter().position(|t| t.id == id)) {
            g.active_tab = i;
        }
        renumber_titles(g);
        Ok(view(ViewEffect::TabsChanged { group }).persist_layout(PersistWhen::Now))
    }

    /// Move `pane` into a new tab `new_tab` right after its own (the host's
    /// `break_pane_to_tab`). The pane keeps its id and slot, so its process is
    /// untouched; the new tab becomes the group's active tab. Where the source
    /// tab's focus goes when `pane` held it follows `remove_pane` (first pane
    /// in tree order), not the host's focus history, which the model does not
    /// hold.
    fn break_pane_to_tab(&mut self, mode: IdMode, pane: PaneId, new_tab: TabId) -> Done {
        let (gi, ti) = self.find_pane(pane).ok_or(OpError::UnknownPane(pane))?;
        self.introduce(mode, IdKind::Tab, &[new_tab])?;
        let g = self.groups.get_mut(gi).ok_or(OpError::UnknownPane(pane))?;
        if g.tabs.len() >= MAX_TABS_PER_GROUP {
            return Err(OpError::TabLimit { group: g.id });
        }
        let group = g.id;
        let (src_id, mut tree, expected, slot) = {
            let src = g.tabs.get(ti).ok_or(OpError::UnknownPane(pane))?;
            if src.panes.len() <= 1 {
                return Err(OpError::LastPane { tab: src.id });
            }
            let mut expected = keys(src);
            expected.remove(&pane);
            let slot = src
                .panes
                .get(&pane)
                .cloned()
                .ok_or(OpError::UnknownPane(pane))?;
            (src.id, src.tree.clone(), expected, slot)
        };
        if !tree.remove(pane) || !tree_ok(&tree, &expected) {
            return Err(OpError::NotRemovable(pane));
        }
        let mut fx = view(ViewEffect::TabsChanged { group })
            .with_view(ViewEffect::LayoutChanged { tab: src_id })
            .with_view(ViewEffect::LayoutChanged { tab: new_tab });
        if let Some(src) = g.tabs.get_mut(ti) {
            src.panes.remove(&pane);
            src.tree = tree;
            if src.focused == pane {
                src.focused = src.first_pane().unwrap_or(src.focused);
                fx.view.push(ViewEffect::TabFocusChanged {
                    tab: src_id,
                    pane: src.focused,
                });
            }
        }
        g.tabs.insert(
            ti + 1,
            Tab::single(new_tab, (ti + 2).to_string(), pane, slot),
        );
        g.active_tab = ti + 1;
        renumber_titles(g);
        Ok(fx.persist_layout(PersistWhen::Now))
    }

    /// Move `pane` into the existing tab `dest` of its own group, beside that
    /// tab's focused pane (the host's `move_pane_to_adjacent_tab`, with the
    /// adjacency already resolved to a tab id by the client). `dest` becomes
    /// the group's active tab and `pane` its focus.
    fn move_pane_to_tab(&mut self, pane: PaneId, dest: TabId) -> Done {
        let (gi, si) = self.find_pane(pane).ok_or(OpError::UnknownPane(pane))?;
        let (dgi, di) = self.find_tab(dest).ok_or(OpError::UnknownTab(dest))?;
        if dgi != gi || di == si {
            return Err(OpError::NoEffect(NoEffect::NotRearrangeable));
        }
        let g = self.groups.get_mut(gi).ok_or(OpError::UnknownPane(pane))?;
        let (src_id, mut src_tree, src_expected, slot) = {
            let src = g.tabs.get(si).ok_or(OpError::UnknownPane(pane))?;
            if src.panes.len() <= 1 {
                return Err(OpError::LastPane { tab: src.id });
            }
            let mut expected = keys(src);
            expected.remove(&pane);
            let slot = src
                .panes
                .get(&pane)
                .cloned()
                .ok_or(OpError::UnknownPane(pane))?;
            (src.id, src.tree.clone(), expected, slot)
        };
        let (mut dst_tree, dst_expected, anchor) = {
            let dst = g.tabs.get(di).ok_or(OpError::UnknownTab(dest))?;
            if dst.panes.len() >= MAX_PANES_PER_TAB {
                return Err(OpError::PaneLimit { tab: dest });
            }
            let anchor = if dst.has_pane(dst.focused) {
                dst.focused
            } else {
                dst.first_pane().ok_or(OpError::NoActiveTab)?
            };
            let mut expected = keys(dst);
            expected.insert(pane);
            (dst.tree.clone(), expected, anchor)
        };
        if !src_tree.remove(pane) || !tree_ok(&src_tree, &src_expected) {
            return Err(OpError::NotRemovable(pane));
        }
        if !dst_tree.adopt_beside(anchor, pane) || !tree_ok(&dst_tree, &dst_expected) {
            return Err(OpError::NotSplittable(anchor));
        }
        let mut fx = view(ViewEffect::LayoutChanged { tab: src_id })
            .with_view(ViewEffect::LayoutChanged { tab: dest })
            .with_view(ViewEffect::TabFocusChanged { tab: dest, pane });
        if let Some(src) = g.tabs.get_mut(si) {
            src.panes.remove(&pane);
            src.tree = src_tree;
            if src.focused == pane {
                src.focused = src.first_pane().unwrap_or(src.focused);
                fx.view.push(ViewEffect::TabFocusChanged {
                    tab: src_id,
                    pane: src.focused,
                });
            }
        }
        if let Some(dst) = g.tabs.get_mut(di) {
            dst.panes.insert(pane, slot);
            dst.tree = dst_tree;
            dst.focused = pane;
        }
        g.active_tab = di;
        Ok(fx.persist_layout(PersistWhen::Now))
    }

    fn select_tab(&mut self, group: GroupId, tab: TabId) -> Done {
        let gi = self.find_group(group).ok_or(OpError::UnknownGroup(group))?;
        let ti = self
            .groups
            .get(gi)
            .and_then(|g| g.tabs.iter().position(|t| t.id == tab))
            .ok_or(OpError::UnknownTab(tab))?;
        if self.active_group == gi && self.groups.get(gi).is_some_and(|g| g.active_tab == ti) {
            return Ok(Effects::default());
        }
        self.active_group = gi;
        if let Some(g) = self.groups.get_mut(gi) {
            g.active_tab = ti;
        }
        Ok(Effects::default().persist_active())
    }

    fn activate_group(&mut self, group: GroupId) -> Done {
        let gi = self.find_group(group).ok_or(OpError::UnknownGroup(group))?;
        if self.active_group == gi {
            return Ok(Effects::default());
        }
        self.active_group = gi;
        Ok(Effects::default().persist_active())
    }

    fn add_group(&mut self, mode: IdMode, group: &Group, activate: bool) -> Done {
        if self.groups.len() >= MAX_GROUPS {
            return Err(OpError::GroupLimit);
        }
        if self.groups.iter().any(|g| g.name == group.name) {
            return Err(OpError::DuplicateGroupName(group.name.clone()));
        }
        self.introduce(mode, IdKind::Group, &[group.id])?;
        let tabs: Vec<TabId> = group.tabs.iter().map(|t| t.id).collect();
        self.introduce(mode, IdKind::Tab, &tabs)?;
        let panes: Vec<PaneId> = group
            .tabs
            .iter()
            .flat_map(|t| t.panes.keys().copied())
            .collect();
        self.introduce(mode, IdKind::Pane, &panes)?;
        if let Some(t) = group
            .tabs
            .iter()
            .find(|t| t.panes.len() > MAX_PANES_PER_TAB)
        {
            return Err(OpError::PaneLimit { tab: t.id });
        }
        let mut violations = Vec::new();
        group.collect_violations(
            &mut Seen {
                allow_local: mode == IdMode::Predicted,
                ..Seen::default()
            },
            &mut violations,
        );
        if let Some(v) = violations.into_iter().next() {
            return Err(OpError::Malformed(v));
        }
        self.ensure_sessions_free(group.tabs.iter().flat_map(|t| t.panes.values()))?;
        if let Some(session) = &group.drawer.session
            && self.sessions().any(|used| used == session)
        {
            return Err(OpError::SessionInUse(session.clone()));
        }
        self.groups.push(group.clone());
        if activate {
            self.active_group = self.groups.len() - 1;
        }
        let mut fx = view(ViewEffect::GroupsChanged);
        for t in &group.tabs {
            fx.view.push(ViewEffect::LayoutChanged { tab: t.id });
        }
        Ok(fx.persist_layout(PersistWhen::Debounced))
    }

    fn rename_tab(&mut self, tab: TabId, title: &str) -> Done {
        if title.is_empty() {
            return Err(OpError::EmptyTitle);
        }
        check_text(title)?;
        let (gi, ti) = self.find_tab(tab).ok_or(OpError::UnknownTab(tab))?;
        let g = self.groups.get_mut(gi).ok_or(OpError::UnknownTab(tab))?;
        let group = g.id;
        let t = g.tabs.get_mut(ti).ok_or(OpError::UnknownTab(tab))?;
        if t.title == title {
            return Ok(Effects::default());
        }
        t.title = title.to_owned();
        Ok(view(ViewEffect::TabsChanged { group }).persist_layout(PersistWhen::Now))
    }

    fn rename_pane(&mut self, pane: PaneId, title: Option<&str>) -> Done {
        if title == Some("") {
            return Err(OpError::EmptyTitle);
        }
        title.map_or(Ok(()), check_text)?;
        let tab = self.tab_of_pane_mut(pane)?;
        let tab_id = tab.id;
        let slot = tab.panes.get_mut(&pane).ok_or(OpError::UnknownPane(pane))?;
        if slot.title.as_deref() == title {
            return Ok(Effects::default());
        }
        slot.title = title.map(str::to_owned);
        Ok(view(ViewEffect::LayoutChanged { tab: tab_id }).persist_layout(PersistWhen::Debounced))
    }

    fn rename_group(&mut self, group: GroupId, name: &str, path: Option<&str>) -> Done {
        if name.is_empty() {
            return Err(OpError::EmptyTitle);
        }
        check_text(name)?;
        path.map_or(Ok(()), check_text)?;
        let gi = self.find_group(group).ok_or(OpError::UnknownGroup(group))?;
        if self.groups.iter().any(|g| g.id != group && g.name == name) {
            return Err(OpError::DuplicateGroupName(name.to_owned()));
        }
        let g = self
            .groups
            .get_mut(gi)
            .ok_or(OpError::UnknownGroup(group))?;
        let new_path = path.map_or_else(|| g.path.clone(), str::to_owned);
        if g.name == name && g.path == new_path {
            return Ok(Effects::default());
        }
        let path_changed = g.path != new_path;
        let drawer_generations = if path_changed {
            Some((
                g.drawer
                    .selection_generation
                    .checked_add(1)
                    .ok_or(OpError::RevisionExhausted)?,
                g.drawer
                    .session_generation
                    .checked_add(1)
                    .ok_or(OpError::RevisionExhausted)?,
            ))
        } else {
            None
        };
        let stale_drawer_session = if path_changed {
            g.drawer.session.take()
        } else {
            None
        };
        if let Some((selection_generation, session_generation)) = drawer_generations {
            g.drawer.selection_generation = selection_generation;
            g.drawer.session_generation = session_generation;
        }
        g.name = name.to_owned();
        g.path = new_path;
        let mut fx = view(ViewEffect::GroupsChanged).persist_layout(PersistWhen::Now);
        if let Some(session) = stale_drawer_session {
            fx.authority.push(AuthorityEffect::ReleaseDrawer {
                group,
                session,
                mode: ReleaseMode::Kill,
            });
        }
        Ok(fx)
    }

    fn reorder_groups(&mut self, order: &[GroupId]) -> Done {
        let want: BTreeSet<GroupId> = order.iter().copied().collect();
        let have: BTreeSet<GroupId> = self.groups.iter().map(|g| g.id).collect();
        if order.len() != self.groups.len() || want != have {
            return Err(OpError::BadOrder);
        }
        if self.groups.iter().map(|g| g.id).eq(order.iter().copied()) {
            return Ok(Effects::default());
        }
        let active = self.groups.get(self.active_group).map(|g| g.id);
        let mut taken: Vec<Option<Group>> = std::mem::take(&mut self.groups)
            .into_iter()
            .map(Some)
            .collect();
        self.groups = order
            .iter()
            .filter_map(|id| {
                taken
                    .iter_mut()
                    .find(|g| g.as_ref().is_some_and(|g| g.id == *id))
                    .and_then(Option::take)
            })
            .collect();
        if let Some(id) = active {
            self.active_group = self.find_group(id).unwrap_or(0);
        }
        Ok(view(ViewEffect::GroupsChanged).persist_layout(PersistWhen::Now))
    }

    fn set_group_creating(&mut self, group: GroupId, creating: bool) -> Done {
        let gi = self.find_group(group).ok_or(OpError::UnknownGroup(group))?;
        let g = self
            .groups
            .get_mut(gi)
            .ok_or(OpError::UnknownGroup(group))?;
        if g.creating == creating {
            return Ok(Effects::default());
        }
        g.creating = creating;
        Ok(view(ViewEffect::GroupsChanged).persist_layout(PersistWhen::Debounced))
    }

    fn set_drawer(&mut self, group: GroupId, open: bool, occupant: Option<&str>) -> Done {
        if occupant.is_some_and(|id| id.len() > MAX_TEXT_LEN) {
            return Err(OpError::TextTooLong);
        }
        let gi = self.find_group(group).ok_or(OpError::UnknownGroup(group))?;
        let drawer = &mut self.groups[gi].drawer;
        let next_occupant = occupant
            .map(str::to_owned)
            .or_else(|| drawer.occupant.clone());
        // An absent selection is the built-in Files occupant. Keep the raw
        // `None` representation when Files is explicitly picked so pending
        // launch guards and an attached Files PTY remain valid.
        let same_occupant = drawer_occupant_id(drawer.occupant.as_deref())
            == drawer_occupant_id(next_occupant.as_deref());
        if drawer.open == open && same_occupant {
            return Ok(Effects::default());
        }
        let mut fx = Effects::default();
        if !same_occupant {
            let selection_generation = drawer
                .selection_generation
                .checked_add(1)
                .ok_or(OpError::RevisionExhausted)?;
            let session_generation = drawer
                .session_generation
                .checked_add(1)
                .ok_or(OpError::RevisionExhausted)?;
            if let Some(session) = drawer.session.take() {
                // Switching occupants ends the outgoing manager. A later
                // switch back starts a fresh manager instead of reviving one
                // whose identity is no longer represented in the slot.
                fx.authority.push(AuthorityEffect::ReleaseDrawer {
                    group,
                    session,
                    mode: ReleaseMode::Kill,
                });
            }
            drawer.selection_generation = selection_generation;
            drawer.session_generation = session_generation;
        }
        drawer.open = open;
        if !same_occupant {
            drawer.occupant = next_occupant;
        }
        fx.view.push(ViewEffect::GroupsChanged);
        Ok(fx.persist_layout(PersistWhen::Debounced))
    }

    fn set_drawer_session(
        &mut self,
        group: GroupId,
        guard: DrawerSessionGuard<'_>,
        session: Option<&str>,
    ) -> Done {
        let gi = self.find_group(group).ok_or(OpError::UnknownGroup(group))?;
        if guard
            .expected_worktree
            .is_some_and(|path| self.groups[gi].path != path)
        {
            return Err(OpError::DrawerOccupantConflict(group));
        }
        let drawer = &self.groups[gi].drawer;
        if drawer.occupant.as_deref() != guard.occupant
            || drawer.selection_generation != guard.selection_generation
            || drawer.session_generation != guard.session_generation
            || drawer.session.as_deref() != guard.expected_session
        {
            return Err(OpError::DrawerOccupantConflict(group));
        }
        let current = drawer.session.as_deref();
        if current == session {
            return Ok(Effects::default());
        }
        if let Some(session) = session
            && self.sessions().any(|used| used == session)
        {
            return Err(OpError::SessionInUse(session.to_owned()));
        }
        let next_generation = drawer
            .session_generation
            .checked_add(1)
            .ok_or(OpError::RevisionExhausted)?;
        let old_session = current.map(str::to_owned);
        let mut fx = Effects::default();
        if let Some(old_session) = old_session {
            fx.authority.push(AuthorityEffect::ReleaseDrawer {
                group,
                session: old_session,
                mode: ReleaseMode::Kill,
            });
        }
        self.groups[gi].drawer.session = session.map(str::to_owned);
        self.groups[gi].drawer.session_generation = next_generation;
        fx.view.push(ViewEffect::GroupsChanged);
        Ok(fx.persist_layout(PersistWhen::Debounced))
    }

    /// Attach the spawn result. The host persists nothing here; the session id
    /// reaches the database with the next layout write.
    fn set_pane_session(&mut self, pane: PaneId, session: &SessionId) -> Done {
        let current = self
            .find_pane(pane)
            .and_then(|(gi, ti)| self.groups.get(gi)?.tabs.get(ti)?.panes.get(&pane))
            .or_else(|| {
                self.pins
                    .iter()
                    .find(|pin| pin.pane == pane)
                    .map(|pin| &pin.slot)
            })
            .and_then(|slot| slot.session.clone());
        if !self.owns_pane(pane) {
            return Err(OpError::UnknownPane(pane));
        }
        if current.as_ref() == Some(session) {
            return Ok(Effects::default());
        }
        if current.is_some() {
            return Err(OpError::SessionConflict(pane));
        }
        if self.sessions().any(|s| s == session) {
            return Err(OpError::SessionInUse(session.clone()));
        }
        let slot = if let Some((gi, ti)) = self.find_pane(pane) {
            self.groups
                .get_mut(gi)
                .and_then(|g| g.tabs.get_mut(ti))
                .and_then(|tab| tab.panes.get_mut(&pane))
        } else {
            self.pins
                .iter_mut()
                .find(|pin| pin.pane == pane)
                .map(|pin| &mut pin.slot)
        }
        .ok_or(OpError::UnknownPane(pane))?;
        slot.session = Some(session.clone());
        slot.startup_input = None;
        Ok(Effects::default().persist_layout(PersistWhen::Debounced))
    }

    /// Throw away a dead pane's session and ask for a fresh one in the same
    /// leaf.
    fn respawn_pane(&mut self, pane: PaneId) -> Done {
        let (gi, ti) = self.find_pane(pane).ok_or(OpError::UnknownPane(pane))?;
        let group = self.groups.get(gi).map_or(0, |g| g.id);
        let tab = self
            .groups
            .get_mut(gi)
            .and_then(|g| g.tabs.get_mut(ti))
            .ok_or(OpError::UnknownPane(pane))?;
        let tab_id = tab.id;
        let slot = tab.panes.get_mut(&pane).ok_or(OpError::UnknownPane(pane))?;
        if slot.session.is_none() && slot.provider.is_none() {
            return Ok(Effects::default());
        }
        let old = slot.session.take();
        slot.provider = None;
        slot.sandbox = None;
        let mut fx = view(ViewEffect::LayoutChanged { tab: tab_id });
        fx.release(pane, old, ReleaseMode::Kill);
        fx.authority.push(AuthorityEffect::Spawn {
            group,
            tab: tab_id,
            pane,
        });
        Ok(fx.persist_layout(PersistWhen::Debounced))
    }

    fn apply_layout(
        &mut self,
        mode: IdMode,
        tab: TabId,
        tree: &CenterTree,
        panes: &std::collections::BTreeMap<PaneId, PaneSlot>,
        focused: PaneId,
    ) -> Done {
        let (gi, ti) = self.find_tab(tab).ok_or(OpError::UnknownTab(tab))?;
        if let Some(fault) = TreeFault::of(tree) {
            return Err(OpError::Malformed(Violation::MalformedTree { tab, fault }));
        }
        let leaves: BTreeSet<PaneId> = tree.pane_ids().into_iter().collect();
        if let Some(pane) = leaves.iter().find(|p| !panes.contains_key(p)) {
            return Err(OpError::Malformed(Violation::LeafWithoutSlot {
                tab,
                pane: *pane,
            }));
        }
        if let Some(pane) = panes.keys().find(|p| !leaves.contains(p)) {
            return Err(OpError::Malformed(Violation::SlotWithoutLeaf {
                tab,
                pane: *pane,
            }));
        }
        if !leaves.contains(&focused) {
            return Err(OpError::Malformed(Violation::FocusNotLive {
                tab,
                pane: focused,
            }));
        }
        if leaves.len() > MAX_PANES_PER_TAB {
            return Err(OpError::PaneLimit { tab });
        }
        let old = self
            .groups
            .get(gi)
            .and_then(|g| g.tabs.get(ti))
            .ok_or(OpError::UnknownTab(tab))?
            .panes
            .clone();
        let fresh: Vec<PaneId> = leaves
            .iter()
            .copied()
            .filter(|p| !old.contains_key(p))
            .collect();
        self.introduce(mode, IdKind::Pane, &fresh)?;
        // A kept pane keeps its process: the new slot may not name another.
        let mut merged = std::collections::BTreeMap::new();
        for (pane, new) in panes {
            match old.get(pane) {
                Some(prev) => {
                    if new.session.is_some() && new.session != prev.session {
                        return Err(OpError::SessionConflict(*pane));
                    }
                    let mut slot = new.clone();
                    slot.session = prev.session.clone();
                    if prev.session.is_some() {
                        slot.sandbox = prev.sandbox.clone();
                    }
                    merged.insert(*pane, slot);
                }
                None => {
                    merged.insert(*pane, new.clone());
                }
            }
        }
        self.ensure_sessions_free(fresh.iter().filter_map(|p| panes.get(p)))?;
        let t = self
            .groups
            .get_mut(gi)
            .and_then(|g| g.tabs.get_mut(ti))
            .ok_or(OpError::UnknownTab(tab))?;
        if t.tree == *tree && t.panes == merged && t.focused == focused {
            return Ok(Effects::default());
        }
        let mut fx = view(ViewEffect::LayoutChanged { tab });
        for (pane, slot) in old.iter().filter(|(p, _)| !leaves.contains(p)) {
            fx.release(*pane, slot.session.clone(), ReleaseMode::Kill);
        }
        if t.focused != focused {
            fx.view
                .push(ViewEffect::TabFocusChanged { tab, pane: focused });
        }
        t.tree = tree.clone();
        t.panes = merged;
        t.focused = focused;
        // Spawns for the new panes come from the materialize plan: only if the
        // tab is shown (or a neighbour of the shown tab).
        Ok(fx.persist_layout(PersistWhen::Now))
    }

    fn tab_of_pane_mut(&mut self, pane: PaneId) -> Result<&mut Tab, OpError> {
        let (gi, ti) = self.find_pane(pane).ok_or(OpError::UnknownPane(pane))?;
        self.groups
            .get_mut(gi)
            .and_then(|g| g.tabs.get_mut(ti))
            .ok_or(OpError::UnknownPane(pane))
    }
}

fn drawer_occupant_id(occupant: Option<&str>) -> &str {
    occupant.unwrap_or("files")
}

/// `Effects` holding one view effect.
fn view(e: ViewEffect) -> Effects {
    Effects::default().with_view(e)
}

/// A name, title or path within bounds.
fn check_text(s: &str) -> Result<(), OpError> {
    if s.len() > MAX_TEXT_LEN {
        Err(OpError::TextTooLong)
    } else {
        Ok(())
    }
}

/// The pane ids of a tab's slot map.
fn keys(tab: &Tab) -> BTreeSet<PaneId> {
    tab.panes.keys().copied().collect()
}

/// Whether `tree` is well formed and its leaves are exactly `expected`.
fn tree_ok(tree: &CenterTree, expected: &BTreeSet<PaneId>) -> bool {
    TreeFault::of(tree).is_none()
        && tree.pane_ids().into_iter().collect::<BTreeSet<_>>() == *expected
}

/// Re-title ordinal-style (digit-only) tabs to their position, so chips read
/// "1 2 3" whatever the order (the host's `WorktreeGroup::renumber`).
fn renumber_titles(g: &mut Group) {
    for (i, t) in g.tabs.iter_mut().enumerate() {
        if t.title.chars().all(|c| c.is_ascii_digit()) {
            t.title = (i + 1).to_string();
        }
    }
}

fn release_all(fx: &mut Effects, tab: &Tab, mode: ReleaseMode) {
    for (pane, slot) in &tab.panes {
        fx.release(*pane, slot.session.clone(), mode);
    }
}
