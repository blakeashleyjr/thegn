//! What the world must do after an op, split by who may do it.
//!
//! The reducer performs none of it. The split is a type-level fence:
//!
//! * [`AuthorityEffect`]s change the world outside the model — spawn a
//!   process, kill one, write a database. Only the authority may act on them.
//!   A follower that killed a process for an op the authority later rejects,
//!   or spawned one under an id that is about to be remapped, would corrupt
//!   the session, so a follower is never *handed* one: only
//!   [`SessionModel::apply`](super::SessionModel::apply) returns [`Effects`];
//!   [`SessionModel::apply_delta`](super::SessionModel::apply_delta),
//!   [`SessionModel::apply_predicted`](super::SessionModel::apply_predicted)
//!   and the [`Replica`](super::Replica) return `Vec<ViewEffect>`.
//! * [`ViewEffect`]s are repaint hints any frontend may act on.

use serde::{Deserialize, Serialize};

use crate::center::PaneId;

use super::{Focus, GroupId, SessionId, TabId};

/// How a pane that left the session is treated.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseMode {
    /// End the process: the pane was closed.
    #[default]
    Kill,
    /// Leave the process alive and hand it to someone else: a pane promoted to
    /// the pin strip, or a workspace parked rather than closed.
    Detach,
}

/// When the authority should write a layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistWhen {
    /// The host persists at this op (its `persist_session_layout`): close,
    /// swap, resize, apply-layout.
    Now,
    /// The host persists nothing at this op — the change reaches the database
    /// at its next full persist — or the op is one of a stream (a border
    /// drag). Coalesce: mark dirty, write once the stream goes quiet.
    Debounced,
}

/// Something only the authority may do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum AuthorityEffect {
    /// Materialize the pane: attach to `slot.session` if one is known, else
    /// spawn a PTY (resolving `slot.tool`, `slot.startup_input` and the
    /// authority's own cwd rules) and report back with
    /// [`SessionOp::SetPaneSession`](super::SessionOp::SetPaneSession).
    ///
    /// Emitted when a pane *becomes eligible*
    /// ([`SessionModel::materialize_plan`](super::SessionModel::materialize_plan)):
    /// the tab is shown, or neighbours the one shown. Never for a pane in a
    /// background group, or in a creation placeholder. Idempotent for the
    /// authority: a pane it already holds a runtime for is skipped.
    Spawn {
        group: GroupId,
        tab: TabId,
        pane: PaneId,
    },
    /// The pane left the model: end `session` (if it had one), or leave it
    /// running for a new owner.
    Release {
        pane: PaneId,
        session: Option<SessionId>,
        mode: ReleaseMode,
    },
    /// The worktree drawer left the model or changed occupants. Its PTY is
    /// independent of the center panes, but follows the same release policy.
    ReleaseDrawer {
        group: GroupId,
        session: SessionId,
        mode: ReleaseMode,
    },
    /// Write the full layout (tree, focus, per-pane capture, scrollback).
    PersistLayout { when: PersistWhen },
    /// Write only the active pointers (the host's cheap
    /// `persist_active_focus`).
    PersistActive,
}

/// A repaint hint any frontend may act on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum ViewEffect {
    /// The tab's tree, weights or panes changed; relayout (and, on the
    /// authority, resize PTYs).
    LayoutChanged { tab: TabId },
    /// A group's tab list changed (added, closed, renamed).
    TabsChanged { group: GroupId },
    /// The group list changed (added, closed, renamed, reordered, a creation
    /// placeholder finished).
    GroupsChanged,
    /// The shared focus triple moved (`None`: the session is now empty).
    FocusChanged { focus: Option<Focus> },
    /// A tab's remembered focused pane changed (which may not be the shared
    /// focus).
    TabFocusChanged { tab: TabId, pane: PaneId },
    /// Pin membership or shared strip presentation changed.
    PinStripChanged,
}

/// Everything one applied op asks for. Empty exactly when the op changed
/// nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Effects {
    /// What only the authority may do.
    pub authority: Vec<AuthorityEffect>,
    /// What any frontend may do.
    pub view: Vec<ViewEffect>,
}

impl Effects {
    /// Whether the op changed nothing.
    pub fn is_empty(&self) -> bool {
        self.authority.is_empty() && self.view.is_empty()
    }

    /// Whether any [`AuthorityEffect::PersistLayout`] or
    /// [`AuthorityEffect::PersistActive`] is present.
    pub fn persists(&self) -> bool {
        self.authority.iter().any(|e| {
            matches!(
                e,
                AuthorityEffect::PersistLayout { .. } | AuthorityEffect::PersistActive
            )
        })
    }

    /// The panes asked to be materialized, in effect order.
    pub fn spawned(&self) -> Vec<PaneId> {
        self.authority
            .iter()
            .filter_map(|e| match e {
                AuthorityEffect::Spawn { pane, .. } => Some(*pane),
                _ => None,
            })
            .collect()
    }

    /// The panes released, in effect order.
    pub fn released(&self) -> Vec<PaneId> {
        self.authority
            .iter()
            .filter_map(|e| match e {
                AuthorityEffect::Release { pane, .. } => Some(*pane),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn persist_layout(mut self, when: PersistWhen) -> Effects {
        self.authority.push(AuthorityEffect::PersistLayout { when });
        self
    }

    pub(crate) fn persist_active(mut self) -> Effects {
        self.authority.push(AuthorityEffect::PersistActive);
        self
    }

    pub(crate) fn with_view(mut self, e: ViewEffect) -> Effects {
        self.view.push(e);
        self
    }

    pub(crate) fn release(&mut self, pane: PaneId, session: Option<SessionId>, mode: ReleaseMode) {
        self.authority.push(AuthorityEffect::Release {
            pane,
            session,
            mode,
        });
    }
}
