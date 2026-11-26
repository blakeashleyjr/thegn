//! The TUI's structural session seam.
//!
//! `LocalSession` still delegates to the loop-owned host model. This is the
//! first migration cut: production close-pane changes go through a narrow
//! handle. Pane process effects and subscription delivery remain owned by the
//! loop.

use crate::session::Session;

/// Structural operations exposed to TUI actions while the daemon authority is
/// introduced behind the same boundary.
pub(crate) trait SessionHandle {
    /// Remove a pane and refocus per the tab's most-recently-focused rule
    /// (the first remaining leaf when its history holds no survivor), refusing
    /// the final pane of a tab. The caller remains responsible for releasing its PTY.
    fn close_pane(&mut self, pane: u32) -> bool;
}

/// A temporary adapter around the existing in-loop session owner.
pub(crate) struct LocalSession<'a> {
    session: &'a mut Session,
}

impl<'a> LocalSession<'a> {
    pub(crate) fn new(session: &'a mut Session) -> Self {
        Self { session }
    }
}

impl SessionHandle for LocalSession<'_> {
    fn close_pane(&mut self, pane: u32) -> bool {
        let Some(tab) = self.session.active_tab_mut() else {
            return false;
        };
        let pane_ids = tab.center.pane_ids();
        if !pane_ids.contains(&pane) || pane_ids.len() <= 1 {
            return false;
        }
        // The single close entry point: removes the leaf, then applies the
        // most-recently-focused refocus rule (`Tab::after_pane_closed`).
        if !tab.remove_pane_and_refocus(pane) {
            return false;
        }
        tab.pane_cwds.remove(&pane);
        tab.pane_cmds.remove(&pane);
        tab.pane_sessions.remove(&pane);
        tab.pane_scrollback.remove(&pane);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{LocalSession, SessionHandle};
    use crate::session::{GroupKind as HostGroupKind, Session, WorktreeGroup};

    #[test]
    fn local_handle_closes_focused_pane_in_active_tab() {
        let mut group = WorktreeGroup::new("repo/main", HostGroupKind::Home, "/repo");
        let tab = group.active_tab_mut().unwrap();
        assert!(tab.center.split(0, crate::center::Dir::Row, 1));
        tab.focused_pane = 1;
        let mut session = Session {
            id: "test-session".into(),
            worktrees: vec![group],
            active: 0,
        };

        assert!(LocalSession::new(&mut session).close_pane(1));
        let tab = session.active_tab().unwrap();
        assert_eq!(tab.center.pane_ids(), vec![0]);
        assert_eq!(tab.focused_pane, 0);
    }

    #[test]
    fn close_targets_active_tab_when_placeholder_ids_repeat() {
        let mut group = WorktreeGroup::new("repo/main", HostGroupKind::Home, "/repo");
        assert!(group.tabs[0].center.split(0, crate::center::Dir::Row, 1));
        let mut later = crate::session::Tab::new("2");
        assert!(later.center.split(0, crate::center::Dir::Row, 2));
        later.focused_pane = 0;
        group.tabs.push(later);
        group.active_tab = 1;
        let mut session = Session {
            id: "test-session".into(),
            worktrees: vec![group],
            active: 0,
        };

        assert!(LocalSession::new(&mut session).close_pane(0));

        assert_eq!(session.worktrees[0].tabs[0].center.pane_ids(), vec![0, 1]);
        assert_eq!(session.worktrees[0].tabs[1].center.pane_ids(), vec![2]);
        assert_eq!(session.worktrees[0].tabs[1].focused_pane, 2);
    }

    #[test]
    fn close_refuses_the_last_pane() {
        let mut group = WorktreeGroup::new("repo/main", HostGroupKind::Home, "/repo");
        group.tabs[0].pane_cwds.insert(0, "/repo".into());
        let mut session = Session {
            id: "test-session".into(),
            worktrees: vec![group],
            active: 0,
        };

        assert!(!LocalSession::new(&mut session).close_pane(0));
        let tab = session.active_tab().unwrap();
        assert_eq!(tab.center.pane_ids(), vec![0]);
        assert_eq!(tab.pane_cwds.get(&0).map(String::as_str), Some("/repo"));
    }
}
