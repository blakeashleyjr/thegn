//! `enter-replay` and `export-cast` for the GUI's own recordings.
//!
//! The recorder (`toggle-recorder`) writes the composed window to an
//! asciicast file. Replay opens the newest such file read-only; export writes
//! a clean owner-only copy of it beside the recordings. Reading and writing
//! are the shell's (`Effect::LoadReplay`, `Effect::ExportCast`): this module
//! decides, holds the state and owns the one deadline a playing replay arms.
//!
//! Both are desktop-only: a recording is a file on this computer, and the
//! browser build has no recorder and no download path, so both say so.

use thegn_gfx::pacing::Instant;
use thegn_term::input::{Key, Mods};

use super::{App, Effect, KeyInput};
use crate::actions::UiAction;
use crate::surfaces::replay::{Cast, NOTHING_RECORDED, ReplayState, SEEK_STEP_MS};
use crate::surfaces::toast::Level;
use crate::surfaces::{Overlay, keys};

/// What the browser build says to both actions.
pub const WEB_UNAVAILABLE: &str =
    "Replay and cast export need the native desktop client: recordings are files on that computer.";

impl App {
    /// `enter-replay`: ask the shell for the newest recording.
    pub(super) fn enter_replay(&mut self, fx: &mut Vec<Effect>) {
        if cfg!(target_arch = "wasm32") {
            self.native_action_unavailable(WEB_UNAVAILABLE);
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::Replay(_))) {
            return;
        }
        // Each request supersedes the last: a late answer to an older one is
        // dropped (see `on_replay_loaded`).
        self.replay_token += 1;
        fx.push(Effect::LoadReplay {
            token: self.replay_token,
        });
    }

    /// `export-cast`: write the open replay's recording, or else the newest
    /// one, as a `.cast` file.
    pub(super) fn export_cast(&mut self, fx: &mut Vec<Effect>) {
        if cfg!(target_arch = "wasm32") {
            self.native_action_unavailable(WEB_UNAVAILABLE);
            return;
        }
        let open = match &self.surfaces.overlay {
            Some(Overlay::Replay(state)) => Some(state.cast.clone()),
            _ => None,
        };
        fx.push(Effect::ExportCast(open));
    }

    /// The shell read and parsed the newest recording (or could not).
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
