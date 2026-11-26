//! Picker state and daemon launch result handling.

use thegn_proto::control_dto::{LaunchCatalogReply, LaunchOpenReply, LaunchOpenReq};

use super::{App, Effect, NetCmd};
use crate::net::{Affects, MutationError};
use crate::surfaces::{Overlay, launch::LaunchState};
use thegn_ui_core::center::Dir;
use thegn_ui_core::session::{Navigate, PaneSlot, SessionOp};

impl App {
    pub(super) fn attach_launch_sessions(
        &mut self,
        reply: LaunchOpenReply,
        worktree: Option<String>,
        existing_sessions: &[String],
        fx: &mut Vec<Effect>,
    ) {
        if reply.sessions.is_empty() {
            self.notice = Some("launch returned no sessions".into());
            self.input_chrome();
            return;
        }
        // A session some pane already shows is never attached a second time (the
        // model refuses it) and never flipped to interactive: that pane is
        // brought forward instead.
        let (shown, fresh): (Vec<_>, Vec<_>) = reply.sessions.into_iter().partition(|info| {
            self.panes
                .values()
                .any(|p| p.session.as_deref() == Some(info.id.as_str()))
        });
        if let Some(pane) = shown.last().and_then(|info| {
            self.panes
                .values()
                .find(|p| p.session.as_deref() == Some(info.id.as_str()))
                .map(|p| p.id)
        }) {
            self.session.navigate(Navigate::ClickPane(pane));
            self.focus = super::Focus::Center;
            self.project();
            self.notify(
                crate::surfaces::toast::Level::Info,
                "launch: that session is already open; showing its pane",
            );
            self.input_chrome();
        }
        let split = reply.split;
        let mut sessions = fresh.into_iter();
        let Some(first) = sessions.next() else { return };
        let first_id = first.id.clone();
        let first_interactive = !existing_sessions.iter().any(|id| id == &first_id);
        let Some(first_pane) = self.add_tab(
            worktree.clone(),
            PaneSlot {
                session: Some(first_id),
                ..PaneSlot::default()
            },
            first_interactive,
            fx,
        ) else {
            return;
        };
        self.label_launched(first_pane, &first);
        for info in sessions {
            let interactive = !existing_sessions.iter().any(|id| id == &info.id);
            let slot = PaneSlot {
                session: Some(info.id.clone()),
                ..PaneSlot::default()
            };
            if split {
                let Some(pane) = self.tab().map(|tab| tab.focus) else {
                    continue;
                };
                // A pane that names a session is authored here with the id the
                // model would hand out next, exactly as `add_tab` does for one.
                let new = self.session.next_ids().pane;
                match self.session.author(SessionOp::SplitPane {
                    pane,
                    dir: Dir::Row,
                    new,
                    slot,
                }) {
                    Ok(out) => {
                        self.intents.insert(new, (interactive, false));
                        self.session.navigate(Navigate::ClickPane(new));
                        self.finish(out, fx);
                        self.label_launched(new, &info);
                    }
                    Err(error) => self.session_error(error),
                }
            } else if let Some(pane) = self.add_tab(worktree.clone(), slot, interactive, fx) {
                self.label_launched(pane, &info);
            }
        }
        if split {
            self.session.navigate(Navigate::ClickPane(first_pane));
            self.project();
            self.input_chrome();
        }
    }

    /// Name a pane for the session the daemon's launch reply described, which
    /// the roster may not list yet: the user asked for "Lazygit" and sees it.
    fn label_launched(
        &mut self,
        pane: thegn_ui_core::PaneId,
        info: &thegn_proto::control_dto::SessionInfo,
    ) {
        if let Some(p) = self.panes.get_mut(&pane) {
            p.label = crate::model::session_label(&crate::live::session_from_wire(info));
            self.damage.chrome = true;
        }
    }

    pub(super) fn open_launch_menu(&mut self, fx: &mut Vec<Effect>) {
        if self.pair.is_some() {
            return;
        }
        self.close_overlay();
        let mut state = LaunchState {
            worktree: self.panel_worktree(),
            loading: false,
            ..LaunchState::default()
        };
        self.launch_generation = self.launch_generation.wrapping_add(1);
        state.generation = self.launch_generation;
        if !self.launch_v1 {
            state.error = Some("not available on this daemon".into());
        } else {
            state.loading = true;
            fx.push(Effect::Net(NetCmd::LaunchCatalog {
                generation: state.generation,
            }));
        }
        self.surfaces.overlay = Some(Overlay::Launch(Box::new(state)));
        self.motion.palette_opened(self.now);
        self.input_chrome();
    }

    pub(super) fn launch_catalog_result(
        &mut self,
        generation: u64,
        result: Result<LaunchCatalogReply, MutationError>,
    ) {
        let Some(Overlay::Launch(state)) = &mut self.surfaces.overlay else {
            return;
        };
        if generation != state.generation {
            return;
        }
        state.loading = false;
        match result {
            Ok(reply) => {
                state.entries = reply.entries;
                state.error = None;
            }
            Err(error) => state.error = Some(crate::surfaces::launch::explain(&error).text),
        }
        state.selected = state.selected.min(state.filtered().len().saturating_sub(1));
        self.input_chrome();
    }

    pub(super) fn launch_open_result(
        &mut self,
        generation: u64,
        result: Result<LaunchOpenReply, MutationError>,
        fx: &mut Vec<Effect>,
    ) {
        let Some(Overlay::Launch(state)) = &mut self.surfaces.overlay else {
            return;
        };
        if generation != state.generation {
            return;
        }
        state.launching = false;
        match result {
            Ok(reply) => {
                let worktree = state.worktree.clone();
                let existing_sessions = state.existing_sessions.clone();
                self.close_overlay();
                self.attach_launch_sessions(reply, worktree, &existing_sessions, fx);
            }
            Err(error) => {
                let failure = crate::surfaces::launch::explain(&error);
                state.error = Some(failure.text);
                if failure.reload && self.launch_v1 {
                    // The entry the user picked is gone: fetch the list again.
                    self.launch_generation = self.launch_generation.wrapping_add(1);
                    state.generation = self.launch_generation;
                    state.loading = true;
                    fx.push(Effect::Net(NetCmd::LaunchCatalog {
                        generation: state.generation,
                    }));
                }
                // The session may exist: re-read the roster, and keep the
                // picker from launching again until it has arrived.
                if error.is_outcome_unknown() {
                    self.on_outcome_unknown(Affects::Sessions, "launch".into(), fx);
                }
            }
        }
        self.input_chrome();
    }

    pub(super) fn submit_launch(&mut self, fx: &mut Vec<Effect>) {
        if matches!(self.surfaces.overlay, Some(Overlay::Launch(_)))
            && self.outcome_blocks(Affects::Sessions)
        {
            return;
        }
        let stale = self.worktrees_stale();
        let (rows, cols) = self
            .focused()
            .map(|pane| pane.term.size())
            .unwrap_or((24, 80));
        let Some(Overlay::Launch(state)) = &mut self.surfaces.overlay else {
            return;
        };
        if !self.launch_v1 {
            state.error = Some("not available on this daemon".into());
        } else if stale {
            state.error = Some("worktree data is stale; wait for a live update".into());
        } else if state.worktree.is_none() {
            state.error = Some("select a worktree first".into());
        } else if state.launching {
            return;
        } else if let Some(entry) = state
            .filtered()
            .get(state.selected)
            .map(|entry| (*entry).clone())
        {
            if !entry.launchable {
                state.error = Some(format!(
                    "{} is disabled: {}",
                    entry.label, entry.description
                ));
            } else {
                self.launch_generation = self.launch_generation.wrapping_add(1);
                state.generation = self.launch_generation;
                state.launching = true;
                state.error = None;
                state.existing_sessions = self
                    .sessions
                    .iter()
                    .map(|session| session.id.clone())
                    .collect();
                let body = LaunchOpenReq {
                    id: entry.id,
                    worktree: state.worktree.clone().unwrap_or_default(),
                    rows,
                    cols,
                    env: Vec::new(),
                };
                fx.push(Effect::Net(NetCmd::LaunchOpen {
                    body,
                    generation: state.generation,
                }));
            }
        }
        self.input_chrome();
    }

    pub(super) fn launch_key(&mut self, key: &crate::app::KeyInput, fx: &mut Vec<Effect>) -> bool {
        if !matches!(self.surfaces.overlay, Some(Overlay::Launch(_))) {
            return false;
        }
        let Some(ok) = crate::surfaces::keys::okey(key) else {
            return true;
        };
        let visible = self.surface_geom().map_or(1, |g| {
            let error_h = if matches!(&self.surfaces.overlay, Some(Overlay::Launch(state)) if state.error.is_some()) { crate::surfaces::geom::PICKER_ERROR_H } else { 0.0 };
            let h = g.body.h / self.scale.max(0.001) - crate::ui::tokens::size::CONTROL_H - crate::ui::tokens::space::XS - error_h;
            (h / crate::surfaces::geom::TWO_LINE_ROW_H).floor().max(1.0) as usize
        });
        let mut open = false;
        let mut close = false;
        if let Some(Overlay::Launch(state)) = &mut self.surfaces.overlay {
            match ok {
                crate::surfaces::keys::OKey::Close => close = true,
                crate::surfaces::keys::OKey::Enter => open = true,
                crate::surfaces::keys::OKey::Up => {
                    state.selected = state.selected.saturating_sub(1)
                }
                crate::surfaces::keys::OKey::Down => {
                    state.selected = state
                        .selected
                        .saturating_add(1)
                        .min(state.filtered().len().saturating_sub(1))
                }
                crate::surfaces::keys::OKey::Left => {
                    state.kind = previous_kind(state.kind);
                    state.selected = 0;
                    state.top = 0;
                }
                crate::surfaces::keys::OKey::Right => {
                    state.kind = next_kind(state.kind);
                    state.selected = 0;
                    state.top = 0;
                }
                crate::surfaces::keys::OKey::Space => {
                    state
                        .filter
                        .apply(crate::ui::text_input::Edit::Insert(" ".into()));
                    state.selected = 0;
                    state.top = 0;
                }
                crate::surfaces::keys::OKey::Edit(edit) => {
                    state.filter.apply(edit);
                    state.selected = 0;
                    state.top = 0;
                }
                crate::surfaces::keys::OKey::Paste => fx.push(Effect::ReadClipboard),
                _ => {}
            }
            if state.selected < state.top {
                state.top = state.selected;
            } else if state.selected >= state.top.saturating_add(visible) {
                state.top = state.selected + 1 - visible;
            }
        }
        if close {
            self.close_overlay();
        }
        if open {
            self.submit_launch(fx);
        }
        self.input_chrome();
        true
    }
}

fn next_kind(kind: crate::surfaces::launch::KindFilter) -> crate::surfaces::launch::KindFilter {
    use crate::surfaces::launch::KindFilter::*;
    match kind {
        All => Preset,
        Preset => Agent,
        Agent => Tool,
        Tool => Shell,
        Shell => All,
    }
}
fn previous_kind(kind: crate::surfaces::launch::KindFilter) -> crate::surfaces::launch::KindFilter {
    use crate::surfaces::launch::KindFilter::*;
    match kind {
        All => Shell,
        Preset => All,
        Agent => Preset,
        Tool => Agent,
        Shell => Tool,
    }
}
