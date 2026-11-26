//! The shared session model and its reducer.
//!
//! One serde type is, at once, the in-loop mutation, the wire payload and the
//! delta body: [`SessionOp`]. [`SessionModel::apply`] is the only way the model
//! changes. It is a pure function of `(model, op)` — no I/O, no clock, no
//! randomness — so the daemon, a TUI and a GUI that apply the same ops in the
//! same order hold the same model.
//!
//! The reducer is written to a stricter bar than "the interactive paths work":
//! the TUI is to be migrated onto it with **no behaviour change**, and the very
//! same ops are the wire format for remote clients, so hostile, stale and
//! malformed input must be safe. [`migration`] records, per host code path,
//! what the reducer reproduces, the persist cadence of every op, the spec for
//! the host-vs-reducer differential test, and what is deliberately left for
//! later cuts.
//!
//! # The model
//!
//! ```text
//! SessionModel { rev, groups[], pins[], pin_strip_visible, pin_strip_ratio,
//!                active_group, workspace_active{}, next_* }
//!   Group { id, name, kind, path, workspace, creating, tabs[], active_tab, drawer }
//!     Tab { id, title, tree: CenterTree, focused, panes{} }
//!       PaneSlot { session, sandbox, tool, provider, startup_input, title }   one per tree leaf or pin
//! ```
//!
//! This is the host's `Session` / `WorktreeGroup` / `Tab` with these changes:
//!
//! * **Ids are stable, not positional.** Groups, tabs and panes are addressed
//!   by [`GroupId`], [`TabId`] and [`PaneId`], unique across the whole model
//!   and never reused: a high-water counter per kind means an op that names a
//!   closed pane is rejected rather than landing on a new one. Only the
//!   *active* pointers stay indexes, as in the host.
//! * **The authority mints ids** ([`ClientIds`]). A client never picks a real id; it
//!   sends placeholders at or above [`LOCAL_ID_BASE`] and the authority
//!   substitutes the next real ones. The ids an op introduces must be exactly
//!   the consecutive run starting at the counter, so no op can skip ahead and
//!   exhaust the id space and two clients can never end up with the same pane.
//! * **Runtime state stays out.** Emulator state, per-client focus zone,
//!   overlays, the loop's `(group, tab)`-keyed UI maps — and **zoom**
//!   ([`Grow`](crate::center::Grow)), which is a per-client view ([`ClientView`]):
//!   a phone may show one pane fullscreen while the desktop stays tiled.
//! * **Persistence captures stay out.** The cwd, last command and scrollback
//!   tail of a pane are captured at persist time, are bulky, and nobody but
//!   the authority needs them. They live in an authority-side [`Captures`]
//!   table keyed by [`PaneId`], never in a snapshot or a delta.
//!
//! # Invariants
//!
//! [`SessionModel::validate`] checks all of them; the reducer maintains them
//! on every successful op and leaves the model untouched on every error.
//!
//! 1. Group, tab and pane ids are each unique across the model, below
//!    [`LOCAL_ID_BASE`] (the placeholder range, which also contains the
//!    `u32::MAX` sentinel), and below the model's `next_*` counter.
//! 2. Group names are unique and non-empty; tab titles are non-empty; no text
//!    is longer than [`MAX_TEXT_LEN`].
//! 3. A group has at least one and at most [`MAX_TABS_PER_GROUP`] tabs;
//!    `active_tab < tabs.len()`. There are at most [`MAX_GROUPS`] groups and
//!    `active_group < groups.len()` (or `0` when there are none).
//! 4. A tab's tree is well formed (no duplicate leaf, no empty or one-child
//!    split, no empty stack, `active` in range, finite weights up to
//!    [`MAX_WEIGHT`], nesting at most [`MAX_TREE_DEPTH`]), its leaves are
//!    exactly the keys of `panes`, and there are at most
//!    [`MAX_PANES_PER_TAB`] of them.
//! 5. `focused` is a leaf of the tab. (It may be a *collapsed* stack member:
//!    the host's close-pane can leave focus there, so the model accepts it.)
//! 6. A daemon session is attached to at most one tab pane or pin.
//! 7. `workspace_active` names only groups that exist in that workspace.
//!
//! # How a frontend uses it
//!
//! The authority (the daemon, or the in-process loop until the daemon owns the
//! model) calls [`SessionModel::apply_request`] for a client's
//! [`OpRequest`] (or [`SessionModel::apply_with_delta`] for its own op),
//! performs the returned [`AuthorityEffect`]s and broadcasts the
//! [`SessionDelta`]. A client keeps a [`Replica`]: the confirmed model, the ops
//! still in flight, and a prediction rebuilt from the two on every message, so
//! rolling back a rejected op is just a rebuild.
//!
//! Effects are split by who may act on them. [`SessionModel::apply`] returns
//! [`Effects`] with both kinds; [`SessionModel::apply_delta`] and the
//! [`Replica`] hand a follower only [`ViewEffect`]s. Spawning, killing and
//! persisting are the authority's alone — a follower acting on a prediction
//! would kill a process for an op the authority may yet reject, or spawn under
//! an id that is about to be remapped.
//!
//! What *this* client is looking at lives in a [`ClientView`], never in the
//! shared model. Only a **following** view (the TUI) moves the shared active
//! pointers; an independent view navigates locally and sends ops only for
//! structural changes.
//!
//! The revision bumps exactly when an op changed the model, which is exactly
//! when [`SessionModel::apply`] returns a non-empty [`Effects`].

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::center::{CenterTree, PaneId};

mod apply;
mod capture;
mod drawer;
mod effects;
mod error;
mod ids;
mod materialize;
pub mod migration;
mod op;
mod persist;
mod repair;
mod replica;
mod view;

#[cfg(test)]
mod tests;

pub use capture::{Captures, PaneCapture};
pub use drawer::{
    DrawerAttachment, DrawerClientAttachments, DrawerLaunch, DrawerPlan, DrawerRelease,
    consume_drawer_release, drawer_plan,
};
pub use effects::{AuthorityEffect, Effects, PersistWhen, ReleaseMode, ViewEffect};
pub use error::{IdKind, NoEffect, OpError, TreeFault, Violation};
pub use ids::{ClientIds, IdBinding, LOCAL_ID_BASE, is_local_id};
pub use materialize::{MaterializeTarget, PREWARM_RADIUS};
pub use op::{
    Ack, Applied, ClientId, ClosePolicy, DeltaError, Focus, OpOrigin, OpRequest, Rejected, Reply,
    SessionDelta, SessionOp,
};
pub use persist::{PersistedTab, Restored};
pub use repair::{leftmost_visible, repair_tree};
pub use replica::{MAX_PENDING, Replica, ReplicaUpdate, Resync, Submitted};
pub use view::{
    ClientView, Navigate, cycle_grow, displayed_tree, reconcile, resolve_neighbor,
    resolve_smart_split, resolve_swap_neighbor, smart_split_dir,
};

/// Version of the serialized model. Bumped only for an incompatible change;
/// every field is `#[serde(default)]`, so additive changes do not need it.
/// 2: zoom, `cwd`, `program` and `scrollback` left the replicated model;
/// `CloseFocused`, `CycleTab`, `SetGrow` and `SetPaneSlot` left the ops.
pub const SCHEMA: u32 = 2;

/// The most panes one tab may hold; [`SessionOp::SplitPane`] past it is
/// rejected with [`OpError::PaneLimit`]. The host's `MAX_PANES_PER_TAB`.
pub const MAX_PANES_PER_TAB: usize = 16;

/// The most tabs one group may hold. Far above any real use; it exists so a
/// remote client cannot grow the model without bound.
pub const MAX_TABS_PER_GROUP: usize = 256;

/// The most groups a session may hold; see [`MAX_TABS_PER_GROUP`].
pub const MAX_GROUPS: usize = 1024;

/// The longest group name, tab title, path or workspace, in bytes.
pub const MAX_TEXT_LEN: usize = 1024;

/// The deepest a pane tree may nest. Checked before anything recurses over a
/// tree, so a hostile payload cannot overflow the stack. A 16-pane tab nests
/// at most 15 deep.
pub const MAX_TREE_DEPTH: usize = 32;

/// The largest branch weight accepted. Weights are summed as `f32`; this keeps
/// the sum finite for any number of branches the pane limit allows.
pub const MAX_WEIGHT: f32 = 1.0e9;

/// Stable identity of a worktree/terminal group. Never reused.
pub type GroupId = u32;
/// Stable identity of a tab, unique across the model. Never reused.
pub type TabId = u32;
/// A daemon pane-session id, as the pane daemon names it.
pub type SessionId = String;

/// What a group stands for, the host's `GroupKind`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupKind {
    /// The repo's main checkout.
    Home,
    /// A branch worktree.
    #[default]
    Branch,
    /// A terminal connection (no worktree path).
    Terminal,
}

impl GroupKind {
    /// The stable string the host persists (`tab_groups.kind`).
    pub fn as_str(self) -> &'static str {
        match self {
            GroupKind::Home => "home",
            GroupKind::Branch => "branch",
            GroupKind::Terminal => "terminal",
        }
    }

    /// Parse the persisted string; anything unknown is a branch worktree,
    /// exactly as the host does.
    pub fn parse(s: &str) -> GroupKind {
        match s {
            "home" => GroupKind::Home,
            "terminal" => GroupKind::Terminal,
            _ => GroupKind::Branch,
        }
    }
}

/// The last foreground command seen in a pane, so a resurrected pane can offer
/// to relaunch it. The host's `PaneCmd`. Authority-side: see [`PaneCapture`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneCmd {
    /// The foreground process's argv.
    pub argv: Vec<String>,
    /// Its working directory, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// A native-exec pane's live provider session, so a restart can reattach. The
/// host's `ProviderSession`. A pane on the pane daemon is *not* one of these
/// here: its session is [`PaneSlot::session`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSession {
    /// Provider name, for routing the reattach.
    pub provider: String,
    /// The sandbox id the session runs in.
    pub id: String,
    /// The provider-assigned session id.
    pub session: String,
}

/// The `provider` name the host persists for a pane on the pane daemon
/// (`snapshot::capture_pane_sessions` writes `provider_session()` of a
/// daemon-backed stream). The model maps it to [`PaneSlot::session`].
pub const DAEMON_PROVIDER: &str = "daemon";

/// Default height fraction for the shared pin strip.
pub const DEFAULT_PIN_STRIP_RATIO: f32 = 0.24;
/// Lowest supported pin strip height fraction.
pub const MIN_PIN_STRIP_RATIO: f32 = 0.08;
/// Highest supported pin strip height fraction.
pub const MAX_PIN_STRIP_RATIO: f32 = 0.55;

/// A pane transferred out of a tab into the shared pin strip. `pane` is its
/// stable identity and `slot` retains its process/provider identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedPane {
    pub pane: PaneId,
    #[serde(default)]
    pub slot: PaneSlot,
}

/// What backs one tree leaf.
///
/// A pane is **dormant** until the authority materializes it: spawn a PTY, or
/// reattach to `session` if one is known. *Whether* a pane should be
/// materialized is not stored here; it is a pure function of the model
/// ([`SessionModel::materialize_plan`]: the active tab, its neighbours, and the
/// neighbouring groups' remembered tabs). The "requested" state is the
/// authority's own in-flight table.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneSlot {
    /// The daemon session attached to this pane. Set only by the authority
    /// ([`SessionOp::SetPaneSession`]) or by a restore that knows it; unique
    /// across the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    /// The sandbox id the session runs in (the host's `ProviderSession::id`
    /// for a daemon pane: its cwd label), kept so a save writes back what the
    /// host read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// A configured `[[tools]]` name to run in the pane. The authority resolves
    /// the argv from its own config, so a client can ask for `lazygit` without
    /// knowing the command line. This is what makes a *tool tab*: a tab whose
    /// pane carries a `tool` ([`SessionOp::AddTab`] with a tooled slot).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// The native-exec (non-daemon) provider session, when the pane is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderSession>,
    /// Text typed into the shell once it is up, plus a newline — what the
    /// host's apply-layout does for a leaf with a command
    /// (`run.rs::apply_layout_to_active_tab`). One-shot: cleared when the
    /// spawn is reported ([`SessionOp::SetPaneSession`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_input: Option<String>,
    /// A name given to the pane by a layout or by the user. Not the emulator's
    /// OSC title, which is runtime and travels as pane metadata on the attach
    /// stream rather than in the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One tab: a pane tree, which leaf has focus, and what backs each leaf.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tab {
    /// Stable id.
    pub id: TabId,
    /// Chip title. Digit-only titles are renumbered to the tab's position when
    /// a sibling closes interactively, as the host does.
    pub title: String,
    /// The split tree; its leaves are the keys of `panes`.
    pub tree: CenterTree,
    /// The focused leaf, restored when the tab is re-selected.
    pub focused: PaneId,
    /// Slot of every leaf. On the wire a list of `{"pane": id, "slot": {…}}`
    /// entries rather than a JSON object: integer map keys do not survive
    /// serde's buffering of internally tagged enums, and arrays are the
    /// friendlier shape for non-Rust clients.
    #[serde(with = "slot_map")]
    pub panes: BTreeMap<PaneId, PaneSlot>,
}

impl Default for Tab {
    /// A valid one-pane tab (id `0`, pane `0`, empty title) — the shape a
    /// missing field deserializes to.
    fn default() -> Self {
        Tab::single(0, "", 0, PaneSlot::default())
    }
}

impl Tab {
    /// A tab with one pane, focused.
    pub fn single(id: TabId, title: impl Into<String>, pane: PaneId, slot: PaneSlot) -> Tab {
        Tab {
            id,
            title: title.into(),
            tree: CenterTree::Leaf(pane),
            focused: pane,
            panes: BTreeMap::from([(pane, slot)]),
        }
    }

    /// Whether `pane` is a leaf of this tab.
    pub fn has_pane(&self, pane: PaneId) -> bool {
        self.panes.contains_key(&pane)
    }

    /// The first pane in tree order (what the host focuses after a close).
    pub fn first_pane(&self) -> Option<PaneId> {
        self.tree.pane_ids().first().copied()
    }
}

/// One worktree (or terminal) in the session: what the sidebar lists and the
/// tabbar scopes to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Group {
    /// Stable id.
    pub id: GroupId,
    /// Display name, e.g. `app/feat`; unique across the model.
    pub name: String,
    /// What the group stands for.
    pub kind: GroupKind,
    /// Worktree directory on disk (empty for a terminal).
    pub path: String,
    /// The workspace (repo root) the group belongs to, so a client can resolve
    /// "switch project" to a group id itself. Empty when unknown.
    pub workspace: String,
    /// A creation placeholder: the worktree is still being built, so its
    /// directory may not exist yet. Nothing is materialized for it
    /// ([`SessionOp::SetGroupCreating`] clears the flag when the build ends).
    pub creating: bool,
    /// At least one tab.
    pub tabs: Vec<Tab>,
    /// Index of the active tab.
    pub active_tab: usize,
    /// Worktree-scoped file drawer. Its visibility is shared; each frontend
    /// keeps keyboard focus locally. The session id names one daemon PTY that
    /// multiple attached frontends may observe.
    pub drawer: DrawerSlot,
}

/// Shared worktree drawer state. Hiding keeps the live session so another
/// attachment and a later reopen can continue the same file-manager process.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DrawerSlot {
    /// Whether the drawer is shown in this shared worktree session.
    pub open: bool,
    /// The selected configured occupant (for example `files` or `tool:yazi`).
    pub occupant: Option<String>,
    /// Advances whenever the selected occupant changes. Async launch results
    /// carry this value so an old A selection cannot attach after A → B → A.
    pub selection_generation: u64,
    /// Advances whenever the attached PTY changes. Async launch and exit
    /// results carry this value so an old result cannot match after attach,
    /// clear, and an empty slot again.
    pub session_generation: u64,
    /// The daemon-owned PTY session shared by drawer attachments.
    pub session: Option<SessionId>,
}

impl Default for Group {
    /// A valid one-tab group (all ids `0`).
    fn default() -> Self {
        Group {
            id: 0,
            name: String::new(),
            kind: GroupKind::default(),
            path: String::new(),
            workspace: String::new(),
            creating: false,
            tabs: vec![Tab::default()],
            active_tab: 0,
            drawer: DrawerSlot::default(),
        }
    }
}

impl Group {
    /// A group holding `first` as its only tab.
    pub fn new(
        id: GroupId,
        name: impl Into<String>,
        kind: GroupKind,
        path: impl Into<String>,
        first: Tab,
    ) -> Group {
        Group {
            id,
            name: name.into(),
            kind,
            path: path.into(),
            workspace: String::new(),
            creating: false,
            tabs: vec![first],
            active_tab: 0,
            drawer: DrawerSlot::default(),
        }
    }

    /// A path-less terminal group with one `main` tab — the shape the
    /// new-terminal wizard builds (the host's `WorktreeGroup::terminal`).
    pub fn terminal(
        id: GroupId,
        name: impl Into<String>,
        tab: TabId,
        pane: PaneId,
        slot: PaneSlot,
    ) -> Group {
        Group::new(
            id,
            name,
            GroupKind::Terminal,
            "",
            Tab::single(tab, "main", pane, slot),
        )
    }

    /// The active tab (`None` only for an invalid group).
    pub fn active(&self) -> Option<&Tab> {
        self.tabs.get(self.active_tab)
    }
}

/// The whole shared session. See the [module docs](self).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionModel {
    /// Serialization version ([`SCHEMA`]).
    pub schema: u32,
    /// Revision: bumped by every op that changed the model.
    pub rev: u64,
    /// Every group, in display order.
    pub groups: Vec<Group>,
    /// Index of the active group.
    pub active_group: usize,
    /// The group last active in each workspace (the host keeps one `Session`
    /// per workspace, each with its own persisted active group): switching
    /// back to a workspace lands where you left it. Maintained by the reducer
    /// after every op; never set directly.
    pub workspace_active: BTreeMap<String, GroupId>,
    /// High-water counters: every id ever used is below its counter, so ids
    /// are never reused after a close. Only ever raised.
    pub next_group: GroupId,
    /// See `next_group`.
    pub next_tab: TabId,
    /// See `next_group`.
    pub next_pane: PaneId,
    /// Panes owned by the persistent pin strip, in strip order.
    #[serde(default)]
    pub pins: Vec<PinnedPane>,
    /// Whether the pin strip is shown by connected clients.
    #[serde(default = "default_pin_strip_visible")]
    pub pin_strip_visible: bool,
    /// Pin strip height as a fraction of the client content area.
    #[serde(default = "default_pin_strip_ratio")]
    pub pin_strip_ratio: f32,
}

const fn default_pin_strip_visible() -> bool {
    true
}
const fn default_pin_strip_ratio() -> f32 {
    DEFAULT_PIN_STRIP_RATIO
}

impl Default for SessionModel {
    fn default() -> Self {
        SessionModel {
            schema: SCHEMA,
            rev: 0,
            groups: Vec::new(),
            active_group: 0,
            workspace_active: BTreeMap::new(),
            next_group: 0,
            next_tab: 0,
            next_pane: 0,
            pins: Vec::new(),
            pin_strip_visible: true,
            pin_strip_ratio: DEFAULT_PIN_STRIP_RATIO,
        }
    }
}

impl SessionModel {
    /// An empty model at revision 0.
    pub fn new() -> SessionModel {
        SessionModel::default()
    }

    /// The group id the authority will mint next. Only the authority (or a
    /// test acting as one) builds ops from this: a client sends placeholders
    /// ([`Replica::mint_group`]).
    pub fn next_group_id(&self) -> GroupId {
        self.next_group
    }

    /// The tab id the authority will mint next; see [`SessionModel::next_group_id`].
    pub fn next_tab_id(&self) -> TabId {
        self.next_tab
    }

    /// The pane id the authority will mint next; see [`SessionModel::next_group_id`].
    pub fn next_pane_id(&self) -> PaneId {
        self.next_pane
    }

    /// The active group.
    pub fn active(&self) -> Option<&Group> {
        self.groups.get(self.active_group)
    }

    /// The active tab of the active group.
    pub fn active_tab(&self) -> Option<&Tab> {
        self.active().and_then(Group::active)
    }

    /// The shared focus: active group, its active tab, that tab's focused pane.
    pub fn focus(&self) -> Option<Focus> {
        let group = self.active()?;
        let tab = group.active()?;
        Some(Focus {
            group: group.id,
            tab: tab.id,
            pane: tab.focused,
        })
    }

    /// A group by id.
    pub fn group(&self, id: GroupId) -> Option<&Group> {
        self.groups.iter().find(|g| g.id == id)
    }

    /// A tab by id, with its group.
    pub fn tab(&self, id: TabId) -> Option<(&Group, &Tab)> {
        self.groups
            .iter()
            .find_map(|g| g.tabs.iter().find(|t| t.id == id).map(|t| (g, t)))
    }

    /// The group and tab holding `pane`.
    pub fn pane(&self, pane: PaneId) -> Option<(&Group, &Tab)> {
        self.groups
            .iter()
            .find_map(|g| g.tabs.iter().find(|t| t.has_pane(pane)).map(|t| (g, t)))
    }

    /// The group a workspace was last on, falling back to its first group:
    /// what "switch to workspace `w`" resolves to.
    pub fn group_for_workspace(&self, workspace: &str) -> Option<&Group> {
        self.workspace_active
            .get(workspace)
            .and_then(|id| self.group(*id))
            .filter(|g| g.workspace == workspace)
            .or_else(|| self.groups.iter().find(|g| g.workspace == workspace))
    }

    /// Positions `(group index, tab index)` of the tab holding `pane`.
    pub(crate) fn find_pane(&self, pane: PaneId) -> Option<(usize, usize)> {
        self.groups.iter().enumerate().find_map(|(gi, g)| {
            g.tabs
                .iter()
                .position(|t| t.has_pane(pane))
                .map(|ti| (gi, ti))
        })
    }

    /// Whether a pane id is still owned by the session, either in a tab or in
    /// the pin strip. A promoted pane keeps its identity until it is unpinned.
    pub fn owns_pane(&self, pane: PaneId) -> bool {
        self.find_pane(pane).is_some() || self.pins.iter().any(|pin| pin.pane == pane)
    }

    /// Positions of the tab `id`.
    pub(crate) fn find_tab(&self, id: TabId) -> Option<(usize, usize)> {
        self.groups
            .iter()
            .enumerate()
            .find_map(|(gi, g)| g.tabs.iter().position(|t| t.id == id).map(|ti| (gi, ti)))
    }

    /// Position of the group `id`.
    pub(crate) fn find_group(&self, id: GroupId) -> Option<usize> {
        self.groups.iter().position(|g| g.id == id)
    }

    /// Every pane or drawer session in model order.
    pub(crate) fn sessions(&self) -> impl Iterator<Item = &SessionId> {
        self.groups
            .iter()
            .flat_map(|g| {
                g.drawer.session.iter().chain(
                    g.tabs
                        .iter()
                        .flat_map(|t| t.panes.values())
                        .filter_map(|s| s.session.as_ref()),
                )
            })
            .chain(self.pins.iter().filter_map(|pin| pin.slot.session.as_ref()))
    }

    /// Check every invariant listed in the [module docs](self); the full list
    /// of violations, or `Ok`. Used by tests and by an authority loading a
    /// snapshot it did not produce. Placeholder ids are violations: this is
    /// the check for an *authoritative* model.
    pub fn validate(&self) -> Result<(), Vec<Violation>> {
        self.validate_with(false)
    }

    /// [`SessionModel::validate`] for a client's *prediction*, which may hold
    /// placeholder ids (a pane it has asked for and the authority has not yet
    /// numbered).
    pub fn validate_predicted(&self) -> Result<(), Vec<Violation>> {
        self.validate_with(true)
    }

    fn validate_with(&self, allow_local: bool) -> Result<(), Vec<Violation>> {
        let mut out = Vec::new();
        if self.schema > SCHEMA {
            out.push(Violation::UnsupportedSchema(self.schema));
        }
        let in_range = if self.groups.is_empty() {
            self.active_group == 0
        } else {
            self.active_group < self.groups.len()
        };
        if !in_range {
            out.push(Violation::ActiveGroupOutOfRange {
                active: self.active_group,
                len: self.groups.len(),
            });
        }
        if self.groups.len() > MAX_GROUPS {
            out.push(Violation::TooManyGroups(self.groups.len()));
        }
        let mut seen = Seen {
            allow_local,
            ..Seen::default()
        };
        for g in &self.groups {
            g.collect_violations(&mut seen, &mut out);
        }
        for pin in &self.pins {
            check_id(
                IdKind::Pane,
                pin.pane,
                allow_local,
                &mut seen.panes,
                &mut out,
            );
            if let Some(session) = &pin.slot.session
                && !seen.sessions.insert(session.clone())
            {
                out.push(Violation::DuplicateSession(session.clone()));
            }
        }
        if !self.pin_strip_ratio.is_finite()
            || !(MIN_PIN_STRIP_RATIO..=MAX_PIN_STRIP_RATIO).contains(&self.pin_strip_ratio)
        {
            out.push(Violation::BadPinStripRatio);
        }
        let used = |ids: &BTreeSet<u32>| ids.iter().rfind(|i| !is_local_id(**i)).copied();
        for (kind, next, max) in [
            (IdKind::Group, self.next_group, used(&seen.groups)),
            (IdKind::Tab, self.next_tab, used(&seen.tabs)),
            (IdKind::Pane, self.next_pane, used(&seen.panes)),
        ] {
            if next > LOCAL_ID_BASE {
                out.push(Violation::CounterOverflow { kind, next });
            }
            if let Some(max) = max
                && next <= max
            {
                out.push(Violation::CounterBehind {
                    kind,
                    next,
                    used: max,
                });
            }
        }
        for (workspace, id) in &self.workspace_active {
            if !self.group(*id).is_some_and(|g| g.workspace == *workspace) {
                out.push(Violation::StaleWorkspaceActive(workspace.clone()));
            }
        }
        if out.is_empty() { Ok(()) } else { Err(out) }
    }
}

/// Serde adapter for `BTreeMap<PaneId, PaneSlot>` as a list of entries.
pub(crate) mod slot_map {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::PaneSlot;
    use crate::center::PaneId;

    #[derive(Serialize)]
    struct EntryRef<'a> {
        pane: PaneId,
        slot: &'a PaneSlot,
    }

    #[derive(Deserialize)]
    struct Entry {
        pane: PaneId,
        #[serde(default)]
        slot: PaneSlot,
    }

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<PaneId, PaneSlot>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(
            map.iter()
                .map(|(pane, slot)| EntryRef { pane: *pane, slot }),
        )
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<PaneId, PaneSlot>, D::Error> {
        let entries = Vec::<Entry>::deserialize(d)?;
        Ok(entries.into_iter().map(|e| (e.pane, e.slot)).collect())
    }
}

/// Ids, names and sessions seen so far while validating, to find duplicates.
#[derive(Default)]
pub(crate) struct Seen {
    pub(crate) groups: BTreeSet<GroupId>,
    pub(crate) names: BTreeSet<String>,
    pub(crate) tabs: BTreeSet<TabId>,
    pub(crate) panes: BTreeSet<PaneId>,
    pub(crate) sessions: BTreeSet<String>,
    /// Whether placeholder ids are acceptable (a client's prediction).
    pub(crate) allow_local: bool,
}

impl Group {
    /// Append every violation of this group (ids against `seen`, its tabs'
    /// trees and slots) to `out`.
    pub(crate) fn collect_violations(&self, seen: &mut Seen, out: &mut Vec<Violation>) {
        check_id(
            IdKind::Group,
            self.id,
            seen.allow_local,
            &mut seen.groups,
            out,
        );
        if self.name.is_empty() {
            out.push(Violation::EmptyGroupName(self.id));
        }
        if !seen.names.insert(self.name.clone()) {
            out.push(Violation::DuplicateGroupName(self.name.clone()));
        }
        if [&self.name, &self.path, &self.workspace]
            .iter()
            .any(|s| s.len() > MAX_TEXT_LEN)
        {
            out.push(Violation::TextTooLong);
        }
        if let Some(session) = &self.drawer.session
            && !seen.sessions.insert(session.clone())
        {
            out.push(Violation::DuplicateSession(session.clone()));
        }
        if self
            .drawer
            .occupant
            .as_ref()
            .is_some_and(|id| id.len() > MAX_TEXT_LEN)
        {
            out.push(Violation::TextTooLong);
        }
        if self.tabs.is_empty() {
            out.push(Violation::EmptyGroup(self.id));
        } else if self.active_tab >= self.tabs.len() {
            out.push(Violation::ActiveTabOutOfRange {
                group: self.id,
                active: self.active_tab,
                len: self.tabs.len(),
            });
        }
        if self.tabs.len() > MAX_TABS_PER_GROUP {
            out.push(Violation::TooManyTabs(self.id));
        }
        for t in &self.tabs {
            t.collect_violations(seen, out);
        }
    }
}

impl Tab {
    fn collect_violations(&self, seen: &mut Seen, out: &mut Vec<Violation>) {
        check_id(IdKind::Tab, self.id, seen.allow_local, &mut seen.tabs, out);
        if self.title.is_empty() {
            out.push(Violation::EmptyTabTitle(self.id));
        }
        if self.title.len() > MAX_TEXT_LEN {
            out.push(Violation::TextTooLong);
        }
        if let Some(fault) = TreeFault::of(&self.tree) {
            out.push(Violation::MalformedTree {
                tab: self.id,
                fault,
            });
            // Leaves of a malformed tree are not trustworthy; skip the
            // leaf-vs-slot comparison, which would only echo the fault.
            return;
        }
        let leaves: BTreeSet<PaneId> = self.tree.pane_ids().into_iter().collect();
        if leaves.len() > MAX_PANES_PER_TAB {
            out.push(Violation::TooManyPanes(self.id));
        }
        for pane in &leaves {
            check_id(IdKind::Pane, *pane, seen.allow_local, &mut seen.panes, out);
            if !self.panes.contains_key(pane) {
                out.push(Violation::LeafWithoutSlot {
                    tab: self.id,
                    pane: *pane,
                });
            }
        }
        for pane in self.panes.keys().filter(|p| !leaves.contains(p)) {
            out.push(Violation::SlotWithoutLeaf {
                tab: self.id,
                pane: *pane,
            });
        }
        for slot in self.panes.values() {
            if let Some(session) = &slot.session
                && !seen.sessions.insert(session.clone())
            {
                out.push(Violation::DuplicateSession(session.clone()));
            }
        }
        if !leaves.contains(&self.focused) {
            out.push(Violation::FocusNotLive {
                tab: self.id,
                pane: self.focused,
            });
        }
    }
}

/// Record `id` as seen; flag the reserved range and duplicates.
fn check_id(
    kind: IdKind,
    id: u32,
    allow_local: bool,
    seen: &mut BTreeSet<u32>,
    out: &mut Vec<Violation>,
) {
    if id == u32::MAX || (!allow_local && is_local_id(id)) {
        out.push(Violation::ReservedId { kind, id });
    }
    if !seen.insert(id) {
        out.push(Violation::DuplicateId { kind, id });
    }
}
