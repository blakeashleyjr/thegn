//! The worktree drawer: `files-drawer`, `yazi`, `drawer-cycle`, `drawer-pick`.
//!
//! A drawer is a pane docked across the bottom of the window, running a file
//! manager (or another tool) for the shown worktree. Its *selection* (open or
//! hidden, which occupant, which daemon session holds it) lives in this
//! window's session model, in the worktree group's `drawer` slot, and changes
//! only through `SetDrawer` and the guarded `SetDrawerSession`. What this
//! module owns is this client's *view* of that slot: one runtime pane,
//! attached to the recorded session. (The model is this window's own: it is not
//! shared with other clients until the daemon owns the session model.)
//!
//! # The program runs in a daemon PTY, and no launch is ever lost
//!
//! A launch is a [`NetCmd::OpenDrawer`] carrying a **unique token**. The driver
//! never abandons it: whatever happens to the drawer meanwhile (hidden, cycled,
//! another worktree shown), the daemon's answer comes back as
//! [`NetEvent::DrawerOpened`] with that token. The session is recorded only when
//! the token is the *current* launch's and the reducer's guards accept it; every
//! other answer is for a launch nobody wants any more, and its session is
//! killed. Every session this module ever kills is one a launch of its own
//! returned, or the one the model recorded for the slot.
//!
//! Hiding the drawer detaches this client and leaves the program running (so
//! reopening is instant); switching occupant, closing the worktree and any other
//! release the reducer asks for end the session (a drawer is chrome: it is never
//! left as an orphan lease).
//!
//! # Where it may run
//!
//! The daemon runs the program on the host, outside the worktree's sandbox.
//! Before a launch the worktree's pinned isolation profile is read
//! (`worktrees.sandbox_profile`); a sealed worktree, or a read that fails,
//! refuses the drawer. An attach to a session already recorded needs no read.
//!
//! What is deliberately narrower than the TUI's drawer: the occupants are a
//! fixed pair (the file manager and lazygit); there is no private file-manager
//! config and no memory containment; and a program that is missing shows an
//! error in the pane rather than falling back to a shell.

use std::collections::HashSet;

use thegn_ui_core::PaneId;
use thegn_ui_core::session::{
    DrawerAttachment, DrawerLaunch, DrawerPlan, GroupId, GroupKind, LOCAL_ID_BASE, SessionOp,
};

use super::reqs::ReqKind;
use super::{App, Effect, Focus};
use crate::actions::UiAction;
use crate::net::{NetCmd, PaneStatus, ToolKind};
use crate::surfaces::toast::Level;

/// The id of the drawer's runtime pane: this window's own, outside the shared
/// model, below the TUI mode pane's.
pub const DRAWER_PANE: PaneId = LOCAL_ID_BASE - 2;

/// The built-in file manager occupant.
pub const FILES: &str = "files";
/// The lazygit occupant.
pub const LAZYGIT: &str = "tool:lazygit";
/// Every occupant, in cycle order.
pub const OCCUPANTS: [&str; 2] = [FILES, LAZYGIT];

/// What the drawer actions say with no worktree to open one in.
pub const NO_WORKTREE: &str = "Drawer: open a worktree first";
/// What a sealed worktree is told: the drawer's program would run on the host.
pub const SEALED_REFUSAL: &str = "Drawers run on the host; not available in a sealed worktree";

/// Whether a pinned profile's wire name is a sealed one.
pub fn is_sealed(profile: &str) -> bool {
    profile.starts_with("sealed")
}

/// The occupant's name as a picker row and the drawer header say it.
pub fn occupant_label(id: &str) -> String {
    match id {
        FILES => "Files (yazi)".to_string(),
        LAZYGIT => "lazygit".to_string(),
        other => other.to_string(),
    }
}

/// The program the occupant runs.
fn occupant_tool(id: &str) -> Option<ToolKind> {
    match id {
        FILES => Some(ToolKind::Yazi),
        LAZYGIT => Some(ToolKind::Lazygit),
        _ => None,
    }
}

/// The occupant after `current` in cycle order (the first when `current` is
/// unknown).
pub fn next_occupant(current: &str) -> &'static str {
    let at = OCCUPANTS.iter().position(|o| *o == current);
    OCCUPANTS[at.map_or(0, |i| (i + 1) % OCCUPANTS.len())]
}

/// The isolation-profile read that must come back before a launch.
#[derive(Debug)]
enum Gate {
    /// Asked under this request number, for this worktree.
    Reading { req: u64, path: String },
    /// Read and allowed, for this worktree.
    Allowed(String),
}

/// This client's drawer runtime.
#[derive(Debug, Default)]
pub struct DrawerRt {
    /// The runtime pane, while one exists (the drawer is open here).
    pub pane: Option<PaneId>,
    /// The group whose drawer it shows.
    pub group: Option<GroupId>,
    /// The occupant it runs.
    pub occupant: Option<String>,
    /// The daemon session it is attached to, once known.
    pub session: Option<String>,
    /// The launch the shared slot is waiting for: its token and ticket.
    launch: Option<(u64, DrawerLaunch)>,
    /// The token the next launch takes.
    next_token: u64,
    /// This client's keyboard is in the drawer.
    pub focused: bool,
    /// The attach is to a session the slot already recorded, and no frame of
    /// it has arrived yet: if it fails, the session is dead and is replaced.
    probing: bool,
    /// Sessions of drawers a saved layout brought back open and nothing has
    /// attached yet. These are attach-only: a failure launches and ends
    /// nothing.
    restored: HashSet<String>,
    /// The isolation-profile read for the launch.
    gate: Option<Gate>,
}

/// What the shown worktree's drawer slot says.
struct Slot {
    group: GroupId,
    path: String,
    open: bool,
    occupant: String,
    session: Option<String>,
}

impl App {
    /// The shown worktree's drawer slot, when it has one (a worktree group,
    /// not the terminals, not one still being created).
    fn shown_slot(&self) -> Option<Slot> {
        let g = self.session.group()?;
        (g.kind != GroupKind::Terminal && !g.creating && !g.path.is_empty()).then(|| Slot {
            group: g.id,
            path: g.path.clone(),
            open: g.drawer.open,
            occupant: g
                .drawer
                .occupant
                .clone()
                .unwrap_or_else(|| FILES.to_string()),
            session: g.drawer.session.clone(),
        })
    }

    /// Whether the drawer takes room in the window now.
    pub fn drawer_shown(&self) -> bool {
        self.drawer.pane.is_some()
            && !self.tui_active()
            && self.session.zoom() != thegn_ui_core::center::Grow::Fullscreen
    }

    /// Whether the drawer is on screen and the keyboard may rest in it: shown,
    /// with the window tall enough to dock it, and the panes' zone in view.
    pub(super) fn drawer_docked(&self) -> bool {
        self.drawer_shown()
            && crate::layout::drawer_fits(self.size.1 / self.scale.max(0.25))
            && self.focus == Focus::Center
    }

    /// The drawer's header: the occupant, the worktree, and how it is doing.
    pub fn drawer_title(&self) -> String {
        let occupant = self
            .drawer
            .occupant
            .as_deref()
            .map_or_else(|| occupant_label(FILES), occupant_label);
        let worktree = self
            .session
            .group()
            .map(|g| g.name.clone())
            .unwrap_or_default();
        let state = match self.drawer.pane.and_then(|id| self.panes.get(&id)) {
            Some(p) => match &p.status {
                PaneStatus::Attached { .. } => String::new(),
                PaneStatus::Connecting => " · starting…".to_string(),
                PaneStatus::Reconnecting(_) => " · reconnecting…".to_string(),
                PaneStatus::Exited(_) => " · exited".to_string(),
                PaneStatus::Error(e) => format!(" · {e}"),
            },
            None => String::new(),
        };
        format!("{occupant} · {worktree}{state}")
    }

    // ---- the actions ---------------------------------------------------------

    fn refuse_no_worktree(&mut self) {
        self.notice = Some(NO_WORKTREE.into());
        self.damage.statusbar = true;
        self.urgent = true;
    }

    /// `files-drawer` and `yazi` (the TUI binds both to one toggle): show the
    /// drawer, or hide it, keeping its occupant.
    pub(super) fn toggle_files_drawer(&mut self, fx: &mut Vec<Effect>) {
        let Some(slot) = self.shown_slot() else {
            self.refuse_no_worktree();
            return;
        };
        self.set_drawer(&slot, !slot.open, None, fx);
    }

    /// `drawer-cycle`: the next occupant, shown.
    pub(super) fn cycle_drawer(&mut self, fx: &mut Vec<Effect>) {
        let Some(slot) = self.shown_slot() else {
            self.refuse_no_worktree();
            return;
        };
        let next = next_occupant(&slot.occupant);
        self.set_drawer(&slot, true, Some(next), fx);
        self.notice = Some(format!("Drawer: {}", occupant_label(next)));
        self.damage.statusbar = true;
    }

    /// `drawer-pick`: a searchable list of the occupants.
    pub(super) fn pick_drawer(&mut self, _fx: &mut Vec<Effect>) {
        if self.shown_slot().is_none() {
            self.refuse_no_worktree();
            return;
        }
        let rows = OCCUPANTS
            .iter()
            .map(|id| UiAction::SelectDrawer((*id).to_string()))
            .collect();
        self.open_palette_with(rows);
    }

    /// A pick from the list: that occupant, shown.
    pub(super) fn select_drawer(&mut self, occupant: &str, fx: &mut Vec<Effect>) {
        let Some(slot) = self.shown_slot() else {
            self.refuse_no_worktree();
            return;
        };
        if !OCCUPANTS.contains(&occupant) {
            self.notify(Level::Warn, &format!("Drawer: unknown occupant {occupant}"));
            return;
        }
        self.set_drawer(&slot, true, Some(occupant), fx);
        self.notice = Some(format!("Drawer: {}", occupant_label(occupant)));
        self.damage.statusbar = true;
    }

    /// Send `SetDrawer` and bring the runtime in line. Showing the drawer gives
    /// it the keyboard (the TUI's toggle does); hiding it hands the keyboard
    /// back to the panes.
    fn set_drawer(
        &mut self,
        slot: &Slot,
        open: bool,
        occupant: Option<&str>,
        fx: &mut Vec<Effect>,
    ) {
        // Asked for by hand: no longer only a restored view.
        if let Some(session) = &slot.session {
            self.drawer.restored.remove(session);
        }
        let Some(out) = self.run_op(SessionOp::SetDrawer {
            group: slot.group,
            open,
            occupant: occupant.map(str::to_owned),
        }) else {
            return;
        };
        if open {
            self.focus = Focus::Center;
        }
        self.finish(out, fx);
        // `finish` synchronizes the runtime and may drop the outgoing drawer,
        // which clears its client-local focus flag. Restore focus after that
        // replacement so the initiating client keeps typing into its drawer.
        self.drawer.focused = open;
    }

    // ---- keeping the runtime in line with the slot ---------------------------

    /// Whether the drawer's runtime differs from what the shown slot asks for
    /// (compares a few fields by reference; runs after every event).
    pub(super) fn drawer_out_of_sync(&self) -> bool {
        if self.tui_active() {
            return false;
        }
        let shown = self
            .session
            .group()
            .filter(|g| g.kind != GroupKind::Terminal && !g.creating && !g.path.is_empty())
            .filter(|g| g.drawer.open);
        let Some(g) = shown else {
            return self.drawer.pane.is_some() || self.drawer.gate.is_some();
        };
        let occupant = g.drawer.occupant.as_deref().unwrap_or(FILES);
        self.drawer.group != Some(g.id)
            || self.drawer.occupant.as_deref() != Some(occupant)
            || self.drawer.pane.is_none()
            || g.drawer
                .session
                .as_deref()
                .is_some_and(|s| self.drawer.session.as_deref() != Some(s))
    }

    /// Make this client's drawer pane match the shown group's slot: attach to
    /// a recorded session, launch one when none is recorded, or let go when the
    /// drawer is hidden or another worktree is shown. Called after every
    /// outcome (`finish`); a no-op when nothing about the drawer changed.
    pub(super) fn sync_drawer(&mut self, fx: &mut Vec<Effect>) {
        if self.tui_active() {
            return;
        }
        let Some(slot) = self.shown_slot().filter(|s| s.open) else {
            self.drop_drawer_runtime(fx);
            return;
        };
        if self.drawer.pane.is_some()
            && (self.drawer.group != Some(slot.group)
                || self.drawer.occupant.as_deref() != Some(slot.occupant.as_str()))
        {
            self.drop_drawer_runtime(fx);
        }
        match slot.session.clone() {
            Some(session) => {
                if self.drawer.pane.is_none() || self.drawer.session.as_deref() != Some(&session) {
                    self.attach_drawer(&slot, session, fx);
                }
            }
            None => {
                if self.drawer.pane.is_some() {
                    // A launch is already under way (or the program ended and
                    // the slot has not cleared yet): one runtime at a time.
                    return;
                }
                if !self.drawer_gate_open(&slot, fx) {
                    return;
                }
                let plan = self
                    .session
                    .drawer_plan(slot.group, |id| OCCUPANTS.contains(&id));
                if let Some(DrawerPlan::Launch(ticket)) = plan {
                    self.launch_drawer(&slot, ticket, fx);
                }
            }
        }
    }

    /// Whether the worktree's profile has been read and allows a launch; asks
    /// for the read when it has not been.
    fn drawer_gate_open(&mut self, slot: &Slot, fx: &mut Vec<Effect>) -> bool {
        match &self.drawer.gate {
            Some(Gate::Allowed(path)) if *path == slot.path => true,
            Some(Gate::Reading { path, .. }) if *path == slot.path => false,
            _ => {
                let req = self.surfaces.reqs.issue(ReqKind::DrawerGate);
                self.drawer.gate = Some(Gate::Reading {
                    req,
                    path: slot.path.clone(),
                });
                fx.push(Effect::Net(NetCmd::ReadSandboxProfile {
                    req,
                    worktree: slot.path.clone(),
                }));
                false
            }
        }
    }

    /// The answer to a gate's profile read. Returns whether it was one.
    pub(super) fn on_drawer_gate(
        &mut self,
        req: u64,
        worktree: &str,
        result: &Result<Option<String>, String>,
        fx: &mut Vec<Effect>,
    ) -> bool {
        let reading = matches!(
            &self.drawer.gate,
            Some(Gate::Reading { req: r, path }) if *r == req && path == worktree
        );
        if !reading {
            return false;
        }
        match result {
            Ok(profile) if !profile.as_deref().is_some_and(is_sealed) => {
                self.drawer.gate = Some(Gate::Allowed(worktree.to_string()));
                self.sync_drawer(fx);
            }
            Ok(_) => self.refuse_drawer(worktree, SEALED_REFUSAL.to_string(), fx),
            Err(why) => self.refuse_drawer(
                worktree,
                format!(
                    "Drawer: could not read this worktree's isolation profile ({why}); drawers run on the host, so it was not opened"
                ),
                fx,
            ),
        }
        true
    }

    /// Say why the drawer will not open, and close it.
    fn refuse_drawer(&mut self, worktree: &str, why: String, fx: &mut Vec<Effect>) {
        self.drawer.gate = None;
        self.drawer.focused = false;
        self.notify(Level::Warn, &why);
        let Some(group) = self.session.group_for_path(worktree) else {
            return;
        };
        if let Some(out) = self.run_op(SessionOp::SetDrawer {
            group,
            open: false,
            occupant: None,
        }) {
            self.finish(out, fx);
        }
    }

    /// Open a runtime pane for the drawer and size it for its dock.
    fn new_drawer_runtime(&mut self, slot: &Slot, session: Option<String>) -> Option<(u16, u16)> {
        self.panes.remove(&DRAWER_PANE);
        self.drawer.pane = Some(DRAWER_PANE);
        self.drawer.group = Some(slot.group);
        self.drawer.occupant = Some(slot.occupant.clone());
        self.drawer.session = session.clone();
        self.new_runtime(
            DRAWER_PANE,
            session,
            true,
            false,
            Some(slot.path.clone()),
            24,
            80,
        );
        let fit = self
            .layout()
            .drawer
            .map(|g| self.fit(g.content))
            .unwrap_or((24, 80));
        let rt = self.panes.get_mut(&DRAWER_PANE)?;
        rt.spawned = true;
        rt.label = occupant_label(&slot.occupant);
        rt.sent = Some(fit);
        rt.term.resize(fit.0, fit.1);
        self.damage.chrome = true;
        self.urgent = true;
        Some(fit)
    }

    /// Attach this client to the session the slot records.
    fn attach_drawer(&mut self, slot: &Slot, session: String, fx: &mut Vec<Effect>) {
        self.drop_drawer_runtime(fx);
        let attachment = DrawerAttachment {
            group: slot.group,
            worktree: slot.path.clone(),
            occupant: slot.occupant.clone(),
            session: session.clone(),
            visible: true,
        };
        let Some(fit) = self.new_drawer_runtime(slot, Some(session.clone())) else {
            return;
        };
        let client = self.session.client_id();
        self.session.attach_drawer_client(client, attachment);
        self.drawer.probing = true;
        self.push_drawer_attach(session, fit, fx);
    }

    fn push_drawer_attach(
        &mut self,
        session: String,
        (rows, cols): (u16, u16),
        fx: &mut Vec<Effect>,
    ) {
        let Some(term) = self.panes.get(&DRAWER_PANE).map(|p| p.term.clone()) else {
            return;
        };
        fx.push(Effect::Net(NetCmd::Attach {
            pane: DRAWER_PANE,
            term,
            session,
            interactive: true,
            rows,
            cols,
        }));
    }

    /// Start the program in a fresh daemon session.
    fn launch_drawer(&mut self, slot: &Slot, ticket: DrawerLaunch, fx: &mut Vec<Effect>) {
        let Some(tool) = occupant_tool(&ticket.occupant) else {
            self.session.abandon_drawer_launch(&ticket);
            self.notify(
                Level::Warn,
                &format!("Drawer: unknown occupant {}", ticket.occupant),
            );
            return;
        };
        let Some((rows, cols)) = self.new_drawer_runtime(slot, None) else {
            self.session.abandon_drawer_launch(&ticket);
            return;
        };
        self.drawer.next_token += 1;
        let token = self.drawer.next_token;
        self.drawer.launch = Some((token, ticket));
        fx.push(Effect::Net(NetCmd::OpenDrawer {
            token,
            worktree: slot.path.clone(),
            rows,
            cols,
            tool,
        }));
    }

    /// Let go of this client's pane: the attach ends, a launch still waiting is
    /// forgotten (its session, when the daemon reports it, is ended), and the
    /// recorded session stays where it is.
    pub(super) fn drop_drawer_runtime(&mut self, fx: &mut Vec<Effect>) {
        self.drawer.gate = None;
        if let Some((_, ticket)) = self.drawer.launch.take() {
            self.session.abandon_drawer_launch(&ticket);
        }
        let Some(pane) = self.drawer.pane.take() else {
            return;
        };
        if let Some(group) = self.drawer.group.take() {
            let client = self.session.client_id();
            self.session.detach_drawer_client(client, group);
        }
        self.drawer.occupant = None;
        self.drawer.session = None;
        self.drawer.focused = false;
        self.drawer.probing = false;
        self.panes.remove(&pane);
        fx.push(Effect::Net(NetCmd::Detach { pane }));
        self.damage.chrome = true;
        self.damage.switch = true;
        self.urgent = true;
    }

    // ---- what the driver reports ---------------------------------------------

    /// The daemon answered a launch. The session is recorded only for the
    /// current launch and only if the reducer's guards still accept it; any
    /// other session is one nobody wants, and is killed.
    pub(super) fn on_drawer_opened(
        &mut self,
        token: u64,
        result: Result<String, String>,
        fx: &mut Vec<Effect>,
    ) {
        let current = self.drawer.launch.as_ref().map(|(t, _)| *t) == Some(token);
        match result {
            Ok(session) if current => {
                let Some((_, ticket)) = self.drawer.launch.take() else {
                    return;
                };
                match self.session.finish_drawer_launch(&ticket, session.clone()) {
                    Ok(out) => {
                        self.drawer.session = Some(session.clone());
                        self.drawer.probing = false;
                        let fit = self
                            .panes
                            .get_mut(&DRAWER_PANE)
                            .map(|p| {
                                p.session = Some(session.clone());
                                p.sent.unwrap_or((24, 80))
                            })
                            .unwrap_or((24, 80));
                        self.push_drawer_attach(session, fit, fx);
                        self.finish(out, fx);
                    }
                    Err((error, _)) => {
                        // The reducer refused: the selection moved on while
                        // the daemon started it. The session is ours alone.
                        log::debug!("drawer launch discarded: {error}");
                        fx.push(Effect::Net(NetCmd::Kill { session }));
                        self.drop_drawer_runtime(fx);
                        self.sync_drawer(fx);
                    }
                }
            }
            // A launch nobody waits for any more: end what it started.
            Ok(session) => fx.push(Effect::Net(NetCmd::Kill { session })),
            Err(why) if current => {
                if let Some((_, ticket)) = self.drawer.launch.take() {
                    self.session.abandon_drawer_launch(&ticket);
                }
                if let Some(p) = self.panes.get_mut(&DRAWER_PANE) {
                    p.status = PaneStatus::Error(format!("open: {why}"));
                }
                self.damage.chrome = true;
                self.urgent = true;
            }
            Err(_) => {}
        }
    }

    /// The drawer pane's attach reported `status`.
    pub(super) fn on_drawer_status(&mut self, status: &PaneStatus, fx: &mut Vec<Effect>) {
        match status {
            PaneStatus::Attached { .. } => {
                self.drawer.probing = false;
                if let Some(session) = &self.drawer.session {
                    self.drawer.restored.remove(session);
                }
            }
            PaneStatus::Exited(_) | PaneStatus::Error(_) if self.drawer.probing => {
                let restored = self
                    .drawer
                    .session
                    .as_ref()
                    .is_some_and(|s| self.drawer.restored.contains(s));
                if restored {
                    self.on_restored_drawer_unavailable(fx)
                } else {
                    self.on_drawer_dead(fx)
                }
            }
            PaneStatus::Exited(_) => self.on_drawer_exited(fx),
            _ => {}
        }
    }

    /// Note the drawers a restored layout holds open (call before the first
    /// sync after a restore).
    pub(super) fn hold_restored_drawers(&mut self) {
        self.drawer.restored = self
            .session
            .model()
            .groups
            .iter()
            .filter(|g| g.drawer.open)
            .filter_map(|g| g.drawer.session.clone())
            .collect();
    }

    /// A restored drawer's session could not be attached: hide the drawer. The
    /// slot keeps the session, so nothing is launched or ended until the person
    /// opens the drawer again.
    fn on_restored_drawer_unavailable(&mut self, fx: &mut Vec<Effect>) {
        let group = self.drawer.group;
        self.drop_drawer_runtime(fx);
        self.notify(
            Level::Warn,
            "Drawer: its saved session could not be attached; it was closed",
        );
        let Some(group) = group else {
            return;
        };
        if let Some(out) = self.run_op(SessionOp::SetDrawer {
            group,
            open: false,
            occupant: None,
        }) {
            self.finish(out, fx);
        }
    }

    /// The session the slot recorded is gone (the daemon restarted, or it was
    /// reaped while this window was away): forget it and launch a new one.
    fn on_drawer_dead(&mut self, fx: &mut Vec<Effect>) {
        let (group, session) = (self.drawer.group, self.drawer.session.clone());
        self.drop_drawer_runtime(fx);
        let (Some(group), Some(session)) = (group, session) else {
            return;
        };
        match self.session.drawer_session_exited(group, &session) {
            Ok(Some(out)) => self.finish(out, fx),
            Ok(None) => self.sync_drawer(fx),
            Err(error) => self.session_error(error),
        }
    }

    /// The drawer's program ended (the manager's `q`): clear the slot's session
    /// if it is still the one that ended, and hide the drawer, as the TUI does.
    pub(super) fn on_drawer_exited(&mut self, fx: &mut Vec<Effect>) {
        let (group, session) = (self.drawer.group, self.drawer.session.clone());
        self.drop_drawer_runtime(fx);
        let (Some(group), Some(session)) = (group, session) else {
            return;
        };
        // Hide first: clearing the session of a drawer that is still open
        // would have the next sync launch a replacement.
        if let Some(out) = self.run_op(SessionOp::SetDrawer {
            group,
            open: false,
            occupant: None,
        }) {
            self.finish(out, fx);
        }
        match self.session.drawer_session_exited(group, &session) {
            Ok(Some(out)) => self.finish(out, fx),
            Ok(None) => {}
            Err(error) => self.session_error(error),
        }
    }
}
