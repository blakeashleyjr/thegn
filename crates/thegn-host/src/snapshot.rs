//! Persist-time capture of live pane state into the session model.
//!
//! Just before [`crate::session::Session::persist`] writes the layout, these
//! helpers copy each live leaf pane's out-of-band state — working directory,
//! foreground command, provider exec session, and a bounded scrollback tail —
//! into its `Tab` so the next resurrect can respawn faithfully. Only
//! materialized (live) leaves are touched; tabs that were never opened keep the
//! hints they resurrected with. All four are cheap `/proc` reads / in-memory
//! copies run only at persist time, never on the render loop.

use crate::panes::Panes;
use crate::session::Session;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The `[session] scrollback_lines` cap, installed at startup and on config
/// reload (the caps.rs / `PANE_HPAD` holder pattern). Capture used to re-load
/// and re-parse the layered config from DISK on every call — and
/// `capture_pane_state` runs ON the event loop at workspace-switch time, so
/// that was file I/O + a double TOML parse on the switch's critical path.
/// Seeded with the config default so a capture before `set_scrollback_lines`
/// (never happens in practice) behaves like an unconfigured install.
static SCROLLBACK_LINES: AtomicUsize = AtomicUsize::new(500);

/// Install the effective `[session] scrollback_lines` (startup + config reload).
pub(crate) fn set_scrollback_lines(n: usize) {
    SCROLLBACK_LINES.store(n, Ordering::Relaxed);
}

/// Capture every live pane's cwd, foreground command, provider session, and
/// scrollback tail into the session model, ready for [`Session::persist`].
pub(crate) fn capture_pane_state(session: &mut Session, panes: &Panes) {
    capture_pane_cwds(session, panes);
    capture_pane_cmds(session, panes);
    capture_pane_sessions(session, panes);
    capture_pane_scrollback(session, panes, SCROLLBACK_LINES.load(Ordering::Relaxed));
}

/// Capture the in-memory state needed to reattach after a terminal disappears.
/// This intentionally avoids cwd and foreground-process inspection: teardown
/// runs on the event loop and must not scan `/proc`.
pub(crate) fn capture_terminal_loss_state(session: &mut Session, panes: &Panes) {
    capture_pane_sessions(session, panes);
    capture_pane_scrollback(session, panes, SCROLLBACK_LINES.load(Ordering::Relaxed));
}

/// Record a pane's announced daemon session as soon as output proves the relay
/// is live, so a client killed before graceful shutdown can still reattach.
/// Returns whether the persisted association changed.
pub(crate) fn capture_pane_session(session: &mut Session, panes: &Panes, pane_id: u32) -> bool {
    let Some(provider_session) = panes
        .table
        .get(&pane_id)
        .and_then(|pane| pane.provider_session())
    else {
        return false;
    };
    for group in &mut session.worktrees {
        for tab in &mut group.tabs {
            if tab.center.pane_ids().contains(&pane_id) {
                if tab.pane_sessions.get(&pane_id) == Some(&provider_session) {
                    return false;
                }
                tab.pane_sessions.insert(pane_id, provider_session);
                return true;
            }
        }
    }
    false
}

/// Capture each live pane's current working directory into its tab's
/// `pane_cwds` so the next resurrect respawns panes where they were. Cheap: one
/// O(1) cwd lookup per live pane (`platform::proc::cwd_of`).
fn capture_pane_cwds(session: &mut Session, panes: &Panes) {
    for g in &mut session.worktrees {
        for tab in &mut g.tabs {
            for id in tab.center.pane_ids() {
                if let Some(p) = panes.table.get(&id)
                    && let Some(cwd) = p.cwd()
                {
                    store_cwd_hint(&mut tab.pane_cwds, id, &cwd);
                }
            }
        }
    }
}

fn store_cwd_hint(
    pane_cwds: &mut std::collections::BTreeMap<u32, String>,
    id: u32,
    cwd: &std::path::Path,
) {
    if let Some(cwd) = cwd.to_str() {
        pane_cwds.insert(id, cwd.to_owned());
    } else {
        pane_cwds.remove(&id);
    }
}

/// Capture each live pane's foreground command into its tab's `pane_cmds` so a
/// resurrected or crashed pane can offer to relaunch it. An idle shell prompt
/// clears any stale entry, so the hint always reflects what was last running.
/// A pane that has not reached its saved session knows neither: its entry stays.
fn capture_pane_cmds(session: &mut Session, panes: &Panes) {
    for g in &mut session.worktrees {
        for tab in &mut g.tabs {
            for id in tab.center.pane_ids() {
                let Some(p) = panes.table.get(&id) else {
                    continue;
                };
                if p.saved_session_unreached() {
                    continue;
                }
                match p.foreground_command() {
                    Some(cmd) => {
                        tab.pane_cmds.insert(id, cmd);
                    }
                    None => {
                        tab.pane_cmds.remove(&id);
                    }
                }
            }
        }
    }
}

/// Capture each live `Stream` pane's provider session into its tab's
/// `pane_sessions` so a restart reattaches the live remote session (replaying
/// scrollback) instead of opening a fresh shell. A pane that isn't a native-exec
/// stream — or whose session id hasn't been announced — clears any stale entry.
pub(crate) fn capture_pane_sessions(session: &mut Session, panes: &Panes) {
    for g in &mut session.worktrees {
        for tab in &mut g.tabs {
            for id in tab.center.pane_ids() {
                let Some(p) = panes.table.get(&id) else {
                    continue;
                };
                match p.provider_session() {
                    Some(ps) => {
                        tab.pane_sessions.insert(id, ps);
                    }
                    None => {
                        tab.pane_sessions.remove(&id);
                    }
                }
            }
        }
    }
}

/// Capture a bounded plain-text scrollback tail of each live **host PTY or
/// daemon-backed** pane into its tab's `pane_scrollback`, so a resurrected
/// pane repaints its recent history instead of a blank screen. Remote
/// native-exec streams replay scrollback server-side on reattach, so their
/// tail is not stored (any stale entry is cleared) — but a daemon pane's tail
/// IS stored: after a reboot the daemon is gone and the reattach falls back
/// to a fresh shell, which repaints this tail. `max_lines == 0` disables
/// capture (blank restore, as before). A pane that has not reached its saved
/// session has shown at most the relay's error, so its entry stays.
fn capture_pane_scrollback(session: &mut Session, panes: &Panes, max_lines: usize) {
    for g in &mut session.worktrees {
        for tab in &mut g.tabs {
            for id in tab.center.pane_ids() {
                let Some(p) = panes.table.get(&id) else {
                    continue;
                };
                if p.saved_session_unreached() {
                    continue;
                }
                // A remote stream pane replays its own scrollback on reattach
                // — don't double-store the host-side mirror.
                let replays_server_side = !p.is_daemon_backed() && p.provider_session().is_some();
                let tail = if max_lines == 0 || replays_server_side {
                    String::new()
                } else {
                    p.history_tail(max_lines)
                };
                if tail.is_empty() {
                    tab.pane_scrollback.remove(&id);
                } else {
                    tab.pane_scrollback.insert(id, tail);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::PaneEvent;
    use crate::session::{GroupKind, WorktreeGroup};
    use tokio::sync::mpsc as tokio_mpsc;

    #[test]
    fn announced_daemon_session_is_captured_before_layout_persist() {
        let mut session = Session {
            id: "workspace".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
            active: 0,
        };
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(8);
        let mut panes = Panes::new(tx);
        panes.table.insert(
            1,
            crate::pane::PtyPane::test_daemon_stream(ctrl_tx, "session-live".into(), 24, 80),
        );
        session.worktrees[0].tabs[0].center = crate::center::CenterTree::Leaf(1);

        assert!(capture_pane_session(&mut session, &panes, 1));
        assert_eq!(
            session.worktrees[0].tabs[0]
                .pane_sessions
                .get(&1)
                .map(|persisted| persisted.session.as_str()),
            Some("session-live")
        );
        assert!(!capture_pane_session(&mut session, &panes, 1));
    }

    #[test]
    fn non_utf8_cwd_is_not_saved_as_a_lossy_hint() {
        let cwd = std::path::PathBuf::from(
            crate::platform::config_file_capture::invalid_native_string(),
        );
        if cwd.to_str().is_some() {
            // Unsupported platforms use a UTF-8 fallback fixture.
            return;
        }
        let mut pane_cwds = std::collections::BTreeMap::from([(7, "/old/path".to_owned())]);

        store_cwd_hint(&mut pane_cwds, 7, &cwd);

        assert!(!pane_cwds.contains_key(&7), "stale cwd hint is removed");
    }
}
