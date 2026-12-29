//! Opening, filtering and applying the bindings picker.

use super::reqs::ReqKind;
use super::{App, Effect, NetCmd, UiAction};
use crate::net::Affects;
use crate::net::fault::Resolver;
use crate::surfaces::bindings::{BindingsState, PickerMode};
use crate::surfaces::keys::OKey;
use crate::surfaces::toast::Level;
use crate::surfaces::{Overlay, bindings::Choice};

impl App {
    /// How many of the picker's two-line rows fit under its error line.
    pub(super) fn bindings_capacity(&self) -> usize {
        let error = match &self.surfaces.overlay {
            Some(Overlay::Bindings(s)) => {
                s.error.is_some()
                    || s.confirm.is_some()
                    || s.data
                        .as_ref()
                        .is_some_and(|data| data.verification.is_some())
            }
            _ => false,
        };
        self.surface_geom()
            .map(|g| {
                let confirm = matches!(&self.surfaces.overlay, Some(Overlay::Bindings(s)) if s.confirm.is_some());
                let (_, list) = crate::surfaces::geom::bindings_list(g.body, self.scale, error, confirm);
                crate::surfaces::geom::capacity(
                    list,
                    (crate::surfaces::geom::TWO_LINE_ROW_H * self.scale).round(),
                )
            })
            .unwrap_or(1)
    }

    pub(super) fn binding_key(&mut self, key: Option<OKey>, fx: &mut Vec<Effect>) {
        let mut apply = None;
        let mut close = false;
        let mut clipboard = None;
        let visible = self.bindings_capacity();
        if let Some(Overlay::Bindings(state)) = &mut self.surfaces.overlay {
            // A pending confirmation survives only the Enter that confirms it:
            // any other key withdraws it, and Esc does nothing else.
            let pending = state.confirm.is_some();
            if pending && !matches!(key, Some(OKey::Enter)) {
                state.confirm = None;
            }
            let Some(key) = key else {
                self.input_chrome();
                return;
            };
            match key {
                OKey::Close if pending => {}
                // Esc in the access controls goes back to the accounts.
                OKey::Close if state.mode == Some(PickerMode::Connections) => {
                    state.toggle_connections();
                }
                OKey::Close => close = true,
                OKey::Tab | OKey::BackTab if !state.busy => {
                    state.toggle_connections();
                    state.keep_visible(visible);
                }
                OKey::Up => state.move_selection(-1, visible),
                OKey::Down => state.move_selection(1, visible),
                OKey::PageUp => state.move_selection(-(visible as isize), visible),
                OKey::PageDown => state.move_selection(visible as isize, visible),
                OKey::Top => {
                    state.selected = state.initial_selection_from_top();
                    state.top = 0;
                }
                OKey::Bottom => {
                    state.selected = state.choices().len().saturating_sub(1);
                    // The last choice, or the nearest one above it that can be applied.
                    if state
                        .selected_choice()
                        .is_some_and(|c| c.disabled_reason.is_some())
                    {
                        state.move_selection(-1, visible);
                    }
                    state.keep_visible(visible);
                }
                OKey::Edit(edit) => {
                    let out = state.filter.apply(edit);
                    clipboard = out.clipboard;
                    state.selected = state.initial_selection();
                    state.top = 0;
                    state.keep_visible(visible);
                }
                OKey::Space => {
                    state
                        .filter
                        .apply(crate::ui::text_input::Edit::Insert(" ".into()));
                    state.selected = state.initial_selection();
                    state.top = 0;
                    state.keep_visible(visible);
                }
                OKey::Paste => fx.push(Effect::ReadClipboard),
                OKey::Enter => apply = state.selected_choice(),
                _ => {}
            }
        }
        if close {
            self.close_overlay();
        }
        if let Some(text) = clipboard {
            fx.push(Effect::WriteClipboard(text));
        }
        if let Some(choice) = apply {
            self.apply_binding_choice(choice, fx);
        }
        self.input_chrome();
    }

    pub(super) fn dispatch_bindings_action(&mut self, action: &UiAction, fx: &mut Vec<Effect>) {
        let mode = match action {
            UiAction::SwitchAccount => PickerMode::Account,
            UiAction::SwitchBundle => PickerMode::Bundle,
            UiAction::SwitchIdentity => PickerMode::Identity,
            _ => return,
        };
        if self.pair.is_some() || self.dialog.is_some() {
            return;
        }
        let Some(worktree) = self.panel_worktree() else {
            self.notify(
                Level::Warn,
                "binding picker unavailable: select a worktree first",
            );
            return;
        };
        self.close_overlay();
        self.surfaces.overlay = Some(Overlay::Bindings(Box::new(BindingsState {
            worktree: worktree.clone(),
            mode: Some(mode),
            ..BindingsState::default()
        })));
        self.motion.palette_opened(self.now);
        self.surfaces.reqs.retire(ReqKind::Bindings);
        let req = self.surfaces.reqs.issue(ReqKind::Bindings);
        fx.push(Effect::Net(NetCmd::BindingsList { worktree, req }));
        self.input_chrome();
    }

    pub(super) fn binding_list_result(
        &mut self,
        req: u64,
        result: Result<crate::net::BindingsReply, String>,
    ) {
        if !self.surfaces.reqs.accepts(ReqKind::Bindings, req) {
            return;
        }
        let visible = self.bindings_capacity();
        // The picker was re-read after a lost change: that is the answer.
        let reread = result.is_ok();
        let Some(Overlay::Bindings(state)) = &mut self.surfaces.overlay else {
            return;
        };
        match result {
            Ok(data) => {
                state.busy = self.unresolved.blocks(Affects::Bindings);
                state.data = Some(data);
                state.error = None;
                state.selected = state.initial_selection();
                state.top = 0;
                state.keep_visible(visible);
            }
            Err(error) => {
                state.data = None;
                state.error = Some(format!("Bindings unavailable: {error}"));
            }
        }
        if reread {
            self.settle_outcomes(Resolver::BindingsReply);
        }
        self.input_chrome();
    }

    pub(super) fn binding_set_result(
        &mut self,
        req: u64,
        result: Result<crate::net::BindingsReply, String>,
    ) {
        if !self.surfaces.reqs.accepts(ReqKind::Bindings, req) {
            return;
        }
        // A lost reply keeps the picker busy until the re-read settles it.
        let keep_busy = self.unresolved.blocks(Affects::Bindings);
        let Some(Overlay::Bindings(state)) = &mut self.surfaces.overlay else {
            return;
        };
        state.busy = keep_busy;
        match result {
            Ok(_) => {
                // Applied: the picker has done its job.
                let label = state.mode.map_or("binding", PickerMode::title);
                self.close_overlay();
                self.notify(Level::Success, &format!("{label} updated"));
            }
            Err(error) => state.error = Some(format!("Could not update binding: {error}")),
        }
        self.input_chrome();
    }

    /// The answer to a confirmed access control. The picker stays open on the
    /// fresh listing, so the result of the action is what the rows now say.
    pub(super) fn connection_act_result(
        &mut self,
        req: u64,
        result: Result<crate::net::BindingsReply, String>,
        fx: &mut Vec<Effect>,
    ) {
        if !self.surfaces.reqs.accepts(ReqKind::Bindings, req) {
            return;
        }
        let keep_busy = self.unresolved.blocks(Affects::Bindings);
        let visible = self.bindings_capacity();
        let Some(Overlay::Bindings(state)) = &mut self.surfaces.overlay else {
            return;
        };
        state.busy = keep_busy;
        state.confirm = None;
        let done = match result {
            Ok(data) => {
                state.data = Some(data);
                state.error = None;
                state.selected = state.selected.min(state.choices().len().saturating_sub(1));
                state.keep_visible(visible);
                true
            }
            Err(error) => {
                state.error = Some(format!(
                    "Account access outcome unknown; refreshing before retry: {error}"
                ));
                state.busy = true;
                let list_req = self.surfaces.reqs.issue(ReqKind::Bindings);
                fx.push(Effect::Net(NetCmd::BindingsList {
                    worktree: state.worktree.clone(),
                    req: list_req,
                }));
                false
            }
        };
        if done {
            self.notify(Level::Success, "Account access updated");
        }
        self.input_chrome();
    }

    pub(super) fn apply_binding_choice(&mut self, choice: Choice, fx: &mut Vec<Effect>) {
        if self.outcome_blocks(Affects::Bindings) {
            return;
        }
        let Some(Overlay::Bindings(state)) = &mut self.surfaces.overlay else {
            return;
        };
        if state.busy {
            return;
        }
        if let Some(reason) = choice.disabled_reason {
            state.error = Some(format!("{} is disabled: {reason}", choice.name));
            self.input_chrome();
            return;
        }
        if let Some(chosen) = choice.connection {
            // The first Enter only shows the identity and scope.
            state.error = None;
            if let Some(body) = state.choose_connection(chosen) {
                state.busy = true;
                let req = self.surfaces.reqs.issue(ReqKind::Bindings);
                fx.push(Effect::Net(NetCmd::ConnectionAct { body, req }));
            }
            self.input_chrome();
            return;
        }
        let Some(kind) = state.mode.and_then(PickerMode::kind) else {
            return;
        };
        let body = crate::net::BindingSetReq {
            worktree: state.worktree.clone(),
            kind,
            provider: choice.provider,
            name: choice.value,
        };
        state.busy = true;
        state.error = None;
        let req = self.surfaces.reqs.issue(ReqKind::Bindings);
        fx.push(Effect::Net(NetCmd::BindingsSet { body, req }));
        self.input_chrome();
    }
}
