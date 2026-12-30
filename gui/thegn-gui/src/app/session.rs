//! The GUI's tabs, panes and groups, as a [`SessionModel`] mutated only by
//! [`SessionOp`]s.
//!
//! ```text
//!  App action ──▶ resolver (ids, geometry)            thegn_ui_core::session
//!                    │                                  ┌───────────────────┐
//!                    ▼                                  │ SessionModel      │
//!   SessionHost::submit(op) ── Replica::submit ──▶ predicted model          │
//!                    │                                  │ (optimistic)      │
//!                    ▼                                  └───────────────────┘
//!         SessionAuthority::submit(OpRequest)
//!                    │  (LocalAuthority applies it now; a socket-backed one
//!                    ▼   will send it to the daemon that owns the session)
//!   AuthorityEvent::{Delta, Ack, Rejected, Effects}
//!                    │
//!                    ▼
//!   Replica::on_delta / on_ack / on_rejected ──▶ confirmed model, rebuilt prediction
//! ```
//!
//! - **One authority behind one trait.** Until the daemon owns the session
//!   (migration slice 16) the GUI is its own authority: [`LocalAuthority`] holds
//!   the authoritative model and mints ids. Switching to the daemon is a
//!   constructor change ([`SessionHost::with_authority`]); nothing above this
//!   module knows which it is.
//! - **Effects are split by who may act.** [`AuthorityEffect`]s (spawn, release,
//!   persist) come back from the authority only; the host hands them to the
//!   caller as [`Outcome::authority`] and a socket-backed authority would never
//!   produce them for this client. [`ViewEffect`]s are repaint hints any
//!   frontend may act on.
//! - **Focus, zoom and the shown tab are this client's own** ([`ClientView`],
//!   non-following): moving between tabs and panes sends no op, so another
//!   client of the same session is never dragged along.
//! - The only ops this client may not send are the ones that name a daemon
//!   session; those go through [`SessionHost::author`], which only a local
//!   authority accepts.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use thegn_ui_core::PaneId;
use thegn_ui_core::center::{Branch, CenterTree, Dir, Grow};
use thegn_ui_core::session::{
    Ack, AuthorityEffect, ClientId, ClientIds, ClientView, DeltaError, DrawerAttachment,
    DrawerClientAttachments, DrawerLaunch, DrawerPlan, Group, GroupId, GroupKind, IdBinding,
    Navigate, OpError, OpRequest, PaneSlot, Rejected, Replica, ReplicaUpdate, Reply, Resync,
    SessionDelta, SessionModel, SessionOp, Tab, TabId, ViewEffect, drawer_plan, reconcile,
};

/// The ids the authority will mint next, for ops only it may build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NextIds {
    /// Next group.
    pub group: GroupId,
    /// Next tab.
    pub tab: TabId,
    /// Next pane.
    pub pane: PaneId,
}

/// What an authority tells its clients. A delta is by far the common message
/// and is moved once, so it is not boxed.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum AuthorityEvent {
    /// An op changed the model: every client applies it.
    Delta(SessionDelta),
    /// An op changed nothing: the sender retires it.
    Ack(Ack),
    /// An op was refused.
    Rejected(Rejected),
    /// What only the authority may do, for the op just answered. A socket-backed
    /// authority performs these itself and never sends them.
    Effects(Vec<AuthorityEffect>),
}

/// Whoever owns the session model.
pub trait SessionAuthority {
    /// The id this client was given.
    fn client(&self) -> ClientId;
    /// The authoritative model now.
    fn snapshot(&self) -> SessionModel;
    /// The ids it will mint next.
    fn next_ids(&self) -> NextIds;
    /// Offer a client op (placeholder ids allowed). The answer arrives through
    /// [`Self::drain`].
    fn submit(&mut self, req: OpRequest);
    /// An op only the authority may issue (it names a daemon session), built
    /// with real ids from [`Self::next_ids`]. A remote authority refuses it:
    /// the daemon attaches sessions, not its clients.
    fn author(&mut self, op: SessionOp) -> Result<(), OpError>;
    /// Everything said since the last call, in order.
    fn drain(&mut self) -> Vec<AuthorityEvent>;
}

/// The GUI as its own authority.
#[derive(Debug)]
pub struct LocalAuthority {
    model: SessionModel,
    ids: ClientIds,
    queue: Vec<AuthorityEvent>,
}

/// The one client a local authority has.
const LOCAL_CLIENT: ClientId = 1;

impl LocalAuthority {
    /// An empty session. Ids start at 1, so no pane is ever "pane 0".
    pub fn new() -> Self {
        Self::from_model(SessionModel {
            next_group: 1,
            next_tab: 1,
            next_pane: 1,
            ..SessionModel::new()
        })
    }

    /// Resume `model` (a restored session). It must be a valid authoritative
    /// model; see [`SessionModel::validate`].
    pub fn from_model(model: SessionModel) -> Self {
        Self {
            model,
            ids: ClientIds::new(),
            queue: Vec::new(),
        }
    }
}

impl Default for LocalAuthority {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionAuthority for LocalAuthority {
    fn client(&self) -> ClientId {
        LOCAL_CLIENT
    }

    fn snapshot(&self) -> SessionModel {
        self.model.clone()
    }

    fn next_ids(&self) -> NextIds {
        NextIds {
            group: self.model.next_group_id(),
            tab: self.model.next_tab_id(),
            pane: self.model.next_pane_id(),
        }
    }

    fn submit(&mut self, req: OpRequest) {
        match self.model.apply_request(&mut self.ids, &req) {
            Ok(applied) => {
                if !applied.effects.authority.is_empty() {
                    self.queue
                        .push(AuthorityEvent::Effects(applied.effects.authority));
                }
                self.queue.push(match applied.reply {
                    Reply::Delta(d) => AuthorityEvent::Delta(d),
                    Reply::Ack(a) => AuthorityEvent::Ack(a),
                });
            }
            Err(rejected) => self.queue.push(AuthorityEvent::Rejected(rejected)),
        }
    }

    fn author(&mut self, op: SessionOp) -> Result<(), OpError> {
        let (effects, delta) = self.model.apply_with_delta(&op)?;
        if !effects.authority.is_empty() {
            self.queue.push(AuthorityEvent::Effects(effects.authority));
        }
        if let Some(d) = delta {
            self.queue.push(AuthorityEvent::Delta(d));
        }
        Ok(())
    }

    fn drain(&mut self) -> Vec<AuthorityEvent> {
        std::mem::take(&mut self.queue)
    }
}

/// What one op (or a batch of messages) did, for the caller to act on.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    /// Repaint hints.
    pub view: Vec<ViewEffect>,
    /// What only the authority may do (a local authority's spawns, releases
    /// and persists).
    pub authority: Vec<AuthorityEffect>,
    /// Placeholders that became real ids.
    pub bound: Vec<IdBinding>,
}

impl Outcome {
    /// What `id` is now: the real id a placeholder was bound to, or `id`
    /// itself.
    pub fn real(&self, id: u32) -> u32 {
        self.bound
            .iter()
            .find(|b| b.local == id)
            .map_or(id, |b| b.id)
    }

    /// Whether the model changed at all.
    pub fn changed(&self) -> bool {
        !self.view.is_empty() || !self.authority.is_empty()
    }

    /// Whether a persist was asked for, and whether it must happen now.
    pub fn persist(&self) -> Option<bool> {
        use thegn_ui_core::session::PersistWhen;
        let mut when = None;
        for e in &self.authority {
            match e {
                AuthorityEffect::PersistLayout {
                    when: PersistWhen::Now,
                } => return Some(true),
                AuthorityEffect::PersistLayout { .. } | AuthorityEffect::PersistActive => {
                    when = Some(false)
                }
                _ => {}
            }
        }
        when
    }

    fn absorb(&mut self, u: ReplicaUpdate) {
        self.view.extend(u.view);
        self.bound.extend(u.bound);
    }
}

/// One tab as the app draws it: the model's tab seen through this client's
/// view (its focus, its zoom, a splitter being dragged).
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedTab {
    /// The model's id.
    pub id: TabId,
    /// The group it is in.
    pub group: GroupId,
    /// The tree to lay out: the real one, a single pane when zoomed, or the
    /// drag preview.
    pub tree: CenterTree,
    /// This client's focused pane in it.
    pub focus: PaneId,
    /// This client's zoom of it.
    pub grow: Grow,
}

/// The persisted form of a session: the model and where this client was.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistedSession {
    /// Client-side layout document version. A daemon-owned layout can use a
    /// newer version without confusing older browser clients.
    #[serde(default)]
    pub version: u32,
    /// The shared model.
    pub model: SessionModel,
    /// This client's view of it.
    pub view: ClientView,
    /// The panes this client types into (the model does not know), so a
    /// restored session re-attaches them as it left them.
    #[serde(default)]
    pub interactive: Vec<PaneId>,
    /// Mirrored pin membership and strip controls plus this client's selection.
    #[serde(default)]
    pub pin_strip: super::pin_strip::PinStripState,
}

/// Current client-side session document version.
pub const PERSISTED_SESSION_VERSION: u32 = 1;
/// Maximum stored layout size (256 KiB).
pub const MAX_PERSISTED_SESSION_BYTES: usize = 256 * 1024;

/// Deterministic key for one daemon API base. The input must never contain a
/// bearer token; hashing keeps arbitrary origins out of storage key names.
pub fn layout_storage_key(api_base: &str) -> String {
    let hash = api_base
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
        });
    format!("thegn.layout.v1:{hash:016x}")
}

/// Apply the web storage policy. Demo mode never writes; oversized documents
/// are refused rather than evicting unrelated local storage.
pub fn storable_session_document(demo: bool, doc: &str) -> Option<&str> {
    (!demo && doc.len() <= MAX_PERSISTED_SESSION_BYTES).then_some(doc)
}

/// Parse and validate a saved document, retaining only panes whose daemon
/// sessions still exist. Dropped panes are collapsed from their split trees.
pub fn restore_persisted_session(
    doc: &str,
    existing_sessions: &HashSet<String>,
) -> Option<(SessionHost, Vec<PaneId>, usize)> {
    if doc.len() > MAX_PERSISTED_SESSION_BYTES {
        return None;
    }
    let mut p: PersistedSession = match serde_json::from_str(doc) {
        Ok(p) => p,
        Err(_) => return None,
    };
    if p.version != PERSISTED_SESSION_VERSION || p.model.validate().is_err() {
        return None;
    }
    let mut dropped = 0;
    for group in &mut p.model.groups {
        // An open drawer without a session is a launch waiting to happen, and
        // a restore starts no program: a drawer whose session is gone comes
        // back closed (opening it again is the person's call).
        let drawer = &mut group.drawer;
        if !drawer
            .session
            .as_ref()
            .is_some_and(|id| existing_sessions.contains(id))
        {
            drawer.session = None;
            drawer.open = false;
        }
        for tab in &mut group.tabs {
            let missing: Vec<PaneId> = tab
                .panes
                .iter()
                .filter_map(|(pane, slot)| match slot.session.as_ref() {
                    Some(id) if existing_sessions.contains(id) => None,
                    _ => Some(*pane),
                })
                .collect();
            for pane in missing {
                dropped += 1;
                if tab.panes.len() > 1 {
                    tab.tree.remove(pane);
                    tab.panes.remove(&pane);
                } else {
                    tab.panes.remove(&pane);
                }
            }
            if !tab.panes.is_empty() {
                let leaves = tab.tree.pane_ids();
                if !tab.panes.contains_key(&tab.focused) {
                    tab.focused = leaves
                        .first()
                        .copied()
                        .unwrap_or_else(|| *tab.panes.keys().next().unwrap_or(&0));
                }
            }
        }
        group.tabs.retain(|tab| !tab.panes.is_empty());
        if group.tabs.is_empty() {
            group.active_tab = 0;
        } else {
            group.active_tab = group.active_tab.min(group.tabs.len() - 1);
        }
    }
    p.model.groups.retain(|group| !group.tabs.is_empty());
    p.model.active_group = if p.model.groups.is_empty() {
        0
    } else {
        p.model.active_group.min(p.model.groups.len() - 1)
    };
    let active_groups: HashSet<(String, GroupId)> = p
        .model
        .groups
        .iter()
        .map(|group| (group.workspace.clone(), group.id))
        .collect();
    p.model
        .workspace_active
        .retain(|workspace, id| active_groups.contains(&(workspace.clone(), *id)));
    p.model.pins.retain(|pin| {
        let survives = pin
            .slot
            .session
            .as_ref()
            .is_some_and(|id| existing_sessions.contains(id));
        if !survives {
            dropped += 1;
        }
        survives
    });
    let surviving: HashSet<PaneId> = p
        .model
        .groups
        .iter()
        .flat_map(|g| &g.tabs)
        .flat_map(|t| t.panes.keys().copied())
        .chain(p.model.pins.iter().map(|pin| pin.pane))
        .collect();
    p.interactive.retain(|pane| surviving.contains(pane));
    p.pin_strip.sync_model(
        p.model.pins.iter().map(|pin| pin.pane),
        p.model.pin_strip_visible,
        p.model.pin_strip_ratio,
    );
    if p.model.validate().is_err() {
        return None;
    }
    let interactive = p.interactive;
    let pin_strip = p.pin_strip;
    let mut host = SessionHost::with_authority(Box::new(LocalAuthority::from_model(p.model)));
    host.view = p.view;
    host.pin_strip = pin_strip;
    reconcile(host.replica.model(), &mut host.view);
    Some((host, interactive, dropped))
}

/// The model, the optimistic replica of it, the authority behind it and this
/// client's view. See the module docs.
pub struct SessionHost {
    replica: Replica,
    authority: Box<dyn SessionAuthority>,
    view: ClientView,
    pin_strip: super::pin_strip::PinStripState,
    /// A splitter drag in progress: the tab and the tree being reshaped. The
    /// model sees one `ApplyLayout` when the drag ends.
    drag: Option<(TabId, CenterTree)>,
    /// Launches already requested for a worktree and occupant. A second local
    /// entry point cannot start a duplicate daemon PTY while the first reply is
    /// in flight.
    pending_drawers: HashSet<(String, String)>,
    /// Pane attachments belong to this frontend client; the shared session in
    /// the model is never released merely because one client detaches.
    drawer_attachments: DrawerClientAttachments,
}

impl SessionHost {
    /// A host over a fresh local authority.
    pub fn local() -> Self {
        Self::with_authority(Box::new(LocalAuthority::new()))
    }

    /// A host over `authority`.
    pub fn with_authority(authority: Box<dyn SessionAuthority>) -> Self {
        let replica = Replica::new(authority.client(), authority.snapshot());
        let mut host = Self {
            replica,
            authority,
            view: ClientView::default(),
            pin_strip: super::pin_strip::PinStripState::default(),
            drag: None,
            pending_drawers: HashSet::new(),
            drawer_attachments: DrawerClientAttachments::default(),
        };
        reconcile(host.replica.model(), &mut host.view);
        host
    }

    /// Resume a persisted session over a local authority. `None` when the
    /// document is not a valid model (it is then ignored, never half-loaded).
    pub fn restore(doc: &str) -> Option<(Self, Vec<PaneId>)> {
        if doc.len() > MAX_PERSISTED_SESSION_BYTES {
            return None;
        }
        let p: PersistedSession = match serde_json::from_str(doc) {
            Ok(p) => p,
            Err(_) => return None,
        };
        if p.version != PERSISTED_SESSION_VERSION || p.model.validate().is_err() {
            return None;
        }
        let mut host = Self::with_authority(Box::new(LocalAuthority::from_model(p.model)));
        host.view = p.view;
        host.pin_strip = p.pin_strip;
        host.pin_strip.sync_model(
            host.replica.model().pins.iter().map(|pin| pin.pane),
            host.replica.model().pin_strip_visible,
            host.replica.model().pin_strip_ratio,
        );
        reconcile(host.replica.model(), &mut host.view);
        Some((host, p.interactive))
    }

    /// The persisted form, as JSON. `interactive` are the panes this client
    /// types into.
    pub fn persisted(&self, interactive: Vec<PaneId>) -> String {
        let p = PersistedSession {
            version: PERSISTED_SESSION_VERSION,
            model: self.replica.confirmed().clone(),
            view: self.view.clone(),
            interactive,
            pin_strip: self.pin_strip.clone(),
        };
        // A model the reducer built always serialises; an empty document is
        // refused by `restore`, so a failure here costs only the save.
        serde_json::to_string(&p).unwrap_or_default()
    }

    /// What to draw: the prediction.
    pub fn model(&self) -> &SessionModel {
        self.replica.model()
    }

    /// This client's id at the authority (the key of its drawer attachments).
    pub fn client_id(&self) -> ClientId {
        self.authority.client()
    }

    /// Resolve the selected worktree drawer through the caller's configured
    /// catalog. Concurrent requests in this frontend share one pending launch
    /// per worktree and occupant; an already-recorded PTY remains attachable.
    pub fn drawer_plan(
        &mut self,
        group: GroupId,
        occupant_exists: impl FnOnce(&str) -> bool,
    ) -> Option<DrawerPlan> {
        match drawer_plan(self.model(), group, occupant_exists)? {
            DrawerPlan::Attach(attachment) => Some(DrawerPlan::Attach(attachment)),
            DrawerPlan::Launch(ticket) => {
                let key = (ticket.worktree.clone(), ticket.occupant.clone());
                self.pending_drawers
                    .insert(key)
                    .then_some(DrawerPlan::Launch(ticket))
            }
        }
    }

    /// Claim the shared slot with a launched daemon PTY. On a stale result the
    /// returned release effect kills only the losing launch so its caller can
    /// execute cleanup without disturbing the winning session.
    pub fn finish_drawer_launch(
        &mut self,
        ticket: &DrawerLaunch,
        session: String,
    ) -> Result<Outcome, (OpError, AuthorityEffect)> {
        self.pending_drawers
            .remove(&(ticket.worktree.clone(), ticket.occupant.clone()));
        match self.author(ticket.attach_op(session.clone())) {
            Ok(outcome) => Ok(outcome),
            Err(error) => Err((error, ticket.rejected_launch_cleanup(session))),
        }
    }

    /// Forget a failed or abandoned launch so a later open can retry.
    pub fn abandon_drawer_launch(&mut self, ticket: &DrawerLaunch) {
        self.pending_drawers
            .remove(&(ticket.worktree.clone(), ticket.occupant.clone()));
    }

    /// Record a pane attachment for this client, returning its prior local
    /// attachment (if any) for detach. This does not change the shared slot.
    pub fn attach_drawer_client(
        &mut self,
        client: ClientId,
        attachment: DrawerAttachment,
    ) -> Option<DrawerAttachment> {
        self.drawer_attachments.attach(client, attachment)
    }

    /// Detach just this client's pane from a drawer. The session remains in
    /// the shared slot for other clients and future opens.
    pub fn detach_drawer_client(
        &mut self,
        client: ClientId,
        group: GroupId,
    ) -> Option<DrawerAttachment> {
        self.drawer_attachments.detach(client, group)
    }

    /// Clear the shared drawer slot only when the exiting process is still the
    /// session recorded for this group. A late exit from a replaced process is
    /// harmless and cannot erase its replacement.
    pub fn drawer_session_exited(
        &mut self,
        group: GroupId,
        session: &str,
    ) -> Result<Option<Outcome>, OpError> {
        let Some(group_state) = self.model().group(group) else {
            return Ok(None);
        };
        let slot = &group_state.drawer;
        if slot.session.as_deref() != Some(session) {
            return Ok(None);
        }
        let op = SessionOp::SetDrawerSession {
            group,
            expected_worktree: Some(group_state.path.clone()),
            occupant: slot.occupant.clone(),
            selection_generation: slot.selection_generation,
            session_generation: slot.session_generation,
            expected_session: Some(session.to_owned()),
            session: None,
        };
        self.author(op).map(Some)
    }

    /// This client's view.
    pub fn view(&self) -> &ClientView {
        &self.view
    }

    /// The pin-strip projection, including this client's selected pane.
    pub fn pin_strip(&self) -> &super::pin_strip::PinStripState {
        &self.pin_strip
    }

    /// Mutate this client's selected pin.
    pub fn pin_strip_mut(&mut self) -> &mut super::pin_strip::PinStripState {
        &mut self.pin_strip
    }

    /// The ids the authority will mint next.
    pub fn next_ids(&self) -> NextIds {
        self.authority.next_ids()
    }

    /// A placeholder group id.
    pub fn mint_group(&mut self) -> Result<u32, OpError> {
        self.replica.mint_group()
    }

    /// A placeholder tab id.
    pub fn mint_tab(&mut self) -> Result<u32, OpError> {
        self.replica.mint_tab()
    }

    /// A placeholder pane id.
    pub fn mint_pane(&mut self) -> Result<u32, OpError> {
        self.replica.mint_pane()
    }

    /// Send a client op: predicted at once, answered by the authority, the
    /// answer folded in. `Err` when either the prediction or the authority
    /// refuses it (the model is then as it was).
    pub fn submit(&mut self, op: SessionOp) -> Result<Outcome, OpError> {
        let sent = self.replica.submit(op)?;
        self.authority.submit(sent.request);
        let mut out = Outcome {
            view: sent.view,
            ..Outcome::default()
        };
        let refused = self.settle(&mut out);
        reconcile(self.replica.model(), &mut self.view);
        match refused {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    /// An op only the authority may issue; see [`SessionAuthority::author`].
    pub fn author(&mut self, op: SessionOp) -> Result<Outcome, OpError> {
        self.authority.author(op)?;
        let mut out = Outcome::default();
        self.settle(&mut out);
        reconcile(self.replica.model(), &mut self.view);
        Ok(out)
    }

    /// Fold in everything the authority has said. Returns the first refusal.
    fn settle(&mut self, out: &mut Outcome) -> Option<OpError> {
        let mut refused = None;
        for ev in self.authority.drain() {
            match ev {
                AuthorityEvent::Delta(d) => match self.replica.on_delta(&d) {
                    Ok(u) => out.absorb(u),
                    Err(e) => self.repair(e, out),
                },
                AuthorityEvent::Ack(a) => {
                    let u = self.replica.on_ack(&a);
                    out.absorb(u);
                }
                AuthorityEvent::Rejected(r) => {
                    let u = self.replica.on_rejected(&r);
                    out.absorb(u);
                    refused.get_or_insert(r.error);
                }
                AuthorityEvent::Effects(e) => out.authority.extend(e),
            }
        }
        refused
    }

    /// A delta that did not follow: take the authority's snapshot. Whatever was
    /// in flight is dropped with it: the snapshot is the truth, and an op it
    /// does not show has not happened.
    fn repair(&mut self, why: DeltaError, out: &mut Outcome) {
        log::warn!("session replica repaired from a snapshot: {why}");
        let u = self.replica.resync(Resync {
            model: self.authority.snapshot(),
            applied: u64::MAX,
            ids: Vec::new(),
        });
        out.absorb(u);
    }

    // ---- this client's view ------------------------------------------------

    /// Navigate this client's view. The view is independent, so this never
    /// yields an op.
    pub fn navigate(&mut self, nav: Navigate) {
        let op = self.view.navigate(self.replica.model(), nav);
        debug_assert!(
            op.is_none(),
            "an independent view sends no op for navigation"
        );
    }

    /// The op for "close" on this view: the focused pane when the tab is split,
    /// else the tab (or, for a group's last tab, the group).
    pub fn close_focused_op(&self) -> Option<SessionOp> {
        match self.view.close_focused(self.replica.model())? {
            SessionOp::CloseTab { tab, .. } => self.close_tab_op(tab),
            op => Some(op),
        }
    }

    /// The op that closes `tab`: the tab, or its group when it is the last tab.
    pub fn close_tab_op(&self, tab: TabId) -> Option<SessionOp> {
        let (group, t) = self.replica.model().tab(tab)?;
        Some(if group.tabs.len() > 1 {
            SessionOp::CloseTab {
                tab: t.id,
                policy: Default::default(),
            }
        } else {
            SessionOp::CloseGroup {
                group: group.id,
                mode: thegn_ui_core::session::ReleaseMode::Detach,
            }
        })
    }

    /// Step this view's zoom of its tab.
    pub fn cycle_zoom(&mut self) -> Option<Grow> {
        let tab = self.view.tab?;
        self.view.cycle_grow_of(tab);
        Some(self.view.grow_of(tab))
    }

    /// Put `tab` back to tiled in this view: a pane that moved between tabs
    /// leaves both of them showing their real layout (the TUI does the same).
    /// Local, like every zoom change: the model never hears of it.
    pub fn reset_zoom(&mut self, tab: TabId) {
        self.view.set_grow(tab, Grow::Tiled);
    }

    /// This view's zoom of the tab it shows.
    pub fn zoom(&self) -> Grow {
        self.view.tab.map_or(Grow::Tiled, |t| self.view.grow_of(t))
    }

    /// The group this view shows.
    pub fn group(&self) -> Option<&Group> {
        self.view.group.and_then(|g| self.replica.model().group(g))
    }

    /// The group whose worktree is `path`, if the session has one.
    pub fn group_for_path(&self, path: &str) -> Option<GroupId> {
        group_for_path(self.replica.model(), path)
    }

    /// The tabs of the group this view shows, as the app draws them, and the
    /// index of the shown one.
    pub fn project(&self) -> (Vec<ProjectedTab>, usize) {
        let Some(group) = self.group() else {
            return (Vec::new(), 0);
        };
        let tabs: Vec<ProjectedTab> = group
            .tabs
            .iter()
            .map(|t| {
                let focus = self.focus_of(t);
                let grow = self.view.grow_of(t.id);
                let real = match &self.drag {
                    Some((id, tree)) if *id == t.id => tree.clone(),
                    _ => t.tree.clone(),
                };
                // A zoomed tab shows its focused pane alone, full size.
                let tree = if grow == Grow::Tiled {
                    real
                } else {
                    CenterTree::single(focus)
                };
                ProjectedTab {
                    id: t.id,
                    group: group.id,
                    tree,
                    focus,
                    grow,
                }
            })
            .collect();
        let active = self
            .view
            .tab
            .and_then(|id| tabs.iter().position(|t| t.id == id))
            .unwrap_or_else(|| group.active_tab.min(tabs.len().saturating_sub(1)));
        (tabs, active)
    }

    /// Every pane of the tab this view shows (its real tree: a zoomed tab's
    /// hidden panes are still attached).
    pub fn shown_panes(&self) -> Vec<PaneId> {
        let model = self.replica.model();
        let tab = self
            .view
            .tab
            .and_then(|t| model.tab(t).map(|(_, t)| t))
            .or_else(|| model.active_tab());
        let mut shown = tab.map(|t| t.tree.pane_ids()).unwrap_or_default();
        shown.extend(model.pins.iter().map(|pin| pin.pane));
        shown
    }

    /// This view's focused pane of `tab`.
    fn focus_of(&self, tab: &Tab) -> PaneId {
        let own = if self.view.tab == Some(tab.id) {
            self.view.pane
        } else {
            self.view.focused.get(&tab.id).copied()
        };
        own.filter(|p| tab.has_pane(*p)).unwrap_or(tab.focused)
    }

    // ---- splitter drags -----------------------------------------------------

    /// Begin reshaping `tab`'s tree. The preview is drawn from [`Self::project`]
    /// until [`Self::end_drag`].
    pub fn begin_drag(&mut self, tab: TabId) {
        if let Some((_, t)) = self.replica.model().tab(tab) {
            self.drag = Some((tab, t.tree.clone()));
        }
    }

    /// The tree being dragged, to reshape in place.
    pub fn drag_tree(&mut self) -> Option<&mut CenterTree> {
        self.drag.as_mut().map(|(_, t)| t)
    }

    /// Whether a drag is in progress.
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Commit the drag: one `ApplyLayout` that keeps every pane (and its
    /// session) and sets the new weights. Nothing is sent when nothing moved.
    pub fn end_drag(&mut self) -> Result<Option<Outcome>, OpError> {
        let Some((tab, tree)) = self.drag.take() else {
            return Ok(None);
        };
        let Some((_, t)) = self.replica.model().tab(tab) else {
            return Ok(None);
        };
        if t.tree == tree {
            return Ok(None);
        }
        let op = SessionOp::ApplyLayout {
            tab,
            tree,
            panes: client_slots(&t.panes),
            focused: t.focused,
        };
        self.submit(op).map(Some)
    }

    /// Abandon a drag without sending anything.
    pub fn cancel_drag(&mut self) {
        self.drag = None;
    }
}

/// `panes` as a client may send them in a layout: without their sessions. A
/// pane kept by `ApplyLayout` keeps its session whatever the slot says, and an
/// op that names one is the authority's alone.
pub fn client_slots(
    panes: &std::collections::BTreeMap<PaneId, PaneSlot>,
) -> std::collections::BTreeMap<PaneId, PaneSlot> {
    panes
        .iter()
        .map(|(p, s)| {
            (
                *p,
                PaneSlot {
                    session: None,
                    sandbox: None,
                    ..s.clone()
                },
            )
        })
        .collect()
}

/// The group whose worktree path is `path` (terminal groups have no path).
pub fn group_for_path(model: &SessionModel, path: &str) -> Option<GroupId> {
    model
        .groups
        .iter()
        .find(|g| g.kind != GroupKind::Terminal && g.path == path)
        .map(|g| g.id)
}

/// The group of sessions that belong to no listed worktree.
pub const TERMINALS: &str = "terminals";

/// The terminal group named [`TERMINALS`], if the session has one.
pub fn terminals_group(model: &SessionModel) -> Option<GroupId> {
    model
        .groups
        .iter()
        .find(|g| g.kind == GroupKind::Terminal && g.name == TERMINALS)
        .map(|g| g.id)
}

/// A one-pane group for a worktree: named by its (unique) path.
pub fn worktree_group(
    ids: NextIds,
    path: &str,
    workspace: &str,
    home: bool,
    slot: PaneSlot,
) -> Group {
    let mut g = Group::new(
        ids.group,
        path,
        if home {
            GroupKind::Home
        } else {
            GroupKind::Branch
        },
        path,
        Tab::single(ids.tab, "1", ids.pane, slot),
    );
    g.workspace = workspace.to_string();
    g
}

/// A one-pane group of path-less terminals.
pub fn terminals(ids: NextIds, name: &str, slot: PaneSlot) -> Group {
    Group::new(
        ids.group,
        name,
        GroupKind::Terminal,
        "",
        Tab::single(ids.tab, "1", ids.pane, slot),
    )
}

// ---- layouts ----------------------------------------------------------------

/// The arrangements `apply-layout` offers, each a way to lay the panes the tab
/// already has out again.
pub const LAYOUT_PRESETS: &[&str] = &["even-columns", "even-rows", "main-left", "main-top", "grid"];

fn branch(child: CenterTree, weight: f32) -> Branch {
    Branch { weight, child }
}

fn split(dir: Dir, children: Vec<Branch>) -> CenterTree {
    match children.len() {
        1 => children
            .into_iter()
            .next()
            .map_or(CenterTree::Leaf(0), |b| b.child),
        _ => CenterTree::Split { dir, children },
    }
}

/// The tree of preset `name` over `panes` (in the order given). `None` for an
/// unknown preset or no panes.
pub fn preset_tree(name: &str, panes: &[PaneId]) -> Option<CenterTree> {
    let leaves = |ids: &[PaneId]| -> Vec<Branch> {
        ids.iter()
            .map(|p| branch(CenterTree::Leaf(*p), 1.0))
            .collect()
    };
    let (first, rest) = panes.split_first()?;
    Some(match name {
        "even-columns" => split(Dir::Row, leaves(panes)),
        "even-rows" => split(Dir::Col, leaves(panes)),
        // One big pane, the others stacked beside (or beneath) it.
        "main-left" if rest.is_empty() => CenterTree::Leaf(*first),
        "main-left" => split(
            Dir::Row,
            vec![
                branch(CenterTree::Leaf(*first), 2.0),
                branch(split(Dir::Col, leaves(rest)), 1.0),
            ],
        ),
        "main-top" if rest.is_empty() => CenterTree::Leaf(*first),
        "main-top" => split(
            Dir::Col,
            vec![
                branch(CenterTree::Leaf(*first), 2.0),
                branch(split(Dir::Row, leaves(rest)), 1.0),
            ],
        ),
        "grid" => {
            let cols = (panes.len() as f32).sqrt().ceil().max(1.0) as usize;
            let rows: Vec<Branch> = panes
                .chunks(cols)
                .map(|chunk| branch(split(Dir::Row, leaves(chunk)), 1.0))
                .collect();
            split(Dir::Col, rows)
        }
        _ => return None,
    })
}

/// A layout read from text (`import-layout`): a tree whose leaves are mapped
/// onto `existing` panes in tree order, extra leaves becoming new panes
/// (`mint` makes their ids). `Err` says why it cannot be applied.
pub fn import_tree(
    text: &str,
    existing: &[PaneId],
    mut mint: impl FnMut() -> Result<PaneId, OpError>,
) -> Result<(CenterTree, Vec<PaneId>), String> {
    let mut tree: CenterTree =
        serde_json::from_str(text.trim()).map_err(|e| format!("not a layout: {e}"))?;
    let order = tree.pane_ids();
    if order.len() > thegn_ui_core::session::MAX_PANES_PER_TAB {
        return Err(format!(
            "a layout of {} panes is more than a tab holds",
            order.len()
        ));
    }
    if order.len() < existing.len() {
        return Err(format!(
            "the layout has {} panes but this tab has {}: close some first",
            order.len(),
            existing.len()
        ));
    }
    let mut new = Vec::new();
    let mut targets = Vec::with_capacity(order.len());
    for i in 0..order.len() {
        match existing.get(i) {
            Some(p) => targets.push(*p),
            None => {
                let p = mint().map_err(|e| e.to_string())?;
                new.push(p);
                targets.push(p);
            }
        }
    }
    let by_old: Vec<(PaneId, PaneId)> = order.into_iter().zip(targets).collect();
    tree.remap(&mut |old| {
        by_old
            .iter()
            .find(|(o, _)| *o == old)
            .map_or(old, |(_, n)| *n)
    });
    Ok((tree, new))
}

#[cfg(test)]
mod tests;
