//! `enter-replay` and `export-cast` for the selected pane's retained history.
//!
//! Each action snapshots one pane's scrollback and screen at invocation. Replay
//! opens that snapshot read-only; export asks for explicit confirmation, then
//! writes an owner-only asciicast copy through the shell (`Effect::ExportCast`).
//! This module holds replay state and owns the one deadline a playing replay arms.
//!
//! Both are desktop-only because the browser build has no cast export path.

use thegn_gfx::pacing::Instant;
use thegn_term::emulator::PaneEmulator;
use thegn_term::input::{Key, Mods};

use super::dialog::{Dialog, Purpose};
use super::{App, Effect, KeyInput};
use crate::actions::UiAction;
use crate::surfaces::replay::{
    Cast, CastEvent, EventKind, MAX_CAST_BYTES, NOTHING_RECORDED, ReplayState, SEEK_STEP_MS,
};
use crate::surfaces::toast::Level;
use crate::surfaces::{Overlay, keys};

/// What the browser build says to both actions.
pub const WEB_UNAVAILABLE: &str =
    "Replay and cast export need the native desktop client: recordings are files on that computer.";
/// What replay and export say when this window has no selected pane.
pub const NO_PANE_HISTORY: &str = "Replay: select a pane with retained history first";

impl App {
    /// Capture the selected pane's retained output before dispatching any
    /// asynchronous work. A later focus change cannot change this cast.
    fn selected_cast(&self) -> Result<std::sync::Arc<Cast>, &'static str> {
        let id = self.input_target_id().ok_or(NO_PANE_HISTORY)?;
        let pane = self
            .panes
            .get(&id)
            .filter(|pane| pane.spawned)
            .ok_or(NO_PANE_HISTORY)?;
        // Bind the scrollback first so its lock guard drops before the
        // fallback, which takes the same lock through `snapshot_full`.
        let scrollback = pane
            .term
            .lock()
            .scrollback_text(crate::surfaces::pane_search::MAX_LINES_PER_PANE, true);
        let lines = scrollback.unwrap_or_else(|| {
            let mut snapshot = thegn_term::rich::RichSnapshot::default();
            pane.term.snapshot_full(&mut snapshot);
            super::selection::snapshot_text(&snapshot)
                .lines()
                .map(str::to_owned)
                .collect()
        });
        if lines.iter().all(|line| line.trim().is_empty()) {
            return Err(NOTHING_RECORDED);
        }
        let (height, width) = pane.term.size();
        let frame_count = lines.len().min(100);
        let mut events = Vec::with_capacity(frame_count + 1);
        let mut cast_bytes = 0usize;
        for index in 0..frame_count {
            let end = (index + 1) * lines.len() / frame_count;
            let start = end.saturating_sub(usize::from(height));
            let output = format!("\u{1b}[2J\u{1b}[H{}", lines[start..end].join("\r\n"));
            cast_bytes = cast_bytes.saturating_add(output.len());
            if cast_bytes > MAX_CAST_BYTES {
                return Err("Replay: selected pane history is too large to replay or export");
            }
            events.push(CastEvent {
                at_ms: (index as u64) * 100,
                kind: EventKind::Output(output),
            });
        }
        // A one-frame history still gets a timeline to scrub: the frame holds
        // for one step.
        if let [only] = events.as_slice() {
            let held = CastEvent {
                at_ms: 100,
                kind: only.kind.clone(),
            };
            events.push(held);
        }
        Ok(std::sync::Arc::new(Cast {
            name: format!("pane-{id}.cast"),
            width: usize::from(width),
            height: usize::from(height),
            timestamp: 0,
            events,
        }))
    }

    /// `enter-replay`: replay the selected pane's retained PTY output.
    pub(super) fn enter_replay(&mut self, fx: &mut Vec<Effect>) {
        if cfg!(target_arch = "wasm32") {
            self.native_action_unavailable(WEB_UNAVAILABLE);
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::Replay(_))) {
            return;
        }
        let cast = match self.selected_cast() {
            Ok(cast) => cast,
            Err(why) => {
                self.notify(Level::Warn, why);
                return;
            }
        };
        // Each request supersedes the last: a late answer to an older one is
        // dropped (see `on_replay_loaded`).
        self.replay_token += 1;
        fx.push(Effect::LoadReplay {
            token: self.replay_token,
            cast: Box::new((*cast).clone()),
        });
    }

    /// `export-cast`: ask to write the open replay, or selected pane history, as a
    /// `.cast` file.
    pub(super) fn export_cast(&mut self) {
        if cfg!(target_arch = "wasm32") {
            self.native_action_unavailable(WEB_UNAVAILABLE);
            return;
        }
        let open = match &self.surfaces.overlay {
            Some(Overlay::Replay(state)) => Some(state.cast.clone()),
            _ => None,
        };
        let from_replay = open.is_some();
        let cast = if let Some(cast) = open {
            cast
        } else {
            match self.selected_cast() {
                Ok(cast) => cast,
                Err(why) => {
                    self.notify(Level::Warn, why);
                    return;
                }
            }
        };
        self.open_dialog(Dialog::confirm_export_cast(cast, from_replay));
    }

    /// The user confirmed the export dialog. A cast taken from an open replay is
    /// valid only while the exact replay shown by that dialog remains on screen;
    /// a selected-pane capture is a snapshot and needs no such check.
    pub(super) fn confirm_cast_export(&mut self, purpose: &Purpose, fx: &mut Vec<Effect>) {
        let Purpose::ExportCast { cast, from_replay } = purpose else {
            return;
        };
        if *from_replay {
            match &self.surfaces.overlay {
                Some(Overlay::Replay(state)) if std::sync::Arc::ptr_eq(cast, &state.cast) => {}
                Some(Overlay::Replay(_)) => {
                    self.close_dialog();
                    self.notify(
                        Level::Warn,
                        "Export failed: replay changed before confirmation",
                    );
                    return;
                }
                _ => {
                    self.close_dialog();
                    self.notify(
                        Level::Warn,
                        "Export failed: replay closed before confirmation",
                    );
                    return;
                }
            }
        }
        let cast = cast.clone();
        self.close_dialog();
        fx.push(Effect::ExportCast(cast));
    }

    /// The shell opened the captured pane cast, or could not.
    ///
    /// Only the latest request's answer counts, and only while nothing else
    /// has taken the screen since: a palette, a dialog or another surface the
    /// user opened while the file was being read is never replaced by it.
    pub(super) fn on_replay_loaded(&mut self, token: u64, result: Result<Box<Cast>, String>) {
        if token != self.replay_token
            || self.palette.is_some()
            || self.dialog.is_some()
            || self.surfaces.overlay.is_some()
        {
            return;
        }
        match result {
            Ok(cast) if cast.events.is_empty() => self.notify(Level::Info, NOTHING_RECORDED),
            Ok(cast) => {
                self.open_overlay(Overlay::Replay(Box::new(ReplayState::new(*cast))));
            }
            Err(why) if why == NOTHING_RECORDED => self.notify(Level::Info, &why),
            Err(why) => self.notify(Level::Warn, &why),
        }
    }

    /// The shell wrote the export (its message), or could not.
    pub(super) fn on_cast_exported(&mut self, result: Result<String, String>) {
        match result {
            Ok(message) => {
                if let Some(Overlay::Replay(state)) = &mut self.surfaces.overlay {
                    state.note = Some(message.clone());
                }
                self.notify(Level::Success, &message);
            }
            Err(why) if why == NOTHING_RECORDED => self.notify(Level::Info, &why),
            Err(why) => self.notify(Level::Warn, &why),
        }
    }

    /// When the playing replay's next recorded event is due. `None` while it is
    /// paused, ended, or not open: nothing is armed then.
    /// A hidden window arms nothing: the position follows the clock, so the
    /// replay catches up when the window is shown again.
    pub(super) fn replay_deadline(&self) -> Option<Instant> {
        if !self.window_visible {
            return None;
        }
        match &self.surfaces.overlay {
            Some(Overlay::Replay(state)) => state.deadline(),
            _ => None,
        }
    }

    /// The window was hidden or shown.
    pub(super) fn on_window_visible(&mut self, visible: bool) {
        if self.window_visible != visible {
            self.window_visible = visible;
            if visible {
                self.damage.chrome = true;
            }
        }
    }

    /// The replay's deadline passed: bring it up to `now`.
    pub(super) fn fire_replay(&mut self, now: Instant) {
        let Some(Overlay::Replay(state)) = &mut self.surfaces.overlay else {
            return;
        };
        if state.deadline().is_some_and(|due| due <= now) && state.fire(now) {
            self.damage.chrome = true;
        }
    }

    /// A key while the replay is open. It owns the keyboard: nothing reaches a
    /// pane. Returns after handling (every key is consumed).
    pub(super) fn replay_key(
        &mut self,
        k: &KeyInput,
        ok: Option<keys::OKey>,
        fx: &mut Vec<Effect>,
    ) {
        if matches!(ok, Some(keys::OKey::Close)) {
            self.close_overlay();
            return;
        }
        let held = k.mods.contains(Mods::CTRL)
            || k.mods.contains(Mods::ALT)
            || k.mods.contains(Mods::SUPER);
        if held {
            return;
        }
        let now = self.now;
        let text = k.text.as_deref();
        let Some(Overlay::Replay(state)) = &mut self.surfaces.overlay else {
            return;
        };
        match (k.key, text) {
            (_, Some(" ")) | (Some(Key::Char(' ')), _) => state.toggle(now),
            (Some(Key::Left), _) => state.seek_by(now, -(SEEK_STEP_MS as i64)),
            (Some(Key::Right), _) => state.seek_by(now, SEEK_STEP_MS as i64),
            (Some(Key::Home), _) => state.seek_to(now, 0),
            (Some(Key::End), _) => state.seek_to(now, state.cast.duration_ms()),
            (_, Some("+" | "=")) => state.step_speed(now, true),
            (_, Some("-" | "_")) => state.step_speed(now, false),
            (_, Some("e")) => {
                self.dispatch(UiAction::ExportCast, fx);
                self.input_chrome();
                return;
            }
            _ => return,
        }
        self.input_chrome();
    }
}
