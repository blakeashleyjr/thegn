//! The op vocabulary, client requests, revisioned deltas and acknowledgements.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::center::{CenterTree, Dir, Move, PaneId, Side};

use super::ids::{IdBinding, IdRole};
use super::{
    ClientIds, Effects, Group, GroupId, IdKind, OpError, PaneSlot, ReleaseMode, SessionId,
    SessionModel, TabId, ViewEffect,
};

fn yes() -> bool {
    true
}

/// How a tab was closed, which decides what happens to the active tab.
///
/// The host has two rules and no common one: closing the *active* tab by hand
/// (`Session::close_active_tab`) re-numbers the chips, while a tab whose shell
/// exited in the background (`pty_drain::detach_exited_terminal`,
/// `workspace_pool`) is removed and the active index merely clamped — no
/// decrement, no renumber. Both are reproduced; neither is "better".
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosePolicy {
    /// A user close: renumber digit-titled chips; closing a tab *before* the
    /// active one keeps the same tab active (the host has no such path — only
    /// the active tab is closed by hand — so this is the natural extension for
    /// a client closing by id).
    #[default]
    Interactive,
    /// A shell that exited in the background: remove the tab, clamp the active
    /// index, nothing else.
    Exited,
}

/// One mutation of the shared session. Serde-tagged (`{"op": "split_pane", …}`),
/// so the same value is the in-loop call, the request a client sends and the
/// body of a [`SessionDelta`].
///
/// **Ops carry resolved ids, never geometry and never "the focused thing".**
/// Spatial focus, swap and the smart split direction depend on the client's own
/// layout rectangle, so the client resolves them
/// ([`resolve_neighbor`](super::resolve_neighbor),
/// [`smart_split_dir`](super::smart_split_dir)) and sends ids. Close-focused
/// and cycle-tab are likewise resolved by the client ([`ClientView`](super::ClientView))
/// into [`SessionOp::ClosePane`] / [`SessionOp::CloseTab`] /
/// [`SessionOp::SelectTab`], so a GUI with an independent view can never close
/// the TUI's focused pane.
///
/// **New ids.** A client sends *placeholders* (see [`ids`](super::LOCAL_ID_BASE))
/// in every field that introduces something new — `AddTab.tab/pane`,
/// `SplitPane.new`, the ids inside `AddGroup.group`, new leaves of
/// `ApplyLayout`; the authority rewrites them. An op reaching
/// [`SessionModel::apply`] must carry the real, consecutive ids.
///
/// **TODO (slice 16, before `session.apply` ships): op vocabulary
/// versioning.** `MoveTab`, `BreakPaneToTab` and `MovePaneToTab` are variants an
/// older peer cannot decode. Before they travel: advertise a feature string in
/// `Hello.features` (for example `session.ops.rearrange.v1`) that a client
/// checks before sending them, and make a follower that cannot decode a
/// [`SessionDelta`] request a snapshot ([`Replica::resync`](super::Replica::resync))
/// instead of dropping the stream. Tracked in
/// `openspec/changes/add-native-client/tasks.md`.
///
/// Not modelled here, deliberately — see [`migration`](super::migration): the
/// files drawer and the pin strip runtimes, plugin app tabs, per-leaf spawn
/// intent beyond [`PaneSlot::startup_input`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SessionOp {
    /// A tab in `group` holding one fresh pane, made the group's active tab.
    /// `title` defaults to the next ordinal ("3"). A slot with `tool` set makes
    /// a tool tab (lazygit, editor). (new-tab.)
    AddTab {
        group: GroupId,
        tab: TabId,
        pane: PaneId,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        slot: PaneSlot,
    },
    /// Remove a tab. The group's last tab is refused (`OpError::LastTab`);
    /// close the group instead. (close-tab; an exited background shell.)
    CloseTab {
        tab: TabId,
        #[serde(default)]
        policy: ClosePolicy,
    },
    /// Remove a pane, ending its process. The tab's last pane is refused
    /// (`OpError::LastPane`). (close-pane.)
    ClosePane {
        pane: PaneId,
    },
    /// Remove a pane from its tab **without** ending its process: it is handed
    /// to someone else (the pin strip). Same refusals as `ClosePane`.
    /// (promote-to-pin.)
    DetachPane {
        pane: PaneId,
    },
    /// Move a non-sole tab pane and its slot into the shared pin strip.
    PromotePaneToPin {
        pane: PaneId,
    },
    /// Remove a pin and release its process exactly once.
    UnpinPane {
        pane: PaneId,
    },
    /// Move a pin into `tab` beside its current tree without ending its
    /// process. The caller names the visible destination tab explicitly.
    PromotePinToCenter {
        pane: PaneId,
        tab: TabId,
    },
    /// Toggle shared pin-strip visibility.
    TogglePinStrip,
    /// Grow or shrink the shared strip by one step, clamped to supported bounds.
    GrowPinStrip,
    ShrinkPinStrip,
    /// Split `pane` along `dir`, adding `new` (backed by `slot`) beside it and
    /// focusing it. (new-pane, split-down, split-right.)
    SplitPane {
        pane: PaneId,
        dir: Dir,
        new: PaneId,
        #[serde(default)]
        slot: PaneSlot,
    },
    /// Set the focused pane of the tab holding `pane`, which must be a pane the
    /// sender can *see* (a click in its content). Moves nothing else.
    /// Keyboard focus uses [`SessionOp::ActivateStackMember`].
    FocusPane {
        pane: PaneId,
    },
    /// Focus `pane` and, if it is a stack member, expand it. What keyboard
    /// directional focus sends (the host's `pane_zoom::activate_stack_member`),
    /// and a click on a collapsed title bar. Without the expansion, restoring
    /// a tiled layout would show a different pane from the one receiving input.
    ActivateStackMember {
        pane: PaneId,
    },
    /// Grow `pane` one step toward `dir`. `drag` marks one of a stream of
    /// steps from a mouse border drag: the host persists once, on release, so
    /// the layout write is debounced rather than per step. (resize-*.)
    ResizePane {
        pane: PaneId,
        dir: Move,
        #[serde(default)]
        drag: bool,
    },
    /// Exchange the positions of two panes of one tab (two members of one
    /// stack trade places within it). Focus does not move: a keyboard swap's
    /// `a` is already the focused pane, and a mouse drag-swap leaves focus
    /// where it was. (swap-pane-*, drag-to-swap.)
    SwapPanes {
        a: PaneId,
        b: PaneId,
    },
    /// Re-anchor `dragged` as a new split on `side` of `target` (the drag-to-edge
    /// rearrange).
    AnchorPane {
        dragged: PaneId,
        target: PaneId,
        side: Side,
    },
    /// Reorder `tab` within its group so it sits immediately before tab
    /// `before`, or last when `before` is `None` (the host's `move_active_tab` /
    /// `move_tab_to`; move-tab-left, move-tab-right, drag-to-reorder on the
    /// tab strip). Addressing is **relative, by id**, so an op that raced with
    /// another client's reorder still means "put it before *that* tab" and a
    /// retry cannot undo a later reorder by someone else. A `before` that is
    /// unknown, is `tab` itself, or is in another group is refused (an unknown
    /// one with `UnknownTab`, the others with `NoEffect::NotRearrangeable`),
    /// as [`SessionOp::ReorderGroups`] refuses a stale order. A move that
    /// leaves the order as it is changes nothing. Which tab is *active* does
    /// not change (the active tab keeps its identity wherever it lands), so a
    /// keyboard move, which always moves the active tab, keeps it active.
    /// Digit-only titles are renumbered to their position. The client resolves
    /// "left/right of the active tab" to `before`, so the wire never carries
    /// "the active tab".
    MoveTab {
        tab: TabId,
        #[serde(default)]
        before: Option<TabId>,
    },
    /// Move `pane` out of its tab into a **new** tab `tab` placed right after
    /// it, holding only that pane, and make the new tab the group's active tab
    /// (the host's `break_pane_to_tab`; break-pane-to-tab). The pane keeps its
    /// id and its session, so its process is untouched. A tab's only pane is
    /// refused (`OpError::LastPane`). `tab` is a new id (a placeholder from a
    /// client).
    BreakPaneToTab {
        pane: PaneId,
        tab: TabId,
    },
    /// Move `pane` into the existing tab `tab` of the same group, beside that
    /// tab's focused pane, focus it there and make `tab` the group's active
    /// tab (the host's `move_pane_to_adjacent_tab`; move-pane-to-prev-tab,
    /// move-pane-to-next-tab). The client resolves "adjacent, no wrap" to the
    /// target tab id. The pane keeps its id and its session. Refused: a tab's
    /// only pane (`LastPane`), a target tab already at `MAX_PANES_PER_TAB`
    /// (`PaneLimit`), the pane's own tab or a tab of another group
    /// (`NoEffect::NotRearrangeable`).
    MovePaneToTab {
        pane: PaneId,
        tab: TabId,
    },
    /// Make `tab` of `group` the active tab of the active group... and the
    /// active group. Only a *following* client sends this; see
    /// [`ClientView`](super::ClientView). (next-tab, prev-tab, tab click.)
    SelectTab {
        group: GroupId,
        tab: TabId,
    },
    /// Make `group` the active group; it restores its own active tab.
    /// (next/prev-worktree, attention-next, summon-worktree-N, every project
    /// switch once the client resolved the target group.)
    ActivateGroup {
        group: GroupId,
    },
    /// Append a whole group, activating it when `activate` is set. A background
    /// worktree creation and a warm adoption of persisted groups append
    /// *without* activating (the host stays where it was); a new terminal
    /// activates. (new-terminal; adopting a worktree.) Build an adoption with
    /// [`SessionModel::adopt_group_op`].
    AddGroup {
        group: Group,
        #[serde(default = "yes")]
        activate: bool,
    },
    /// Remove a group and every pane in it. `mode` is `Kill` to close it and
    /// `Detach` to park it (the panes keep running). Removing the last group
    /// leaves an empty session.
    CloseGroup {
        group: GroupId,
        #[serde(default)]
        mode: ReleaseMode,
    },
    /// Retitle a tab.
    RenameTab {
        tab: TabId,
        title: String,
    },
    /// Name a pane (`None` clears the name).
    RenamePane {
        pane: PaneId,
        #[serde(default)]
        title: Option<String>,
    },
    /// Rename a group and optionally repoint it at a new directory (a worktree
    /// rename; a creation placeholder settling onto its real name and path).
    RenameGroup {
        group: GroupId,
        name: String,
        #[serde(default)]
        path: Option<String>,
    },
    /// Put the groups in `order` (a permutation of all group ids). The active
    /// group stays the same group. (sidebar reorder.)
    ReorderGroups {
        order: Vec<GroupId>,
    },
    /// Mark or unmark a group as a creation placeholder; clearing it lets its
    /// panes materialize.
    SetGroupCreating {
        group: GroupId,
        creating: bool,
    },
    /// Show or hide a worktree's file drawer. `occupant: None` preserves the
    /// last occupant, which makes close/reopen reuse the selected manager.
    SetDrawer {
        group: GroupId,
        open: bool,
        #[serde(default)]
        occupant: Option<String>,
    },
    /// Record the daemon PTY backing the selected worktree drawer occupant.
    /// Authority only. The occupant is an optimistic-concurrency guard so a
    /// delayed launch cannot attach its PTY after the selection changed. The
    /// same session id remains in the shared model while hidden and can be
    /// attached by more than one frontend.
    SetDrawerSession {
        group: GroupId,
        /// Worktree path observed before an asynchronous launch. When present,
        /// a completion from a superseded path is rejected.
        #[serde(default)]
        expected_worktree: Option<String>,
        #[serde(default)]
        occupant: Option<String>,
        /// Selection generation observed when the asynchronous launch began.
        #[serde(default)]
        selection_generation: u64,
        /// PTY lifecycle generation observed when the launch or exit began.
        #[serde(default)]
        session_generation: u64,
        /// Session currently attached when this update was requested. A
        /// clear or replacement must not overwrite a newer launch result.
        #[serde(default)]
        expected_session: Option<SessionId>,
        #[serde(default)]
        session: Option<SessionId>,
    },
    /// Record the daemon session attached to a pane (the result of a spawn).
    /// Authority only. Refused when the pane already has a different session
    /// ([`SessionOp::RespawnPane`] first) or another pane holds this one.
    /// Consumes the pane's one-shot `startup_input`.
    SetPaneSession {
        pane: PaneId,
        session: SessionId,
    },
    /// Throw away a pane's session (its process died) and materialize a fresh
    /// one in the same leaf — the host's `replace_single_dead_center_pane`, but
    /// the pane id is kept. The old session is released (`Kill`). A pane with
    /// no session has nothing to throw away: not a change.
    RespawnPane {
        pane: PaneId,
    },
    /// Replace a tab's whole tree with `tree` backed by `panes`, focused on
    /// `focused`. A pane id already in the tab is kept, **with its session**
    /// (the given slot's other fields replace the old ones; a different
    /// `session` is refused); other old panes are released (`Kill`); new ids
    /// spawn. The host's apply-layout spawns a fresh shell per leaf and kills
    /// every old pane, so a client implementing it sends all-new ids.
    /// (apply-layout, import-layout.)
    ApplyLayout {
        tab: TabId,
        tree: CenterTree,
        #[serde(with = "super::slot_map")]
        panes: BTreeMap<PaneId, PaneSlot>,
        focused: PaneId,
    },
}

impl SessionOp {
    /// Whether the op names a daemon session anywhere. Only the authority
    /// attaches sessions, so [`ClientIds::resolve`] refuses these from a
    /// client.
    pub fn names_session(&self) -> bool {
        let slot = |s: &PaneSlot| s.session.is_some();
        match self {
            SessionOp::SetPaneSession { .. } | SessionOp::SetDrawerSession { .. } => true,
            SessionOp::AddTab { slot: s, .. } | SessionOp::SplitPane { slot: s, .. } => slot(s),
            SessionOp::AddGroup { group, .. } => {
                group.drawer.session.is_some()
                    || group.tabs.iter().any(|t| t.panes.values().any(&slot))
            }
            SessionOp::ApplyLayout { panes, .. } => panes.values().any(slot),
            _ => false,
        }
    }

    /// The op's name, for logs and statistics.
    pub fn name(&self) -> &'static str {
        match self {
            SessionOp::AddTab { .. } => "add_tab",
            SessionOp::CloseTab { .. } => "close_tab",
            SessionOp::ClosePane { .. } => "close_pane",
            SessionOp::DetachPane { .. } => "detach_pane",
            SessionOp::PromotePaneToPin { .. } => "promote_pane_to_pin",
            SessionOp::UnpinPane { .. } => "unpin_pane",
            SessionOp::PromotePinToCenter { .. } => "promote_pin_to_center",
            SessionOp::TogglePinStrip => "toggle_pin_strip",
            SessionOp::GrowPinStrip => "grow_pin_strip",
            SessionOp::ShrinkPinStrip => "shrink_pin_strip",
            SessionOp::SplitPane { .. } => "split_pane",
            SessionOp::FocusPane { .. } => "focus_pane",
            SessionOp::ActivateStackMember { .. } => "activate_stack_member",
            SessionOp::ResizePane { .. } => "resize_pane",
            SessionOp::SwapPanes { .. } => "swap_panes",
            SessionOp::AnchorPane { .. } => "anchor_pane",
            SessionOp::MoveTab { .. } => "move_tab",
            SessionOp::BreakPaneToTab { .. } => "break_pane_to_tab",
            SessionOp::MovePaneToTab { .. } => "move_pane_to_tab",
            SessionOp::SelectTab { .. } => "select_tab",
            SessionOp::ActivateGroup { .. } => "activate_group",
            SessionOp::AddGroup { .. } => "add_group",
            SessionOp::CloseGroup { .. } => "close_group",
            SessionOp::RenameTab { .. } => "rename_tab",
            SessionOp::RenamePane { .. } => "rename_pane",
            SessionOp::RenameGroup { .. } => "rename_group",
            SessionOp::ReorderGroups { .. } => "reorder_groups",
            SessionOp::SetGroupCreating { .. } => "set_group_creating",
            SessionOp::SetDrawer { .. } => "set_drawer",
            SessionOp::SetDrawerSession { .. } => "set_drawer_session",
            SessionOp::SetPaneSession { .. } => "set_pane_session",
            SessionOp::RespawnPane { .. } => "respawn_pane",
            SessionOp::ApplyLayout { .. } => "apply_layout",
        }
    }

    /// Rewrite every id the op carries through `f`, which is told what the id
    /// is. The one place that knows where ids live, shared by authority-side
    /// resolution and a client's alias rewrite.
    pub(crate) fn map_ids(&mut self, f: &mut dyn FnMut(IdKind, IdRole, u32) -> u32) {
        use IdKind::{Group as G, Pane as P, Tab as T};
        use IdRole::{Existing as E, New as N, NewOrExisting as NE};
        match self {
            SessionOp::AddTab {
                group, tab, pane, ..
            } => {
                *group = f(G, E, *group);
                *tab = f(T, N, *tab);
                *pane = f(P, N, *pane);
            }
            SessionOp::CloseTab { tab, .. } | SessionOp::RenameTab { tab, .. } => {
                *tab = f(T, E, *tab);
            }
            SessionOp::MoveTab { tab, before } => {
                *tab = f(T, E, *tab);
                if let Some(b) = before {
                    *b = f(T, E, *b);
                }
            }
            SessionOp::BreakPaneToTab { pane, tab } => {
                *pane = f(P, E, *pane);
                *tab = f(T, N, *tab);
            }
            SessionOp::MovePaneToTab { pane, tab } => {
                *pane = f(P, E, *pane);
                *tab = f(T, E, *tab);
            }
            SessionOp::ClosePane { pane }
            | SessionOp::DetachPane { pane }
            | SessionOp::PromotePaneToPin { pane }
            | SessionOp::UnpinPane { pane }
            | SessionOp::FocusPane { pane }
            | SessionOp::ActivateStackMember { pane }
            | SessionOp::ResizePane { pane, .. }
            | SessionOp::RenamePane { pane, .. }
            | SessionOp::SetPaneSession { pane, .. }
            | SessionOp::RespawnPane { pane } => *pane = f(P, E, *pane),
            SessionOp::PromotePinToCenter { pane, tab } => {
                *pane = f(P, E, *pane);
                *tab = f(T, E, *tab);
            }
            SessionOp::TogglePinStrip | SessionOp::GrowPinStrip | SessionOp::ShrinkPinStrip => {}
            SessionOp::SplitPane { pane, new, .. } => {
                *pane = f(P, E, *pane);
                *new = f(P, N, *new);
            }
            SessionOp::SwapPanes { a, b } => {
                *a = f(P, E, *a);
                *b = f(P, E, *b);
            }
            SessionOp::AnchorPane {
                dragged, target, ..
            } => {
                *dragged = f(P, E, *dragged);
                *target = f(P, E, *target);
            }
            SessionOp::SelectTab { group, tab } => {
                *group = f(G, E, *group);
                *tab = f(T, E, *tab);
            }
            SessionOp::ActivateGroup { group }
            | SessionOp::CloseGroup { group, .. }
            | SessionOp::RenameGroup { group, .. }
            | SessionOp::SetGroupCreating { group, .. }
            | SessionOp::SetDrawer { group, .. }
            | SessionOp::SetDrawerSession { group, .. } => *group = f(G, E, *group),
            SessionOp::AddGroup { group, .. } => {
                group.id = f(G, N, group.id);
                for t in &mut group.tabs {
                    t.id = f(T, N, t.id);
                    t.tree.remap(&mut |p| f(P, N, p));
                    t.panes = std::mem::take(&mut t.panes)
                        .into_iter()
                        .map(|(p, s)| (f(P, N, p), s))
                        .collect();
                    t.focused = f(P, N, t.focused);
                }
            }
            SessionOp::ReorderGroups { order } => {
                for g in order {
                    *g = f(G, E, *g);
                }
            }
            SessionOp::ApplyLayout {
                tab,
                tree,
                panes,
                focused,
            } => {
                *tab = f(T, E, *tab);
                tree.remap(&mut |p| f(P, NE, p));
                *panes = std::mem::take(panes)
                    .into_iter()
                    .map(|(p, s)| (f(P, NE, p), s))
                    .collect();
                *focused = f(P, NE, *focused);
            }
        }
    }
}

/// The shared focus triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Focus {
    pub group: GroupId,
    pub tab: TabId,
    pub pane: PaneId,
}

/// A client's identity on the wire, assigned by the authority at connect.
pub type ClientId = u64;

/// Which client op a delta, ack or rejection is about: the client and its own
/// per-connection sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OpOrigin {
    pub client: ClientId,
    pub seq: u64,
}

/// What a client sends: an op, who sent it, and the revision of the confirmed
/// model it was written against. `base_rev` is advisory — every op is
/// addressed by id and valid at any revision; the authority may use it to
/// measure staleness. A hostile or stale op is refused by id, not by revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpRequest {
    pub origin: OpOrigin,
    pub base_rev: u64,
    pub op: SessionOp,
}

/// An op applied at a known revision: what the authority broadcasts so a
/// follower can replay it. `op` is the *resolved* op (real ids), so replay is
/// deterministic. `origin` and `ids` let the sending client retire its pending
/// op and learn what its placeholders became; every other client ignores them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDelta {
    /// The revision the op applies on top of.
    pub base_rev: u64,
    /// The revision after it (`base_rev + 1`).
    pub rev: u64,
    pub op: SessionOp,
    /// The client op this delta is the result of, if it came from a client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<OpOrigin>,
    /// Placeholders the authority numbered while resolving the op.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<IdBinding>,
}

/// The authority's answer to an op that was valid but changed nothing, so
/// there is no delta to carry it: the client retires the pending op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub origin: OpOrigin,
    /// The authority's revision when it answered.
    pub rev: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<IdBinding>,
}

/// The authority's answer to an op it refused. The model did not change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejected {
    pub origin: OpOrigin,
    pub error: OpError,
}

/// How the authority answers an accepted request.
///
/// `Delta` is by far the common case and is moved once, so it is not boxed.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Reply {
    /// The op changed the model: broadcast this to every client.
    Delta(SessionDelta),
    /// The op changed nothing: tell only the sender.
    Ack(Ack),
}

/// An accepted request: what the authority must do, and what it must send.
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    pub effects: Effects,
    pub reply: Reply,
}

/// Why a follower could not take a delta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaError {
    /// The delta does not extend the follower's revision (a gap, a replay, a
    /// follower that diverged, or a delta whose own revisions disagree). Fetch
    /// a fresh snapshot.
    NeedsSnapshot { have: u64, base_rev: u64 },
    /// The revisions matched but the op did not reproduce the authority's
    /// result locally, so the follower has diverged. Fetch a fresh snapshot.
    Diverged(OpError),
}

impl fmt::Display for DeltaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeltaError::NeedsSnapshot { have, base_rev } => {
                write!(
                    f,
                    "delta based on rev {base_rev}, model is at {have}: needs snapshot"
                )
            }
            DeltaError::Diverged(e) => write!(f, "delta did not apply ({e}): needs snapshot"),
        }
    }
}

impl std::error::Error for DeltaError {}

impl SessionModel {
    /// Apply `op` as the authority (an op it built itself, with real ids) and
    /// record it as a delta, which is `Some` exactly when the revision moved.
    pub fn apply_with_delta(
        &mut self,
        op: &SessionOp,
    ) -> Result<(Effects, Option<SessionDelta>), OpError> {
        let base_rev = self.rev;
        let effects = self.apply(op)?;
        let delta = (self.rev != base_rev).then(|| SessionDelta {
            base_rev,
            rev: self.rev,
            op: op.clone(),
            origin: None,
            ids: Vec::new(),
        });
        Ok((effects, delta))
    }

    /// Apply a client's request as the authority: resolve its placeholders
    /// against this client's `ids`, apply the resolved op, and say what to
    /// send back. Nothing changes — not the model, not `ids` — on a rejection.
    pub fn apply_request(
        &mut self,
        ids: &mut ClientIds,
        req: &OpRequest,
    ) -> Result<Applied, Rejected> {
        let reject = |error| Rejected {
            origin: req.origin,
            error,
        };
        let (op, bindings): (SessionOp, Vec<IdBinding>) =
            ids.resolve(self, &req.op).map_err(reject)?;
        let base_rev = self.rev;
        let effects = self.apply(&op).map_err(reject)?;
        ids.bind(self, &bindings);
        let reply = if self.rev == base_rev {
            Reply::Ack(Ack {
                origin: req.origin,
                rev: self.rev,
                ids: bindings,
            })
        } else {
            Reply::Delta(SessionDelta {
                base_rev,
                rev: self.rev,
                op,
                origin: Some(req.origin),
                ids: bindings,
            })
        };
        Ok(Applied { effects, reply })
    }

    /// Apply an authoritative delta on a follower, in place. A delta that does
    /// not extend this model's revision exactly is
    /// [`DeltaError::NeedsSnapshot`]; one that extends it but does not
    /// reproduce the authority's revision is [`DeltaError::Diverged`]. On
    /// error the model is unchanged (the reducer is atomic, and an op that
    /// changed nothing changed nothing).
    ///
    /// Returns only [`ViewEffect`]s: a follower never spawns, kills or
    /// persists.
    pub fn apply_delta(&mut self, delta: &SessionDelta) -> Result<Vec<ViewEffect>, DeltaError> {
        let needs_snapshot = DeltaError::NeedsSnapshot {
            have: self.rev,
            base_rev: delta.base_rev,
        };
        if delta.base_rev != self.rev || delta.base_rev.checked_add(1) != Some(delta.rev) {
            return Err(needs_snapshot);
        }
        let effects = self.apply(&delta.op).map_err(DeltaError::Diverged)?;
        if self.rev != delta.rev {
            return Err(needs_snapshot);
        }
        Ok(effects.view)
    }
}
