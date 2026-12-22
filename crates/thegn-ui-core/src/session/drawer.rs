//! Shared authority contract for a worktree drawer's daemon PTY.
//!
//! Frontends resolve the selected occupant against their configured catalog,
//! then use this snapshot to either attach to the worktree's existing PTY or
//! launch one and record it with the guarded [`SessionOp::SetDrawerSession`].
//! Hiding a drawer does not clear its session. A frontend detaches only its
//! own pane attachment; it must not release the shared session for that.

use super::{AuthorityEffect, GroupId, GroupKind, ReleaseMode, SessionId, SessionModel, SessionOp};
use std::collections::HashMap;

/// A launch ticket captured before starting a new drawer PTY.
///
/// The generations and expected session serialize concurrent launches through
/// `SetDrawerSession`: only one result can claim the shared slot. A losing
/// launch must be cleaned up with [`Self::rejected_launch_cleanup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerLaunch {
    pub group: GroupId,
    pub worktree: String,
    pub occupant: String,
    /// The raw shared selection used as the reducer's concurrency guard.
    /// `None` means the built-in files occupant is selected by default.
    pub selected_occupant: Option<String>,
    pub selection_generation: u64,
    pub session_generation: u64,
    pub expected_session: Option<SessionId>,
}

impl DrawerLaunch {
    /// Build the authority op that attaches the newly launched PTY.
    pub fn attach_op(&self, session: SessionId) -> SessionOp {
        SessionOp::SetDrawerSession {
            group: self.group,
            expected_worktree: Some(self.worktree.clone()),
            occupant: self.selected_occupant.clone(),
            selection_generation: self.selection_generation,
            session_generation: self.session_generation,
            expected_session: self.expected_session.clone(),
            session: Some(session),
        }
    }

    /// Release a fresh PTY when its guarded attach was rejected as stale.
    pub fn rejected_launch_cleanup(&self, session: SessionId) -> AuthorityEffect {
        AuthorityEffect::ReleaseDrawer {
            group: self.group,
            session,
            mode: ReleaseMode::Kill,
        }
    }
}

/// One client's attachment to the shared drawer PTY.
///
/// The `session` is shared; the pane attachment is local to the frontend.
/// Detaching this value only drops that client's pane attachment and never
/// changes the shared drawer slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerAttachment {
    pub group: GroupId,
    pub worktree: String,
    pub occupant: String,
    pub session: SessionId,
    pub visible: bool,
}

/// The authority's next action for one worktree drawer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawerPlan {
    /// Attach this frontend's pane to the already-owned PTY.
    Attach(DrawerAttachment),
    /// No PTY is recorded; launch the selected occupant and attach its result.
    Launch(DrawerLaunch),
}

/// A session release that a pane authority must execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerRelease {
    pub group: GroupId,
    pub session: SessionId,
    pub mode: ReleaseMode,
}

/// Frontend-local attachments keyed by client and worktree group.
///
/// This tracks which pane attachment belongs to which client. Removing one
/// entry never clears the shared model's PTY or another client's attachment.
#[derive(Debug, Default)]
pub struct DrawerClientAttachments {
    attached: HashMap<(u64, GroupId), DrawerAttachment>,
}

impl DrawerClientAttachments {
    /// Record a client's attachment. Replacing a prior entry returns it so
    /// the caller can detach that client's old pane.
    pub fn attach(
        &mut self,
        client: u64,
        attachment: DrawerAttachment,
    ) -> Option<DrawerAttachment> {
        self.attached.insert((client, attachment.group), attachment)
    }

    /// Drop one client's attachment without releasing the shared PTY.
    pub fn detach(&mut self, client: u64, group: GroupId) -> Option<DrawerAttachment> {
        self.attached.remove(&(client, group))
    }

    /// The session a client currently has attached for a worktree.
    pub fn session(&self, client: u64, group: GroupId) -> Option<&str> {
        self.attached
            .get(&(client, group))
            .map(|attachment| attachment.session.as_str())
    }
}

/// Consume the drawer release effect while preserving its requested policy.
///
/// Callers map `Kill` to a session kill after dropping their own attachment;
/// `Detach` drops only the authority's attachment and leaves the PTY alive.
pub fn consume_drawer_release(effect: &AuthorityEffect) -> Option<DrawerRelease> {
    match effect {
        AuthorityEffect::ReleaseDrawer {
            group,
            session,
            mode,
        } => Some(DrawerRelease {
            group: *group,
            session: session.clone(),
            mode: *mode,
        }),
        _ => None,
    }
}

/// Resolve a worktree's selected drawer occupant into an attach or launch plan.
///
/// `occupant_exists` is supplied by the authority's configured drawer catalog,
/// so invalid or unavailable occupant ids cannot be launched. An absent
/// selection uses the stable built-in `files` occupant id. A recorded session
/// remains attachable while hidden, allowing a frontend to keep its PTY
/// attachment alive across hide/reopen.
pub fn drawer_plan(
    model: &SessionModel,
    group_id: GroupId,
    occupant_exists: impl FnOnce(&str) -> bool,
) -> Option<DrawerPlan> {
    let group = model.group(group_id)?;
    if group.kind == GroupKind::Terminal || group.creating || group.path.is_empty() {
        return None;
    }
    let occupant = group
        .drawer
        .occupant
        .as_deref()
        .unwrap_or("files")
        .to_owned();
    if let Some(session) = &group.drawer.session {
        return Some(DrawerPlan::Attach(DrawerAttachment {
            group: group_id,
            worktree: group.path.clone(),
            occupant: occupant.clone(),
            session: session.clone(),
            visible: group.drawer.open,
        }));
    }
    if !occupant_exists(&occupant) {
        return None;
    }
    if !group.drawer.open {
        return None;
    }
    Some(DrawerPlan::Launch(DrawerLaunch {
        group: group_id,
        worktree: group.path.clone(),
        occupant,
        selected_occupant: group.drawer.occupant.clone(),
        selection_generation: group.drawer.selection_generation,
        session_generation: group.drawer.session_generation,
        expected_session: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Group, Tab};

    fn model() -> (SessionModel, GroupId) {
        let mut model = SessionModel::new();
        let group = Group::new(
            0,
            "repo/feature",
            GroupKind::Branch,
            "/work/repo-feature",
            Tab::single(0, "main", 0, Default::default()),
        );
        model
            .apply(&SessionOp::AddGroup {
                group,
                activate: true,
            })
            .unwrap();
        model
            .apply(&SessionOp::SetDrawer {
                group: 0,
                open: true,
                occupant: None,
            })
            .unwrap();
        (model, 0)
    }

    #[test]
    fn resolves_the_selected_worktree_occupant_and_launch_ticket() {
        let (model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |id| id == "files").unwrap()
        else {
            panic!("an open empty drawer should launch");
        };
        assert_eq!(ticket.worktree, "/work/repo-feature");
        assert_eq!(ticket.occupant, "files");
        assert!(drawer_plan(&model, group, |_| false).is_none());
    }

    #[test]
    fn explicit_files_pick_preserves_an_implicit_files_launch_ticket() {
        let (mut model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("expected initial implicit Files launch");
        };
        let drawer = &model.group(group).unwrap().drawer;
        let generations = (drawer.selection_generation, drawer.session_generation);

        let effects = model
            .apply(&SessionOp::SetDrawer {
                group,
                open: true,
                occupant: Some("files".into()),
            })
            .unwrap();
        let drawer = &model.group(group).unwrap().drawer;
        assert_eq!(drawer.occupant, None);
        assert_eq!(
            (drawer.selection_generation, drawer.session_generation),
            generations
        );
        assert!(effects.authority.is_empty());
        model.apply(&ticket.attach_op("files-pty".into())).unwrap();
        assert_eq!(
            drawer_plan(&model, group, |_| true),
            Some(DrawerPlan::Attach(DrawerAttachment {
                group,
                worktree: "/work/repo-feature".into(),
                occupant: "files".into(),
                session: "files-pty".into(),
                visible: true,
            }))
        );
    }

    #[test]
    fn explicit_files_pick_keeps_an_implicit_files_pty_attached() {
        let (mut model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("expected initial implicit Files launch");
        };
        model.apply(&ticket.attach_op("files-pty".into())).unwrap();
        let drawer = &model.group(group).unwrap().drawer;
        let generations = (drawer.selection_generation, drawer.session_generation);

        let effects = model
            .apply(&SessionOp::SetDrawer {
                group,
                open: true,
                occupant: Some("files".into()),
            })
            .unwrap();

        let drawer = &model.group(group).unwrap().drawer;
        assert_eq!(drawer.occupant, None);
        assert_eq!(drawer.session.as_deref(), Some("files-pty"));
        assert_eq!(
            (drawer.selection_generation, drawer.session_generation),
            generations
        );
        assert!(effects.authority.is_empty());
        assert!(matches!(
            drawer_plan(&model, group, |_| true),
            Some(DrawerPlan::Attach(DrawerAttachment {
                session,
                occupant,
                ..
            })) if session == "files-pty" && occupant == "files"
        ));
    }

    #[test]
    fn clients_attach_and_detach_independently_while_hidden_session_is_reused() {
        let (mut model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("expected initial launch");
        };
        model.apply(&ticket.attach_op("drawer-pty".into())).unwrap();
        model
            .apply(&SessionOp::SetDrawer {
                group,
                open: false,
                occupant: None,
            })
            .unwrap();

        let DrawerPlan::Attach(first) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("first client should reuse the PTY");
        };
        let DrawerPlan::Attach(second) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("second client should reuse the PTY");
        };
        assert_eq!(first.session, second.session);
        assert!(!first.visible && !second.visible);

        let mut clients = DrawerClientAttachments::default();
        clients.attach(11, first.clone());
        clients.attach(22, second.clone());
        assert_eq!(clients.detach(11, group), Some(first));
        assert_eq!(clients.session(11, group), None);
        assert_eq!(clients.session(22, group), Some("drawer-pty"));
        assert_eq!(
            drawer_plan(&model, group, |_| true),
            Some(DrawerPlan::Attach(second))
        );
    }

    #[test]
    fn losing_a_late_launch_produces_kill_cleanup() {
        let (mut model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("expected initial launch");
        };
        model
            .apply(&SessionOp::SetDrawer {
                group,
                open: true,
                occupant: Some("tool:yazi".into()),
            })
            .unwrap();
        assert!(
            model.group(group).unwrap().drawer.selection_generation > ticket.selection_generation
        );
        assert!(model.apply(&ticket.attach_op("late-pty".into())).is_err());
        assert_eq!(
            ticket.rejected_launch_cleanup("late-pty".into()),
            AuthorityEffect::ReleaseDrawer {
                group,
                session: "late-pty".into(),
                mode: ReleaseMode::Kill,
            }
        );
    }

    #[test]
    fn launch_from_a_superseded_worktree_path_is_rejected_and_killed() {
        let (mut model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("expected initial launch");
        };
        model
            .apply(&SessionOp::RenameGroup {
                group,
                name: "repo/feature".into(),
                path: Some("/work/repo-feature-repointed".into()),
            })
            .unwrap();

        let stale_session = "stale-worktree-pty".to_owned();
        assert!(
            model
                .apply(&ticket.attach_op(stale_session.clone()))
                .is_err()
        );
        assert_eq!(model.group(group).unwrap().drawer.session, None);
        assert_eq!(
            ticket.rejected_launch_cleanup(stale_session.clone()),
            AuthorityEffect::ReleaseDrawer {
                group,
                session: stale_session,
                mode: ReleaseMode::Kill,
            }
        );
    }

    #[test]
    fn returning_to_a_worktree_path_does_not_revive_an_old_launch() {
        let (mut model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("expected initial launch");
        };
        let original_generations = {
            let drawer = &model.group(group).unwrap().drawer;
            (drawer.selection_generation, drawer.session_generation)
        };

        for path in ["/work/other", "/work/repo-feature"] {
            model
                .apply(&SessionOp::RenameGroup {
                    group,
                    name: "repo/feature".into(),
                    path: Some(path.into()),
                })
                .unwrap();
        }

        let drawer = &model.group(group).unwrap().drawer;
        assert_eq!(drawer.selection_generation, original_generations.0 + 2);
        assert_eq!(drawer.session_generation, original_generations.1 + 2);
        assert!(model.apply(&ticket.attach_op("stale-pty".into())).is_err());
        assert_eq!(model.group(group).unwrap().drawer.session, None);
    }

    #[test]
    fn changing_worktree_path_releases_recorded_pty_but_renaming_does_not() {
        let (mut model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("expected initial launch");
        };
        model.apply(&ticket.attach_op("drawer-pty".into())).unwrap();

        let rename = model
            .apply(&SessionOp::RenameGroup {
                group,
                name: "new display name".into(),
                path: None,
            })
            .unwrap();
        assert!(
            !rename
                .authority
                .iter()
                .any(|effect| matches!(effect, AuthorityEffect::ReleaseDrawer { .. }))
        );
        assert_eq!(
            model.group(group).unwrap().drawer.session.as_deref(),
            Some("drawer-pty")
        );

        let changed_path = model
            .apply(&SessionOp::RenameGroup {
                group,
                name: "new display name".into(),
                path: Some("/work/repointed".into()),
            })
            .unwrap();
        assert!(
            changed_path
                .authority
                .contains(&AuthorityEffect::ReleaseDrawer {
                    group,
                    session: "drawer-pty".into(),
                    mode: ReleaseMode::Kill,
                })
        );
        assert_eq!(model.group(group).unwrap().drawer.session, None);
    }

    #[test]
    fn recorded_session_reuse_does_not_require_a_catalog_lookup() {
        let (mut model, group) = model();
        let DrawerPlan::Launch(ticket) = drawer_plan(&model, group, |_| true).unwrap() else {
            panic!("expected initial launch");
        };
        model.apply(&ticket.attach_op("drawer-pty".into())).unwrap();

        assert_eq!(
            drawer_plan(&model, group, |_| false),
            Some(DrawerPlan::Attach(DrawerAttachment {
                group,
                worktree: "/work/repo-feature".into(),
                occupant: "files".into(),
                session: "drawer-pty".into(),
                visible: true,
            }))
        );
    }

    #[test]
    fn release_consumer_keeps_the_reducer_release_mode() {
        let effect = AuthorityEffect::ReleaseDrawer {
            group: 7,
            session: "drawer-pty".into(),
            mode: ReleaseMode::Detach,
        };
        assert_eq!(
            consume_drawer_release(&effect),
            Some(DrawerRelease {
                group: 7,
                session: "drawer-pty".into(),
                mode: ReleaseMode::Detach,
            })
        );
    }
}
