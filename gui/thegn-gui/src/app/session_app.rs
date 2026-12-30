//! The app's side of the session model: every tab, pane and group change is a
//! [`SessionOp`] sent through the [`SessionHost`](super::session::SessionHost);
//! this file turns actions into ops (resolving ids and geometry on the way)
//! and turns what comes back into panes, attaches and detaches.
//!
//! `App::tabs` and `App::active` are a *projection* of the model seen through
//! this client's view ([`App::project`]): nothing writes them, so they cannot
//! disagree with the model.
//!
//! What comes back from the authority is split by who may act:
//!
//! - **View effects** only repaint.
//! - **Authority effects** are executed here because this client is its own
//!   authority ([`LocalAuthority`](super::session::LocalAuthority)): `Spawn`
//!   opens or attaches a pane's session, `Release` ends the pane's attach, and
//!   `Persist*` schedules a save. A client of a daemon-owned session would not
//!   be handed these.
//! - Closing a pane **detaches**: the GUI never ends a process by closing a
//!   view of it (killing is its own, explicit action), whatever mode the
//!   reducer's `Release` carries.
//!
//! A client attaches what it shows: a pane of the shown tab is attached even
//! when the model's own spawn plan (which follows the shared active pointers,
//! and an independent view does not move those) did not ask for it.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use thegn_gfx::pacing::Instant;
use thegn_ui_core::PaneId;
use thegn_ui_core::center::{CenterTree, Dir, Grow, Move, neighbor};
use thegn_ui_core::session::{
    AuthorityEffect, GroupId, GroupKind, Navigate, OpError, PaneSlot, ReleaseMode, SessionOp,
    TabId, smart_split_dir,
};
use thegn_ui_core::{Rect as CellRect, session};

use super::session::{
    LAYOUT_PRESETS, NextIds, Outcome, TERMINALS, client_slots, import_tree, preset_tree, terminals,
    terminals_group, worktree_group,
};
use super::{App, Effect, Focus, Tab};
use crate::model::{self, RowKey};
use crate::net::{NetCmd, OpenKind, ToolKind};

/// How long after a structural change the session is saved (changes that
/// arrive in a burst are one save).
pub const PERSIST_DEBOUNCE: Duration = Duration::from_millis(600);

/// What a client-created pane is: `(interactive, owned)`.
pub(super) type Intent = (bool, bool);

impl App {
    // ---- the projection ------------------------------------------------------

    /// Rebuild `tabs` and `active` from the model and this client's view.
    pub(super) fn project(&mut self) {
        let (tabs, active) = self.session.project();
        self.tabs = tabs
            .into_iter()
            .map(|t| Tab {
                id: Some(t.id),
                tree: t.tree,
                focus: t.focus,
            })
            .collect();
        self.active = active;
        if let Some(pane) = self.tui_pane() {
            // TUI mode's pane is this window's own: outside the shared model.
            self.tabs.push(Tab {
                id: None,
                tree: CenterTree::single(pane),
                focus: pane,
            });
            self.active = self.tabs.len() - 1;
        }
        self.enforce_sync_scope();
    }

    /// Everything after an outcome: panes for the model's panes (and none for
    /// the ones it dropped), attaches for what is shown, repaint, save.
    pub(super) fn finish(&mut self, out: Outcome, fx: &mut Vec<Effect>) {
        let model = self.session.model();
        let model_pins: Vec<PaneId> = model.pins.iter().map(|pin| pin.pane).collect();
        let strip_visible = model.pin_strip_visible;
        let strip_ratio = model.pin_strip_ratio;
        self.session
            .pin_strip_mut()
            .sync_model(model_pins, strip_visible, strip_ratio);
        if self
            .focused_pin
            .is_some_and(|fp| !self.session.pin_strip().panes.contains(&fp.pane))
        {
            self.focused_pin = None;
        }

        self.sync_runtimes(fx);
        self.project();
        if let Some(g) = self
            .session
            .group()
            .filter(|g| g.kind != GroupKind::Terminal)
        {
            self.region_return = Some(g.id);
        }
        if self.tabs.is_empty() {
            self.focus = Focus::Sidebar;
        }
        let planned: Vec<PaneId> = out
            .authority
            .iter()
            .filter_map(|e| match e {
                AuthorityEffect::Spawn { pane, .. } => Some(*pane),
                _ => None,
            })
            .collect();
        // A drawer release follows the reducer's owner policy. Closing the
        // worktree kills the process; parking it drops this client's ownership
        // while leaving the shared PTY available to another attachment.
        for effect in &out.authority {
            if let AuthorityEffect::ReleaseDrawer {
                session,
                mode: ReleaseMode::Kill,
                ..
            } = effect
            {
                fx.push(Effect::Net(NetCmd::Kill {
                    session: session.clone(),
                }));
            }
        }
        let mut wanted = self.session.shown_panes();
        wanted.extend(planned);
        self.materialize(&wanted, fx);
        self.sync_drawer(fx);
        self.damage.switch = true;
        self.urgent = true;
        // A structural change that must be saved now is; any other change, and
        // a view change (a tab switch), is saved once things go quiet.
        if out.persist() == Some(true) {
            self.persist_now = true;
        } else {
            self.schedule_persist();
        }
    }

    pub(super) fn schedule_persist(&mut self) {
        if self.persist_due.is_none() {
            self.persist_due = Some(self.now + PERSIST_DEBOUNCE);
        }
    }

    /// Say why an op was refused.
    pub(super) fn session_error(&mut self, e: OpError) {
        self.notice = Some(match e {
            OpError::PaneLimit { .. } => {
                format!("a tab holds at most {} panes", session::MAX_PANES_PER_TAB)
            }
            other => format!("not done: {other}"),
        });
        self.damage.statusbar = true;
        self.urgent = true;
    }

    /// Send `op`; on success fold in the outcome, on refusal say why.
    pub(super) fn run_op(&mut self, op: SessionOp) -> Option<Outcome> {
        match self.session.submit(op) {
            Ok(out) => Some(out),
            Err(e) => {
                self.session_error(e);
                None
            }
        }
    }

    // ---- runtimes ------------------------------------------------------------

    /// One runtime pane per model pane; none for a pane the model dropped
    /// (its attach ends).
    fn sync_runtimes(&mut self, fx: &mut Vec<Effect>) {
        let mut want: HashMap<PaneId, (Option<String>, Option<String>)> = HashMap::new();
        for g in &self.session.model().groups {
            let wt = (g.kind != GroupKind::Terminal).then(|| g.path.clone());
            for t in &g.tabs {
                for (p, slot) in &t.panes {
                    want.insert(*p, (wt.clone(), slot.session.clone()));
                }
            }
        }
        for pin in &self.session.model().pins {
            want.insert(pin.pane, (None, pin.slot.session.clone()));
        }
        let tui = self.tui_pane();
        let drawer = self.drawer.pane;
        let gone: Vec<PaneId> = self
            .panes
            .keys()
            .copied()
            .filter(|p| Some(*p) != tui && Some(*p) != drawer && !want.contains_key(p))
            .collect();
        for p in gone {
            // Always said, attached or not: ending an attach that never began
            // is a no-op for a driver, and a pane never silently vanishes.
            self.panes.remove(&p);
            self.intents.remove(&p);
            fx.push(Effect::Net(NetCmd::Detach { pane: p }));
        }
        for (p, (wt, session)) in want {
            match self.panes.get_mut(&p) {
                Some(rt) => {
                    if rt.worktree.is_none() {
                        rt.worktree = wt;
                    }
                    if rt.session.is_none() {
                        rt.session = session;
                    }
                }
                None => {
                    let (interactive, owned) = self
                        .intents
                        .remove(&p)
                        .unwrap_or((session.is_none(), session.is_none()));
                    // A listed session starts at its own size (an observer draws
                    // the PTY's grid, not a guess).
                    let (rows, cols) = session
                        .as_ref()
                        .and_then(|s| self.sessions.iter().find(|i| &i.id == s))
                        .filter(|i| i.rows > 0 && i.cols > 0)
                        .map_or((24, 80), |i| (i.rows, i.cols));
                    self.new_runtime(p, session, interactive, owned, wt, rows, cols);
                }
            }
        }
    }

    /// Attach the panes in `wanted` that are not attached yet.
    fn materialize(&mut self, wanted: &[PaneId], fx: &mut Vec<Effect>) {
        for p in wanted {
            if self.panes.get(p).is_some_and(|rt| !rt.spawned) {
                self.spawn_pane(*p, fx);
            }
        }
    }

    /// Open (no session yet) or attach (one is known) `pane`'s session.
    fn spawn_pane(&mut self, pane: PaneId, fx: &mut Vec<Effect>) {
        let (slot, worktree) = if let Some((group, tab)) = self.session.model().pane(pane) {
            let Some(slot) = tab.panes.get(&pane).cloned() else {
                return;
            };
            (
                slot,
                (group.kind != GroupKind::Terminal).then(|| group.path.clone()),
            )
        } else if let Some(pin) = self
            .session
            .model()
            .pins
            .iter()
            .find(|pin| pin.pane == pane)
        {
            (pin.slot.clone(), None)
        } else {
            return;
        };
        let fit = self.content_of(pane).map(|c| self.fit(c));
        let info = slot
            .session
            .as_ref()
            .and_then(|s| self.sessions.iter().find(|i| &i.id == s))
            .cloned();
        let Some(rt) = self.panes.get_mut(&pane) else {
            return;
        };
        rt.spawned = true;
        let term = rt.term.clone();
        match slot.session {
            Some(session) => {
                let (rows, cols) = if rt.interactive {
                    let f = fit
                        .or_else(|| info.as_ref().map(|i| (i.rows, i.cols)))
                        .unwrap_or((24, 80));
                    rt.sent = Some(f);
                    term.resize(f.0, f.1);
                    f
                } else {
                    info.filter(|i| i.rows > 0 && i.cols > 0)
                        .map_or((24, 80), |i| (i.rows, i.cols))
                };
                fx.push(Effect::Net(NetCmd::Attach {
                    pane,
                    term,
                    session,
                    interactive: rt.interactive,
                    rows,
                    cols,
                }));
            }
            None => {
                let (rows, cols) = fit.unwrap_or((24, 80));
                rt.sent = Some((rows, cols));
                term.resize(rows, cols);
                let kind = slot
                    .tool
                    .as_deref()
                    .and_then(ToolKind::from_name)
                    .map_or(OpenKind::Shell, OpenKind::Tool);
                fx.push(Effect::Net(NetCmd::Open {
                    pane,
                    term,
                    worktree,
                    rows,
                    cols,
                    kind,
                }));
            }
        }
    }

    /// Remove a pin through the authority and end its process once. A pin
    /// whose Open is still pending is reaped when its stable pane id replies.
    pub(super) fn unpin(&mut self, pane: PaneId, fx: &mut Vec<Effect>) {
        let session = self
            .session
            .model()
            .pins
            .iter()
            .find(|pin| pin.pane == pane)
            .and_then(|pin| pin.slot.session.clone());
        let awaiting_open =
            session.is_none() && self.panes.get(&pane).is_some_and(|runtime| runtime.spawned);
        if let Some(out) = self.run_op(SessionOp::UnpinPane { pane }) {
            if awaiting_open {
                self.pending_pin_kills.insert(pane);
            }
            self.finish(out, fx);
            if let Some(session) = session {
                fx.push(Effect::Net(NetCmd::Kill { session }));
            }
        }
    }

    // ---- creating ------------------------------------------------------------

    /// The one-pane group for a worktree (or the terminals), built with `ids`.
    fn make_group(&self, worktree: Option<&str>, ids: NextIds, slot: PaneSlot) -> session::Group {
        match worktree {
            Some(path) => {
                let info = self.worktrees.iter().find(|w| w.path == path);
                let home = info.is_some_and(|w| w.branch == "main" || w.branch == "master");
                worktree_group(
                    ids,
                    path,
                    info.map_or("", |w| w.repo_root.as_str()),
                    home,
                    slot,
                )
            }
            None => terminals(ids, TERMINALS, slot),
        }
    }

    /// A new tab in `worktree`'s group (made when there is none), holding one
    /// pane backed by `slot`, shown. A slot that names a session is attached
    /// (observer unless `interactive`); one that does not opens a new shell.
    pub(super) fn add_tab(
        &mut self,
        worktree: Option<String>,
        slot: PaneSlot,
        interactive: bool,
        fx: &mut Vec<Effect>,
    ) -> Option<PaneId> {
        let named = slot.session.is_some();
        let group = match worktree.as_deref() {
            Some(w) => self.session.group_for_path(w),
            None => terminals_group(self.session.model()),
        };
        let made: Result<(GroupId, u32, u32, Outcome), OpError> = (|| match (group, named) {
            (Some(g), false) => {
                let (tab, pane) = (self.session.mint_tab()?, self.session.mint_pane()?);
                let out = self.session.submit(SessionOp::AddTab {
                    group: g,
                    tab,
                    pane,
                    title: None,
                    slot,
                })?;
                Ok((g, out.real(tab), out.real(pane), out))
            }
            (Some(g), true) => {
                let ids = self.session.next_ids();
                let out = self.session.author(SessionOp::AddTab {
                    group: g,
                    tab: ids.tab,
                    pane: ids.pane,
                    title: None,
                    slot,
                })?;
                Ok((g, ids.tab, ids.pane, out))
            }
            (None, false) => {
                let ids = NextIds {
                    group: self.session.mint_group()?,
                    tab: self.session.mint_tab()?,
                    pane: self.session.mint_pane()?,
                };
                let group = self.make_group(worktree.as_deref(), ids, slot);
                let out = self.session.submit(SessionOp::AddGroup {
                    group,
                    activate: true,
                })?;
                Ok((
                    out.real(ids.group),
                    out.real(ids.tab),
                    out.real(ids.pane),
                    out,
                ))
            }
            (None, true) => {
                let ids = self.session.next_ids();
                let group = self.make_group(worktree.as_deref(), ids, slot);
                let out = self.session.author(SessionOp::AddGroup {
                    group,
                    activate: true,
                })?;
                Ok((ids.group, ids.tab, ids.pane, out))
            }
        })();
        match made {
            Ok((group, tab, pane, out)) => {
                self.intents.insert(pane, (interactive || !named, !named));
                self.session.navigate(Navigate::Tab { group, tab });
                self.focus = Focus::Center;
                self.finish(out, fx);
                Some(pane)
            }
            Err(e) => {
                self.session_error(e);
                None
            }
        }
    }

    /// Open a fresh shell (owned, interactive): in a new tab, or split beside
    /// the focused pane.
    pub(super) fn open_shell(
        &mut self,
        worktree: Option<String>,
        split: Option<Dir>,
        fx: &mut Vec<Effect>,
    ) {
        let beside = split.zip(self.tab().filter(|t| t.id.is_some()).map(|t| t.focus));
        let Some((dir, pane)) = beside else {
            self.add_tab(worktree, PaneSlot::default(), true, fx);
            return;
        };
        let new = match self.session.mint_pane() {
            Ok(p) => p,
            Err(e) => return self.session_error(e),
        };
        let Some(out) = self.run_op(SessionOp::SplitPane {
            pane,
            dir,
            new,
            slot: PaneSlot::default(),
        }) else {
            return;
        };
        let new = out.real(new);
        self.intents.insert(new, (true, true));
        self.session.navigate(Navigate::ClickPane(new));
        self.focus = Focus::Center;
        self.finish(out, fx);
    }

    /// A tool tab (lazygit, the editor) in the shown worktree.
    pub(super) fn open_tool(&mut self, tool: ToolKind, fx: &mut Vec<Effect>) {
        let worktree = self
            .focused()
            .and_then(|p| p.worktree.clone())
            .or_else(|| self.panel_worktree());
        let slot = PaneSlot {
            tool: Some(tool.name().to_string()),
            ..PaneSlot::default()
        };
        self.add_tab(worktree, slot, true, fx);
    }

    /// Attach a listed session (observer unless `interactive`), or switch to
    /// the tab already showing it.
    pub(super) fn attach(&mut self, session: &str, interactive: bool, fx: &mut Vec<Effect>) {
        if self.tui_active() {
            self.notice = Some("TUI mode is on: leave it to attach another session".into());
            self.damage.statusbar = true;
            return;
        }
        let shown = self
            .session
            .model()
            .groups
            .iter()
            .flat_map(|g| g.tabs.iter())
            .find_map(|t| {
                t.panes
                    .iter()
                    .find(|(_, s)| s.session.as_deref() == Some(session))
                    .map(|(p, _)| *p)
            });
        if let Some(pane) = shown {
            self.session.navigate(Navigate::KeyboardPane(pane));
            self.focus = Focus::Center;
            self.finish(Outcome::default(), fx);
            return;
        }
        let info = self.sessions.iter().find(|s| s.id == session).cloned();
        let paths: Vec<&str> = self.worktrees.iter().map(|w| w.path.as_str()).collect();
        let worktree = info.as_ref().and_then(|i| {
            model::owner(i, &paths)
                .map(str::to_string)
                .or_else(|| i.worktree.clone())
        });
        let slot = PaneSlot {
            session: Some(session.to_string()),
            ..PaneSlot::default()
        };
        self.add_tab(worktree, slot, interactive, fx);
    }

    // ---- closing and moving --------------------------------------------------

    /// Close `pane`: the pane, or its tab when it is the tab's only one.
    pub(super) fn close_pane(&mut self, pane: PaneId, fx: &mut Vec<Effect>) {
        let Some((_, tab)) = self.session.model().pane(pane) else {
            return;
        };
        let op = if tab.panes.len() > 1 {
            Some(SessionOp::ClosePane { pane })
        } else {
            self.session.close_tab_op(tab.id)
        };
        if let Some(out) = op.and_then(|op| self.run_op(op)) {
            self.finish(out, fx);
        }
    }

    /// Close the focused pane of the focused tab ("close", the smart one).
    pub(super) fn close_focused(&mut self, fx: &mut Vec<Effect>) {
        if let Some(out) = self
            .session
            .close_focused_op()
            .and_then(|op| self.run_op(op))
        {
            self.finish(out, fx);
        }
    }

    /// Close tab `i` of the shown group (its group when it is the last).
    pub(super) fn close_tab(&mut self, i: usize, fx: &mut Vec<Effect>) {
        let Some(id) = self.tabs.get(i).and_then(|t| t.id) else {
            return;
        };
        // The tab beside it takes over, as a tab bar does.
        let next = self
            .tabs
            .get(i + 1)
            .or_else(|| i.checked_sub(1).and_then(|j| self.tabs.get(j)))
            .and_then(|t| t.id);
        let group = self.session.view().group;
        let Some(out) = self.session.close_tab_op(id).and_then(|op| self.run_op(op)) else {
            return;
        };
        if let (Some(group), Some(tab)) = (group, next) {
            self.session.navigate(Navigate::Tab { group, tab });
        }
        if self.session.model().groups.is_empty() {
            self.focus = Focus::Sidebar;
        }
        self.finish(out, fx);
    }

    /// Show tab `i` of the shown group.
    pub(super) fn switch_tab(&mut self, i: usize) {
        let (Some(id), Some(group)) = (
            self.tabs.get(i).and_then(|t| t.id),
            self.session.view().group,
        ) else {
            return;
        };
        if i != self.active {
            self.clear_focused_pin();
            self.session.navigate(Navigate::Tab { group, tab: id });
            self.project();
            self.damage.switch = true;
            self.urgent = true;
            self.schedule_persist();
        }
    }

    /// Put keyboard focus on `id` (a click, or a header's button).
    pub(super) fn focus_pane(&mut self, id: PaneId) {
        // Visible in the layout the keyboard would give it: a window showing
        // one zone at a time puts the panes on screen only once they have it.
        let layout = self.layout_for(Focus::Center);
        let visible = layout.all_panes().any(|pane| pane.id == id);
        if !visible {
            return;
        }
        if self.drawer.pane == Some(id) {
            // The drawer is not a leaf of any tab: the keyboard goes to it
            // through `input_target_id`.
            if !self.drawer.focused || self.focus != Focus::Center {
                self.drawer.focused = true;
                self.focus = Focus::Center;
                self.input_chrome();
            }
            return;
        }
        // Any other pane takes the keyboard back from the drawer.
        if self.drawer.focused {
            self.drawer.focused = false;
            self.input_chrome();
        }
        if layout.pin_panes.iter().any(|pane| pane.id == id) {
            // A pin is not a leaf of any tab, so the model cannot focus it:
            // this client's keyboard goes to it through `input_target_id`.
            self.session.pin_strip_mut().select(id);
            if self.input_target_id() != Some(id) || self.focus != Focus::Center {
                self.set_focused_pin(id);
                self.focus = Focus::Center;
                self.input_chrome();
            }
            return;
        }
        if self.tab().is_some_and(|t| t.focus != id)
            || self.focus != Focus::Center
            || self.input_target_id() != Some(id)
        {
            self.clear_focused_pin();
            self.session.navigate(Navigate::ClickPane(id));
            self.project();
            self.focus = Focus::Center;
            self.input_chrome();
        }
    }

    /// Restore center focus only to a pane currently rendered by the layout.
    /// A pin hidden with the strip must never become a keyboard or input target.
    pub(super) fn focus_visible_pane(&mut self, fx: &mut Vec<Effect>) {
        // The layout the panes would have with the keyboard on them: in a
        // window showing one zone at a time, the zone on screen now (the
        // sidebar, say) is not where the panes are.
        let layout = self.layout_for(Focus::Center);
        let visible: Vec<PaneId> = layout.all_panes().map(|pane| pane.id).collect();
        let Some(id) = self
            .input_target_id()
            .filter(|id| visible.contains(id))
            .or_else(|| visible.first().copied())
        else {
            self.focus = Focus::Sidebar;
            self.input_chrome();
            return;
        };
        self.focus_pane(id);
        let wanted = self.session.shown_panes();
        self.materialize(&wanted, fx);
    }

    /// Focus a pin, including one restored from an inactive tab, and attach
    /// every pane needed by the newly shown tab.
    pub(super) fn focus_pin(&mut self, id: PaneId, fx: &mut Vec<Effect>) {
        self.focus_pane(id);
        let wanted = self.session.shown_panes();
        self.materialize(&wanted, fx);
    }

    /// The panes of the shown tab as cell rects (for directional moves).
    fn pane_cells(&self) -> Vec<(PaneId, CellRect)> {
        let layout = self.layout();
        layout
            .panes
            .iter()
            .chain(&layout.pin_panes)
            .map(|p| {
                let r = p.outer;
                (
                    p.id,
                    CellRect {
                        x: r.x as usize,
                        y: r.y as usize,
                        cols: r.w as usize,
                        rows: r.h as usize,
                    },
                )
            })
            .collect()
    }

    /// Focus the pane in direction `m`.
    pub(super) fn move_focus(&mut self, m: Move) {
        let Some(from) = self.input_target_id() else {
            return;
        };
        let mut cells = self.pane_cells();
        // The drawer takes part in directional moves (down into it, up out of
        // it) but not in `pane_cells`, which swaps and resizes also read.
        if let Some(d) = self.layout().drawer {
            let r = d.outer;
            cells.push((
                d.id,
                CellRect {
                    x: r.x as usize,
                    y: r.y as usize,
                    cols: r.w as usize,
                    rows: r.h as usize,
                },
            ));
        }
        let pins = &self.session.pin_strip().panes;
        // From a pin, a direction key walks the strip first: the centre panes
        // sit under the whole strip, so by distance alone they would always
        // be nearer than the pin beside this one.
        let target = if pins.contains(&from) {
            let strip: Vec<_> = cells
                .iter()
                .copied()
                .filter(|(id, _)| pins.contains(id))
                .collect();
            neighbor(&strip, from, m).or_else(|| neighbor(&cells, from, m))
        } else {
            neighbor(&cells, from, m)
        };
        if let Some(n) = target {
            if self.drawer.pane == Some(n) {
                // Not a tab leaf either: only this client's keyboard moves.
                self.drawer.focused = true;
            } else if self.session.pin_strip().panes.contains(&n) {
                // A pin is not a tab leaf (see `focus_pane`).
                self.drawer.focused = false;
                self.session.pin_strip_mut().select(n);
                self.set_focused_pin(n);
            } else {
                self.drawer.focused = false;
                self.clear_focused_pin();
                self.session.navigate(Navigate::KeyboardPane(n));
                self.project();
            }
            self.focus = Focus::Center;
            self.input_chrome();
        }
    }

    /// Grow the focused pane one step toward `m`.
    pub(super) fn resize_pane(&mut self, m: Move, fx: &mut Vec<Effect>) {
        let Some(pane) = self.tab().filter(|t| t.id.is_some()).map(|t| t.focus) else {
            return;
        };
        if let Some(out) = self.run_op(SessionOp::ResizePane {
            pane,
            dir: m,
            drag: false,
        }) {
            self.finish(out, fx);
            self.geometry();
        }
    }

    /// Swap the focused pane with its neighbour toward `m` (focus stays put).
    pub(super) fn swap_pane(&mut self, m: Move, fx: &mut Vec<Effect>) {
        let Some(a) = self.tab().filter(|t| t.id.is_some()).map(|t| t.focus) else {
            return;
        };
        let Some(b) = neighbor(&self.pane_cells(), a, m) else {
            return;
        };
        if let Some(out) = self.run_op(SessionOp::SwapPanes { a, b }) {
            self.finish(out, fx);
            self.geometry();
        }
    }

    /// Say why a rearrangement did nothing (the TUI's statusbar hint).
    fn rearrange_notice(&mut self, text: &str) {
        self.notice = Some(text.into());
        self.damage.statusbar = true;
        self.urgent = true;
    }

    /// Say why a rearrangement was refused, in the TUI's words and never with
    /// an internal id. `none` is what the TUI says when there is nowhere for
    /// the pane to go (a tab's only pane, an edge of the tab strip).
    fn rearrange_refused(&mut self, e: OpError, none: &str) {
        let text = match e {
            OpError::LastPane { .. } | OpError::NoEffect(_) => none.to_string(),
            OpError::TabLimit { .. } => {
                format!(
                    "a worktree holds at most {} tabs",
                    session::MAX_TABS_PER_GROUP
                )
            }
            OpError::PaneLimit { .. } => {
                format!("a tab holds at most {} panes", session::MAX_PANES_PER_TAB)
            }
            other => return self.session_error(other),
        };
        self.rearrange_notice(&text);
    }

    /// Send a rearranging `op`; on refusal say why (see `rearrange_refused`).
    fn run_rearrange(&mut self, op: SessionOp, none: &str) -> Option<Outcome> {
        match self.session.submit(op) {
            Ok(out) => Some(out),
            Err(e) => {
                self.rearrange_refused(e, none);
                None
            }
        }
    }

    /// The shown tab and its focused pane, when the pane can be rearranged:
    /// not the TUI-mode window (outside the model) and not a pin (a pin is
    /// not a leaf of any tab).
    fn rearrangeable_pane(&mut self) -> Option<(TabId, PaneId)> {
        let found = self.tab().and_then(|t| t.id.map(|id| (id, t.focus)));
        if found.is_some() && self.focused_pin_id().is_some() {
            self.rearrange_notice("A pinned pane is not in a tab: unpin it first");
            return None;
        }
        found
    }

    /// Move the shown tab one place left or right in its group, without
    /// wrapping (the TUI's move-tab-left / move-tab-right). Which tab is
    /// shown does not change.
    pub(super) fn move_tab(&mut self, right: bool, fx: &mut Vec<Effect>) {
        let Some(tab) = self.tabs.get(self.active).and_then(|t| t.id) else {
            return;
        };
        let Some(group) = self.session.group() else {
            return;
        };
        let Some(from) = group.tabs.iter().position(|t| t.id == tab) else {
            return;
        };
        // The tab goes in front of the tab two places on (right) or in front
        // of its left neighbour (left), by id, so a reorder by another client
        // in the meantime cannot make it jump somewhere else. At an edge of
        // the strip there is nothing to do and nothing is sent.
        let before = if right {
            if from + 1 >= group.tabs.len() {
                return;
            }
            group.tabs.get(from + 2).map(|t| t.id)
        } else {
            match from.checked_sub(1).and_then(|i| group.tabs.get(i)) {
                Some(left) => Some(left.id),
                None => return,
            }
        };
        if let Some(out) = self.run_op(SessionOp::MoveTab { tab, before }) {
            self.finish(out, fx);
        }
    }

    /// Move the focused pane into a new tab right after its own, and show it
    /// (the TUI's break-pane-to-tab). A tab's only pane stays where it is.
    pub(super) fn break_pane_to_tab(&mut self, fx: &mut Vec<Effect>) {
        let Some((source, pane)) = self.rearrangeable_pane() else {
            return;
        };
        let new = match self.session.mint_tab() {
            Ok(tab) => tab,
            Err(e) => return self.session_error(e),
        };
        let Some(out) = self.run_rearrange(
            SessionOp::BreakPaneToTab { pane, tab: new },
            "Pane is the tab's only pane — nothing to break out",
        ) else {
            return;
        };
        // The new tab has no zoom of its own to reset; the source goes back to
        // tiled, as the TUI does.
        self.session.reset_zoom(source);
        self.session.navigate(Navigate::ClickPane(pane));
        self.focus = Focus::Center;
        self.finish(out, fx);
    }

    /// Move the focused pane into the tab before or after its own, beside
    /// that tab's focused pane, and show it there (the TUI's
    /// move-pane-to-prev-tab / move-pane-to-next-tab). No wrap.
    pub(super) fn move_pane_to_adjacent_tab(&mut self, next: bool, fx: &mut Vec<Effect>) {
        let Some((source, pane)) = self.rearrangeable_pane() else {
            return;
        };
        let dest = self.session.group().and_then(|g| {
            let at = g.tabs.iter().position(|t| t.id == source)?;
            let to = match next {
                true => at.checked_add(1),
                false => at.checked_sub(1),
            }?;
            g.tabs.get(to).map(|t| t.id)
        });
        let Some(dest) = dest else {
            self.rearrange_notice("No tab there to move the pane to");
            return;
        };
        let Some(out) = self.run_rearrange(
            SessionOp::MovePaneToTab { pane, tab: dest },
            "No tab there to move the pane to",
        ) else {
            return;
        };
        self.session.reset_zoom(source);
        self.session.reset_zoom(dest);
        self.session.navigate(Navigate::ClickPane(pane));
        self.focus = Focus::Center;
        self.finish(out, fx);
    }

    /// Step the focused tab's zoom: tiled, the focused pane alone, the pane
    /// with the sidebar and panel away too.
    pub(super) fn zoom(&mut self) {
        let Some(grow) = self.session.cycle_zoom() else {
            return;
        };
        self.notice = Some(
            match grow {
                Grow::Tiled => "zoom off",
                Grow::Maximized => "zoom: the focused pane fills the center",
                Grow::Fullscreen => "zoom: the focused pane fills the window",
            }
            .into(),
        );
        self.project();
        self.geometry();
        self.damage.statusbar = true;
        self.schedule_persist();
    }

    /// Split the focused pane along its longer side.
    pub(super) fn new_pane(&mut self, fx: &mut Vec<Effect>) {
        let Some(tab) = self.tab().filter(|t| t.id.is_some()) else {
            return;
        };
        let pane = tab.focus;
        let (rows, cols) = self.content_of(pane).map_or((24, 80), |c| self.fit(c));
        let dir = smart_split_dir(usize::from(cols), usize::from(rows));
        let wt = self
            .focused()
            .and_then(|p| p.worktree.clone())
            .or_else(|| self.panel_worktree());
        self.open_shell(wt, Some(dir), fx);
    }

    // ---- worktrees, projects, attention --------------------------------------

    fn worktree_rows(&self) -> Vec<(usize, String)> {
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match &r.key {
                RowKey::Worktree(p) => Some((i, p.clone())),
                _ => None,
            })
            .collect()
    }

    /// Show worktree `path`: the panel follows it, and its tabs are shown when
    /// it has any.
    pub(super) fn show_worktree(&mut self, path: &str, fx: &mut Vec<Effect>) {
        self.select(RowKey::Worktree(path.to_string()), fx);
        if let Some(group) = self.session.group_for_path(path) {
            self.session.navigate(Navigate::Group(group));
            self.focus = Focus::Center;
            self.finish(Outcome::default(), fx);
        }
    }

    /// The next (or previous) worktree in the sidebar's order, wrapping.
    pub(super) fn step_worktree(&mut self, forward: bool, fx: &mut Vec<Effect>) {
        let rows = self.worktree_rows();
        if rows.is_empty() {
            return;
        }
        let here = self.panel_worktree();
        let at = rows.iter().position(|(_, p)| Some(p) == here.as_ref());
        let n = rows.len();
        let next = match (at, forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => 0,
            (None, false) => n - 1,
        };
        let path = rows[next].1.clone();
        self.show_worktree(&path, fx);
    }

    /// Show the worktree at 1-based slot `n` of the sidebar's visible order; out of range is a no-op.
    pub(super) fn summon_worktree(&mut self, n: u8, fx: &mut Vec<Effect>) {
        let Some((_, path)) = n
            .checked_sub(1)
            .and_then(|i| self.worktree_rows().get(i as usize).cloned())
        else {
            return;
        };
        self.show_worktree(&path, fx);
    }

    /// Go to the project at 1-based slot `n` of the sidebar's visible repo rows; out of range is a
    /// no-op. Counting includes collapsed repos, matching the visible project order.
    pub(super) fn summon_project(&mut self, n: u8, fx: &mut Vec<Effect>) {
        let Some(root) = n
            .checked_sub(1)
            .and_then(|i| {
                self.rows
                    .iter()
                    .filter_map(|row| match &row.key {
                        RowKey::Repo(root) => Some(root),
                        _ => None,
                    })
                    .nth(i as usize)
            })
            .cloned()
        else {
            return;
        };
        self.dispatch(super::UiAction::GoProject(root), fx);
    }

    /// Focus the pin at 1-based slot `n` in the shared pin strip; out of range is a no-op.
    pub(super) fn summon_pin(&mut self, n: u8, fx: &mut Vec<Effect>) {
        let Some(id) = n
            .checked_sub(1)
            .and_then(|i| self.session.pin_strip().panes.get(i as usize).copied())
        else {
            return;
        };
        if !self.session.model().pin_strip_visible
            && let Some(out) = self.run_op(SessionOp::TogglePinStrip)
        {
            self.finish(out, fx);
        }
        self.session.pin_strip_mut().select(id);
        self.focus_pin(id, fx);
    }

    /// The first worktree of the next (or previous) project, wrapping.
    pub(super) fn step_project(&mut self, forward: bool, fx: &mut Vec<Effect>) {
        let mut projects: Vec<(String, String)> = Vec::new();
        let mut current_root = None;
        for r in &self.rows {
            match &r.key {
                RowKey::Repo(root) => current_root = Some(root.clone()),
                RowKey::Worktree(p) => {
                    if let Some(root) = &current_root
                        && projects.last().is_none_or(|(r, _)| r != root)
                    {
                        projects.push((root.clone(), p.clone()));
                    }
                }
                _ => {}
            }
        }
        if projects.is_empty() {
            return;
        }
        let here = self.panel_worktree().and_then(|w| {
            self.worktrees
                .iter()
                .find(|i| i.path == w)
                .map(|i| i.repo_root.clone())
        });
        let at = projects
            .iter()
            .position(|(root, _)| Some(root) == here.as_ref());
        let n = projects.len();
        let next = match (at, forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => 0,
            (None, false) => n - 1,
        };
        let path = projects[next].1.clone();
        self.show_worktree(&path, fx);
    }

    /// Go to the next pane that rang while out of sight, searching from the
    /// shown group onward.
    pub(super) fn attention_next(&mut self, fx: &mut Vec<Effect>) {
        let groups = &self.session.model().groups;
        let start = self
            .session
            .view()
            .group
            .and_then(|g| groups.iter().position(|x| x.id == g))
            .unwrap_or(0);
        let n = groups.len();
        let found = (1..=n).map(|k| (start + k) % n.max(1)).find_map(|gi| {
            groups.get(gi)?.tabs.iter().find_map(|t| {
                t.panes
                    .keys()
                    .find(|p| self.panes.get(p).is_some_and(|rt| rt.attention))
                    .copied()
            })
        });
        match found {
            Some(pane) => {
                self.session.navigate(Navigate::KeyboardPane(pane));
                self.focus = Focus::Center;
                self.finish(Outcome::default(), fx);
            }
            None => {
                // No pane rang: the worktrees whose tier asks for the user.
                if !self.attention_worktree(fx) {
                    self.notice = Some("nothing needs attention".into());
                    self.damage.statusbar = true;
                }
            }
        }
    }

    /// A new shell outside any worktree.
    pub(super) fn new_terminal(&mut self, fx: &mut Vec<Effect>) {
        self.add_tab(None, PaneSlot::default(), true, fx);
    }

    /// Between the terminals and the worktrees: from either, to where you were
    /// in the other.
    pub(super) fn toggle_region(&mut self, fx: &mut Vec<Effect>) {
        let here = self
            .session
            .group()
            .map(|g| (g.id, g.kind == GroupKind::Terminal));
        let target = match here {
            Some((_, false)) => terminals_group(self.session.model()),
            Some((_, true)) | None => self
                .region_return
                .filter(|g| self.session.model().group(*g).is_some()),
        };
        match target {
            Some(group) => {
                self.session.navigate(Navigate::Group(group));
                self.focus = Focus::Center;
                self.finish(Outcome::default(), fx);
            }
            None => {
                self.notice = Some("no terminals open: new-terminal opens one".into());
                self.damage.statusbar = true;
            }
        }
    }

    // ---- layouts ---------------------------------------------------------------

    /// Lay the focused tab's panes out as preset `name`.
    pub(super) fn apply_layout(&mut self, name: &str, fx: &mut Vec<Effect>) {
        let Some(tab) = self.tab().and_then(|t| t.id) else {
            return;
        };
        let Some((_, t)) = self.session.model().tab(tab) else {
            return;
        };
        let Some(tree) = preset_tree(name, &t.tree.pane_ids()) else {
            self.notice = Some(format!("no layout {name}"));
            self.damage.statusbar = true;
            return;
        };
        let op = SessionOp::ApplyLayout {
            tab,
            tree,
            panes: client_slots(&t.panes),
            focused: t.focused,
        };
        if let Some(out) = self.run_op(op) {
            self.finish(out, fx);
            self.geometry();
        }
    }

    /// The palette entries of `apply-layout`.
    pub(super) fn layout_actions() -> Vec<crate::actions::UiAction> {
        LAYOUT_PRESETS
            .iter()
            .map(|p| crate::actions::UiAction::LayoutPreset((*p).to_string()))
            .collect()
    }

    /// The focused tab's layout as text (to the clipboard).
    pub(super) fn export_layout(&mut self, fx: &mut Vec<Effect>) {
        let Some(tab) = self.tab().and_then(|t| t.id) else {
            return;
        };
        let Some((_, t)) = self.session.model().tab(tab) else {
            return;
        };
        match serde_json::to_string(&t.tree) {
            Ok(text) => {
                fx.push(Effect::WriteClipboard(text));
                self.notice = Some("layout copied".into());
            }
            Err(e) => self.notice = Some(format!("layout not exported: {e}")),
        }
        self.damage.statusbar = true;
    }

    /// Apply a layout read from the clipboard (`import-layout`).
    pub(super) fn import_layout(&mut self, text: &str, fx: &mut Vec<Effect>) {
        let Some(tab) = self.tab().and_then(|t| t.id) else {
            return;
        };
        let Some((group, t)) = self.session.model().tab(tab) else {
            return;
        };
        let (group, existing, focused, mut panes) = (
            group.id,
            t.tree.pane_ids(),
            t.focused,
            client_slots(&t.panes),
        );
        let session = &mut self.session;
        let imported = import_tree(text, &existing, || session.mint_pane());
        let (tree, new) = match imported {
            Ok(v) => v,
            Err(why) => {
                self.notice = Some(format!("layout not applied: {why}"));
                self.damage.statusbar = true;
                return;
            }
        };
        for p in &new {
            panes.insert(*p, PaneSlot::default());
        }
        let op = SessionOp::ApplyLayout {
            tab,
            tree,
            panes,
            focused,
        };
        let Some(out) = self.run_op(op) else { return };
        for p in &new {
            self.intents.insert(out.real(*p), (true, true));
        }
        self.session.navigate(Navigate::Tab { group, tab });
        self.finish(out, fx);
        self.geometry();
    }

    // ---- saving and restoring --------------------------------------------------

    /// A saved layout is waiting for the daemon's roster
    /// ([`Self::restore_when_ready`]): hold a [`Self::queue_attach`] until it
    /// has been applied, so `--session` lands on top of the restored layout
    /// instead of taking its place.
    pub fn await_restore(&mut self) {
        self.awaiting_restore = true;
    }

    /// Apply the saved layout once its gate opens (the shell calls this after
    /// every network event), with one notice for whatever was dropped.
    pub fn restore_when_ready(
        &mut self,
        restore: &mut super::layout_restore::LayoutRestore,
    ) -> Vec<Effect> {
        let Some(doc) = restore.take_ready() else {
            return Vec::new();
        };
        let (mut fx, dropped) = self.restore_session_for_sessions(&doc);
        self.awaiting_restore = false;
        let notices: Vec<String> = super::layout_restore::dropped_notice(dropped)
            .into_iter()
            .chain(self.settle_queued_attach(&mut fx))
            .collect();
        if !notices.is_empty() {
            fx.extend(self.update(super::UiEvent::Notice(notices.join("; "))));
        }
        fx
    }

    /// Attach the queued session if the roster lists it; otherwise say why
    /// not. Waits while a saved layout does.
    pub(super) fn settle_queued_attach(&mut self, fx: &mut Vec<Effect>) -> Option<String> {
        if self.awaiting_restore {
            return None;
        }
        let (id, interactive) = self.pending_attach.take()?;
        if self.sessions.iter().any(|s| s.id == id) {
            self.attach(&id, interactive, fx);
            None
        } else {
            Some(format!("session {id} is not on this daemon"))
        }
    }

    /// Restore a layout saved by [`Effect::PersistSession`] after its daemon's
    /// initial sessions roster is available. Missing sessions are pruned
    /// before any attach is materialized, so a session the daemon did not list
    /// is never attached (and nothing is opened in its place). What comes back is attached the
    /// normal way: the panes saved as interactive ask for an interactive
    /// attach, so the daemon's own rules still decide who may type; the rest
    /// are observers. A person who has already opened something while the
    /// daemon was greeting keeps it: the saved layout is not laid over it.
    pub fn restore_session_for_sessions(&mut self, doc: &str) -> (Vec<Effect>, usize) {
        let model = self.session.model();
        if !model.groups.is_empty() || !model.pins.is_empty() {
            log::info!("the saved layout was not restored: panes were opened first");
            // Saves were held back until now: write down what is open instead.
            self.schedule_persist();
            return (Vec::new(), 0);
        }
        let existing: HashSet<String> = self.sessions.iter().map(|s| s.id.clone()).collect();
        let Some((host, interactive, dropped)) =
            super::session::restore_persisted_session(doc, &existing)
        else {
            log::warn!("the saved session is not usable; starting empty");
            return (Vec::new(), 0);
        };
        self.session = host;
        self.intents.clear();
        for p in interactive {
            self.intents.insert(p, (true, false));
        }
        self.hold_restored_drawers();
        let mut fx = Vec::new();
        self.finish(Outcome::default(), &mut fx);
        self.focus_visible_pane(&mut fx);
        (fx, dropped)
    }

    // ---- splitter drags --------------------------------------------------------

    /// A splitter press: reshape the tab's tree locally until release.
    pub(super) fn begin_split_drag(&mut self) {
        if let Some(id) = self.tab().and_then(|t| t.id) {
            self.session.begin_drag(id);
        }
    }

    /// The pointer let go of a splitter: one `ApplyLayout` for the whole drag.
    pub(super) fn end_split_drag(&mut self, fx: &mut Vec<Effect>) {
        match self.session.end_drag() {
            Ok(Some(out)) => self.finish(out, fx),
            Ok(None) => self.project(),
            Err(e) => {
                self.session_error(e);
                self.project();
            }
        }
        self.geometry();
    }

    /// Record the session's save when one is due.
    pub(super) fn flush_persist(&mut self, now: Instant, fx: &mut Vec<Effect>) {
        let due = self.persist_due.is_some_and(|t| t <= now);
        if self.persist_now || due {
            self.persist_now = false;
            self.persist_due = None;
            let interactive = self
                .panes
                .values()
                .filter(|p| {
                    p.interactive && p.session.is_some() && p.id != super::tui_mode::TUI_PANE
                })
                .map(|p| p.id)
                .collect();
            fx.push(Effect::PersistSession(self.session.persisted(interactive)));
        }
    }

    /// Forget a pending save (tests that assert on other timers).
    #[cfg(test)]
    pub(crate) fn settle_persist(&mut self) {
        self.persist_due = None;
        self.persist_now = false;
    }

    /// The earliest moment a save is due.
    pub(super) fn persist_deadline(&self) -> Option<Instant> {
        self.persist_due
    }
}

#[cfg(test)]
mod tests;
