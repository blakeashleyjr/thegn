//! Host-local boundary for semantic session state.
//!
//! The handle owns layout and focus mutations. Pane bytes, emulation, and
//! composition remain on the compositor's existing client path.

use crate::center::{CenterTree, Dir, Grow};
use crate::session::{CloseResult, GroupKind, Session};
use std::ops::{Deref, DerefMut};

/// A read-only semantic view of the session's structural state.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct SessionModel {
    pub(crate) id: String,
    pub(crate) groups: Vec<GroupModel>,
    pub(crate) active_group: usize,
}

/// A worktree group as represented in a semantic session snapshot.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct GroupModel {
    pub(crate) name: String,
    pub(crate) kind: GroupKind,
    pub(crate) path: String,
    pub(crate) tabs: Vec<TabModel>,
    pub(crate) active_tab: usize,
}

/// A tab's semantic layout and local presentation state.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct TabModel {
    pub(crate) title: String,
    pub(crate) center: CenterTree,
    pub(crate) focused_pane: u32,
    pub(crate) grow: Grow,
}

impl SessionModel {
    fn capture(session: &Session) -> Self {
        Self {
            id: session.id.clone(),
            groups: session
                .worktrees
                .iter()
                .map(|group| GroupModel {
                    name: group.name.clone(),
                    kind: group.kind,
                    path: group.path.clone(),
                    tabs: group
                        .tabs
                        .iter()
                        .map(|tab| TabModel {
                            title: tab.title.clone(),
                            center: tab.center.clone(),
                            focused_pane: tab.focused_pane,
                            grow: tab.grow,
                        })
                        .collect(),
                    active_tab: group.active_tab,
                })
                .collect(),
            active_group: session.active,
        }
    }
}

/// Operations over semantic session state, independent of terminal rendering.
#[allow(dead_code)]
pub(crate) trait SessionHandle {
    /// Capture the current semantic session state.
    fn snapshot(&self) -> SessionModel;

    /// Read the focused pane in the active tab without cloning the full model.
    fn focused_pane(&self) -> Option<u32>;

    /// Split the focused pane in the active tab.
    fn split(&mut self, dir: Dir, new: u32) -> bool;

    /// Close a pane, preserving the session's focus-history behavior.
    fn close_pane(&mut self, pane: u32) -> bool;

    /// Focus a pane in the active tab if it exists.
    fn focus_pane(&mut self, pane: u32) -> bool;

    /// Focus a pane and update the zoom-derived stack state.
    fn activate_stack_member(&mut self, pane: u32) -> bool;

    /// Commit a split to a previously selected tab only while its focus is unchanged.
    fn split_tab_if_focused(
        &mut self,
        group: &str,
        tab: usize,
        focused_pane: u32,
        dir: Dir,
        new: u32,
    ) -> bool;

    /// Swap or anchor panes in the active tab.
    fn rearrange_panes(
        &mut self,
        dragged: u32,
        target: u32,
        anchor: Option<crate::center::Side>,
    ) -> bool;

    /// Read the active tab without allocating a semantic snapshot.
    fn active_tab_view(&self) -> Option<&crate::session::Tab>;

    /// Append and activate a tab in the active group.
    fn add_tab(&mut self) -> Option<usize>;

    /// Install the newly reserved pane as a single-pane active tab.
    fn open_pane(&mut self, pane: u32) -> bool;

    /// Close the active tab, refusing to remove the group's final tab.
    fn close_tab(&mut self) -> CloseResult;

    /// Move to the next or previous tab in the active group.
    fn cycle_tab(&mut self, next: bool);

    /// Focus a group and tab, clamping to the available indices.
    fn switch_to_tab(&mut self, group: usize, tab: usize);

    /// Focus a group, clamping to the available indices.
    fn switch_to_group(&mut self, group: usize);

    /// Move a tab within the active group or between active tabs.
    fn move_active_tab(&mut self, right: bool) -> bool;

    /// Move a pane out of its tab into a new tab of its own, refusing a tab's
    /// only pane.
    fn break_pane_to_tab(&mut self, pane: u32) -> bool;

    /// Move a pane from the active tab into the next or previous tab of the
    /// active group, focusing it there and activating that tab.
    fn move_pane_to_adjacent_tab(&mut self, pane: u32, next: bool) -> bool;

    /// Install a restored terminal group and activate it.
    fn restore_group(&mut self, group: crate::session::WorktreeGroup) -> usize;
}

/// The current in-process implementation of `SessionHandle`.
pub(crate) struct LocalSession {
    session: Session,
}

impl LocalSession {
    pub(crate) fn new(session: Session) -> Self {
        Self { session }
    }
}

impl Deref for LocalSession {
    type Target = Session;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

impl DerefMut for LocalSession {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.session
    }
}

impl SessionHandle for LocalSession {
    fn snapshot(&self) -> SessionModel {
        SessionModel::capture(&self.session)
    }

    fn focused_pane(&self) -> Option<u32> {
        self.session.active_tab().map(|tab| tab.focused_pane)
    }

    fn split(&mut self, dir: Dir, new: u32) -> bool {
        self.session
            .active_tab_mut()
            .is_some_and(|tab| tab.split_focused(dir, new))
    }

    fn close_pane(&mut self, pane: u32) -> bool {
        self.session
            .active_tab_mut()
            .is_some_and(|tab| tab.remove_pane_and_refocus(pane))
    }

    fn focus_pane(&mut self, pane: u32) -> bool {
        self.session
            .active_tab_mut()
            .is_some_and(|tab| tab.apply_op(&crate::session::SessionOp::FocusPane { pane }))
    }

    fn activate_stack_member(&mut self, pane: u32) -> bool {
        self.focus_pane(pane)
    }

    fn split_tab_if_focused(
        &mut self,
        group: &str,
        tab: usize,
        focused_pane: u32,
        dir: Dir,
        new: u32,
    ) -> bool {
        let Some(group_index) = self
            .session
            .worktrees
            .iter()
            .position(|item| item.name == group)
        else {
            return false;
        };
        let Some(target) = self.session.worktrees[group_index].tabs.get_mut(tab) else {
            return false;
        };
        target.focused_pane == focused_pane && target.split_focused(dir, new)
    }

    fn rearrange_panes(
        &mut self,
        dragged: u32,
        target: u32,
        anchor: Option<crate::center::Side>,
    ) -> bool {
        self.session
            .active_tab_mut()
            .is_some_and(|tab| match anchor {
                Some(side) => tab.center.anchor(dragged, target, side),
                None => tab.center.swap(dragged, target),
            })
    }

    fn active_tab_view(&self) -> Option<&crate::session::Tab> {
        self.session.active_tab()
    }

    fn add_tab(&mut self) -> Option<usize> {
        self.session.active_group_mut().map(|group| group.add_tab())
    }

    fn open_pane(&mut self, pane: u32) -> bool {
        let Some(tab) = self
            .session
            .active_group_mut()
            .and_then(|group| group.active_tab_mut())
        else {
            return false;
        };
        tab.center = CenterTree::Leaf(pane);
        tab.focus_pane(pane);
        true
    }

    fn close_tab(&mut self) -> CloseResult {
        self.session.close_active_tab()
    }

    fn cycle_tab(&mut self, next: bool) {
        if next {
            self.session.next_tab();
        } else {
            self.session.prev_tab();
        }
    }

    fn switch_to_tab(&mut self, group: usize, tab: usize) {
        self.session.switch_to_tab(group, tab);
    }

    fn switch_to_group(&mut self, group: usize) {
        self.session.switch_to(group);
    }

    fn move_active_tab(&mut self, right: bool) -> bool {
        self.session.move_active_tab(right)
    }

    fn break_pane_to_tab(&mut self, pane: u32) -> bool {
        self.session.break_pane_to_tab(pane)
    }

    fn move_pane_to_adjacent_tab(&mut self, pane: u32, next: bool) -> bool {
        self.session.move_pane_to_adjacent_tab(pane, next)
    }

    fn restore_group(&mut self, group: crate::session::WorktreeGroup) -> usize {
        self.session.worktrees.push(group);
        self.session.active = self.session.worktrees.len() - 1;
        self.session.active
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::center::Dir;
    use crate::render_plan::{Damage, Overlays, RenderPlan};
    use crate::session::WorktreeGroup;

    fn session() -> Session {
        let mut session = Session::default();
        session.add_group(WorktreeGroup::new("home", GroupKind::Home, "/repo"));
        session
    }

    #[test]
    fn handle_routed_split_plans_a_full_frame() {
        let mut handle = LocalSession::new(session());
        let split_applied = handle.split(Dir::Row, 1);
        assert!(split_applied);

        let damage = Damage {
            chrome: split_applied,
            ..Damage::default()
        };
        assert_eq!(
            crate::render_plan::plan(&damage, &Overlays::default()),
            RenderPlan::Full
        );
        assert_eq!(handle.snapshot().groups[0].tabs[0].focused_pane, 1);
    }

    #[test]
    fn close_and_focus_are_routed_through_the_handle() {
        let mut handle = LocalSession::new(session());
        assert!(handle.split(Dir::Row, 1));
        assert!(handle.split(Dir::Col, 2));
        assert!(handle.focus_pane(1));
        assert!(handle.close_pane(1));
        let snapshot = handle.snapshot();
        let tab = &snapshot.groups[0].tabs[0];
        assert_eq!(tab.focused_pane, 2);
        assert_eq!(tab.center.pane_ids(), vec![0, 2]);
    }

    #[test]
    fn tab_and_group_switching_are_routed_through_the_handle() {
        let mut handle = LocalSession::new(session());
        assert_eq!(handle.add_tab(), Some(1));
        assert!(handle.open_pane(3));
        assert_eq!(handle.add_tab(), Some(2));
        assert!(matches!(handle.close_tab(), CloseResult::Tab(_)));
        handle.switch_to_group(0);
        handle.cycle_tab(false);
        assert_eq!(handle.snapshot().groups[0].active_tab, 0);
        handle.switch_to_tab(0, 1);
        let snapshot = handle.snapshot();
        assert_eq!(snapshot.active_group, 0);
        assert_eq!(snapshot.groups[0].active_tab, 1);
        assert_eq!(snapshot.groups[0].tabs[1].focused_pane, 3);

        let group = WorktreeGroup::new("branch", GroupKind::Branch, "/repo/branch");
        handle.worktrees.push(group);
        handle.switch_to_group(1);
        assert_eq!(handle.snapshot().active_group, 1);
    }

    #[test]
    fn move_pane_to_adjacent_tab_is_routed_through_the_handle() {
        let mut handle = LocalSession::new(session());
        assert!(handle.split(Dir::Row, 1));
        assert_eq!(handle.add_tab(), Some(1));
        assert!(handle.open_pane(2));
        handle.switch_to_tab(0, 0);

        assert!(handle.move_pane_to_adjacent_tab(1, true));
        let snapshot = handle.snapshot();
        let group = &snapshot.groups[0];
        assert_eq!(group.tabs[0].center.pane_ids(), vec![0]);
        let moved_into = group.tabs[1].center.pane_ids();
        assert!(moved_into.contains(&1) && moved_into.contains(&2));
        assert_eq!(group.active_tab, 1);
        assert_eq!(group.tabs[1].focused_pane, 1);

        assert!(
            !handle.move_pane_to_adjacent_tab(1, true),
            "no tab after the last"
        );
    }

    #[test]
    fn close_pane_detaches_like_promote() {
        // PromotePin detaches the focused leaf through `close_pane`; the
        // result must match the old remove + after_pane_closed pair.
        let mut handle = LocalSession::new(session());
        assert!(handle.split(Dir::Row, 1));
        assert!(handle.focus_pane(1));
        assert!(handle.close_pane(1));
        let snapshot = handle.snapshot();
        let tab = &snapshot.groups[0].tabs[0];
        assert_eq!(tab.center.pane_ids(), vec![0]);
        assert_eq!(tab.focused_pane, 0);
    }
}
