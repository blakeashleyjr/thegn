//! Dispatch for the TUI's session and attention action ids.

use super::reqs::ReqKind;
use super::{App, Effect, NetCmd, UiAction};
use crate::app::dialog::{Dialog, SANDBOX_KEEP, SandboxCurrent};
use crate::net::Affects;
use crate::net::session_actions::{ActionArgs, Invoke};
use crate::surfaces::toast::Level;

/// What the TUI says when the shown worktree is not one the daemon registered.
pub const SANDBOX_NOT_REGISTERED: &str = "Isolation profiles apply to registered worktrees.";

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
        if matches!(action, UiAction::SandboxProfile) {
            self.open_sandbox_profile(fx);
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
                | UiAction::PrQueueAdd
                | UiAction::PrQueueRefresh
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
                (session, None, ActionArgs::Empty {})
            }
            // `notify.mark_all_read` with no worktree clears every row, which
            // is what the inbox badge counts. A worktree would scope it to one
            // repository and leave the badge lying.
            UiAction::MarkAllRead => (None, None, ActionArgs::Empty {}),
            _ => {
                let Some(worktree) = worktree else {
                    self.notify(Level::Warn, "action unavailable: select a worktree first");
                    return true;
                };
                let args = match action {
                    UiAction::WarmPoolIncrement => ActionArgs::WarmPool { delta: 1 },
                    UiAction::WarmPoolDecrement => ActionArgs::WarmPool { delta: -1 },
                    _ => ActionArgs::Empty {},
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

    /// `sandbox-profile`: read the shown worktree's pin, then open the picker
    /// on it. Only a worktree the daemon has registered can hold a pin, as in
    /// the TUI.
    fn open_sandbox_profile(&mut self, fx: &mut Vec<Effect>) {
        let registered = self.panel_worktree().and_then(|path| {
            self.worktrees
                .iter()
                .find(|w| w.path == path)
                .map(|w| (w.path.clone(), w.branch.clone()))
        });
        let Some((path, branch)) = registered else {
            self.notify(Level::Warn, SANDBOX_NOT_REGISTERED);
            return;
        };
        let req = self.surfaces.reqs.issue(ReqKind::SandboxPick);
        self.sandbox_pick = Some((req, path.clone(), branch));
        fx.push(Effect::Net(NetCmd::ReadSandboxProfile {
            req,
            worktree: path,
        }));
    }

    /// The answer to a profile read: it opens the picker it was asked for, or
    /// is a drawer's gate (see `drawer_ops`), or is stale and dropped.
    pub(super) fn on_sandbox_profile_read(
        &mut self,
        req: u64,
        worktree: String,
        result: Result<Option<String>, String>,
        fx: &mut Vec<Effect>,
    ) {
        let wanted = self.sandbox_pick.clone().filter(|(r, path, _)| {
            *r == req && *path == worktree && self.surfaces.reqs.accepts(ReqKind::SandboxPick, req)
        });
        if let Some((_, path, branch)) = wanted {
            self.sandbox_pick = None;
            // Whatever the user opened while the read was out stays.
            if self.dialog.is_some() || self.palette.is_some() || self.surfaces.overlay.is_some() {
                return;
            }
            let current = match result {
                Ok(Some(profile)) => SandboxCurrent::Pinned(profile),
                Ok(None) => SandboxCurrent::Unpinned,
                Err(_) => SandboxCurrent::Unknown,
            };
            self.open_dialog(Dialog::sandbox_profile(&path, &branch, current));
            return;
        }
        self.on_drawer_gate(req, &worktree, &result, fx);
    }

    /// The picker's Apply: nothing for "no change"; a change that lowers
    /// isolation asks first; any other is sent.
    pub(super) fn sandbox_chosen(
        &mut self,
        worktree: String,
        branch: String,
        current: SandboxCurrent,
        label: &str,
        fx: &mut Vec<Effect>,
    ) {
        let args = if label.starts_with(SANDBOX_KEEP) {
            return;
        } else if label == "standard" {
            ActionArgs::PinProfile {
                profile: "standard",
            }
        } else if label == "sealed" {
            ActionArgs::PinProfile { profile: "sealed" }
        } else {
            ActionArgs::ClearProfile { clear: true }
        };
        if current.weakened_by(label) {
            self.open_dialog(Dialog::sandbox_confirm(
                &worktree, &branch, args, &current, label,
            ));
        } else {
            self.send_sandbox_profile(worktree, args, fx);
        }
    }

    /// Send the catalog action that pins (or clears) a worktree's profile.
    pub(super) fn send_sandbox_profile(
        &mut self,
        worktree: String,
        args: ActionArgs,
        fx: &mut Vec<Effect>,
    ) {
        if self.outcome_blocks(Affects::Sessions) {
            return;
        }
        let req = self.surfaces.reqs.issue(ReqKind::SessionAction);
        fx.push(Effect::Net(NetCmd::SessionAction(Invoke {
            id: "sandbox-profile".to_string(),
            session: None,
            worktree: Some(worktree),
            args,
            req,
        })));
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
                let text = if id == "sandbox-profile" {
                    self.sandbox_saved_text(&reply)
                } else {
                    success_text(&id, &reply)
                };
                if id == "mark-all-read" {
                    // A toast only: an inbox entry would be the one unread row
                    // the clear just promised there is not.
                    self.surfaces.toasts.push(self.now, Level::Success, &text);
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

impl App {
    /// The TUI's words for a saved profile, over the daemon's reply (the
    /// worktree and the pin now in force, null once cleared).
    fn sandbox_saved_text(&self, reply: &serde_json::Value) -> String {
        let path = reply.get("worktree").and_then(serde_json::Value::as_str);
        let branch = path
            .and_then(|p| self.worktrees.iter().find(|w| w.path == p))
            .map_or_else(
                || path.unwrap_or("this worktree").to_string(),
                |w| w.branch.clone(),
            );
        let value = reply
            .get("profile")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("inherit");
        format!(
            "Saved isolation profile for {branch}: {value}. Applies to new panes; restart open panes."
        )
    }
}

/// What the toast says once the daemon answered a refresh request: the TUI's
/// own words for an off queue and for a pass already running.
fn pr_queue_refresh_text(reply: &serde_json::Value) -> String {
    let flag = |key: &str| reply.get(key).and_then(serde_json::Value::as_bool);
    if flag("configured") == Some(false) {
        "PR queue is off — set [pr_queue] enabled = true".into()
    } else if flag("driven_by_ui") == Some(true) {
        "The PR queue is driven by a terminal UI, not the daemon: refresh it there".into()
    } else if let Some(ms) = reply
        .get("retry_after_ms")
        .and_then(serde_json::Value::as_u64)
    {
        format!(
            "The PR queue was refreshed a moment ago; try again in {}s",
            ms.div_ceil(1000).max(1)
        )
    } else if flag("already_running") == Some(true) {
        "Already refreshing the PR queue…".into()
    } else {
        "Refreshing the PR queue…".into()
    }
}

/// What the toast says once the daemon confirmed `id`.
fn success_text(id: &str, reply: &serde_json::Value) -> String {
    match id {
        "mark-all-read" => "Notifications marked as read".into(),
        "fork-session" => "Session forked".into(),
        "open-in-ide" => "Opening the worktree in your editor".into(),
        "pr-queue-add" => reply
            .get("number")
            .and_then(serde_json::Value::as_u64)
            .map_or_else(
                || "Queued the pull request".into(),
                |n| format!("Queued PR #{n}"),
            ),
        "pr-queue-refresh" => pr_queue_refresh_text(reply),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_queue_toasts_use_the_tuis_words() {
        let queued = serde_json::json!({"number": 42, "repo_root": "/r"});
        assert_eq!(success_text("pr-queue-add", &queued), "Queued PR #42");
        assert_eq!(
            success_text("pr-queue-add", &serde_json::json!({})),
            "Queued the pull request"
        );
        let started =
            serde_json::json!({"configured": true, "started": true, "already_running": false});
        assert_eq!(
            success_text("pr-queue-refresh", &started),
            "Refreshing the PR queue…"
        );
        let joined =
            serde_json::json!({"configured": true, "started": false, "already_running": true});
        assert_eq!(
            success_text("pr-queue-refresh", &joined),
            "Already refreshing the PR queue…"
        );
        let ui = serde_json::json!({"configured": true, "started": false, "already_running": false, "driven_by_ui": true});
        assert_eq!(
            success_text("pr-queue-refresh", &ui),
            "The PR queue is driven by a terminal UI, not the daemon: refresh it there"
        );
        let cooling = serde_json::json!({"configured": true, "started": false, "already_running": false, "retry_after_ms": 12_500});
        assert_eq!(
            success_text("pr-queue-refresh", &cooling),
            "The PR queue was refreshed a moment ago; try again in 13s"
        );
        let off =
            serde_json::json!({"configured": false, "started": false, "already_running": false});
        assert_eq!(
            success_text("pr-queue-refresh", &off),
            "PR queue is off — set [pr_queue] enabled = true"
        );
    }
}
