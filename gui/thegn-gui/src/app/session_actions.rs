//! Dispatch for the TUI's session and attention action ids.

use super::reqs::ReqKind;
use super::{App, Effect, NetCmd, UiAction};
use crate::app::dialog::Dialog;
use crate::net::Affects;
use crate::net::session_actions::Invoke;
use crate::surfaces::toast::Level;

impl App {
    pub(super) fn dispatch_session_action(
        &mut self,
        action: &UiAction,
        fx: &mut Vec<Effect>,
    ) -> bool {
        // Killing is a confirmation, never a keystroke: Cancel is the default
        // button, and the dialog carries the one session it was opened for.
        if matches!(action, UiAction::QuitKill | UiAction::KillSession) {
            match self.focused() {
                Some(p) if p.interactive => match p.session.clone() {
                    Some(session) => self.open_dialog(Dialog::confirm_kill_session(&session)),
                    None => self.notify(Level::Warn, "kill unavailable: the pane has no session"),
                },
                Some(_) => self.notify(
                    Level::Warn,
                    "kill refused: observer pane (toggle interactive first, Ctrl+Shift+I)",
                ),
                None => self.notify(Level::Warn, "kill unavailable: focus a live session first"),
            }
            return true;
        }
        let Some(id) = action.tui_id() else {
            return false;
        };
        if !matches!(
            action,
            UiAction::ForkSession
                | UiAction::MarkAllRead
                | UiAction::OpenInIde
                | UiAction::WarmPoolIncrement
                | UiAction::WarmPoolDecrement
        ) {
            return false;
        }
        if self.outcome_blocks(Affects::Sessions) {
            return true;
        }
        let session = self.focused().and_then(|p| p.session.clone());
        let worktree = self.panel_worktree();
        let (session, worktree, args) = match action {
            UiAction::ForkSession => {
                if session.is_none() {
                    self.notify(Level::Warn, "fork unavailable: focus a live session first");
                    return true;
                }
                // `sessions.fork` takes the session; the daemon names the child.
                (session, None, serde_json::json!({}))
            }
            // `notify.mark_all_read` with no worktree clears every row, which
            // is what the inbox badge counts. A worktree would scope it to one
            // repository and leave the badge lying.
            UiAction::MarkAllRead => (None, None, serde_json::json!({})),
            _ => {
                let Some(worktree) = worktree else {
                    self.notify(Level::Warn, "action unavailable: select a worktree first");
                    return true;
                };
                let args = match action {
                    UiAction::WarmPoolIncrement => serde_json::json!({"delta": 1}),
                    UiAction::WarmPoolDecrement => serde_json::json!({"delta": -1}),
                    _ => serde_json::json!({}),
                };
                (None, Some(worktree), args)
            }
        };
        let req = self.surfaces.reqs.issue(ReqKind::SessionAction);
        fx.push(Effect::Net(NetCmd::SessionAction(Invoke {
            id: id.to_string(),
            session,
            worktree,
            args,
            req,
        })));
        true
    }

    pub(super) fn on_session_action_result(
        &mut self,
        req: u64,
        id: String,
        result: Result<serde_json::Value, String>,
    ) {
        if !self.surfaces.reqs.accepts(ReqKind::SessionAction, req) {
            return;
        }
        match result {
            Ok(reply) => {
                // Only the daemon's confirmation clears the badge.
                if id == "mark-all-read" {
                    self.surfaces.inbox.mark_all_read();
                }
                let text = success_text(&id, &reply);
                if id == "mark-all-read" {
                    // A toast only: an inbox entry would be the one unread row
                    // the clear just promised there is not.
                    self.surfaces.toasts.push(
                        self.now,
                        Level::Success,
                        &text,
                    );
                    self.input_chrome();
                } else {
                    self.notify(Level::Success, &text);
                }
            }
            Err(error) => self.notify(Level::Warn, &format!("{id}: {error}")),
        }
        self.input_chrome();
    }
}

/// What the toast says once the daemon confirmed `id`.
fn success_text(id: &str, reply: &serde_json::Value) -> String {
    match id {
        "mark-all-read" => "Notifications marked as read".into(),
        "fork-session" => "Session forked".into(),
        "open-in-ide" => "Opening the worktree in your editor".into(),
        "warm-pool-increment" | "warm-pool-decrement" => reply
            .get("target")
            .and_then(serde_json::Value::as_u64)
            .map_or_else(
                || "Warm pool target changed".into(),
                |n| format!("Warm pool target: {n} spare"),
            ),
        other => format!("{other}: done"),
    }
}
