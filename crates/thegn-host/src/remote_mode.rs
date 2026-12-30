//! Remote mode: this terminal UI is a thin client of another machine's server.
//!
//! `thegn --connect …` (or `THEGN_CONNECT`, or the legacy control-address
//! alias) makes the whole process a client. It draws what the server streams,
//! keeps its own presentation state in a per-server client root, and must not
//! open the local state database or run `git` or a forge tool: those would
//! describe *this* machine on a screen that shows another one.
//!
//! The mode is decided once, before the configuration is admitted (admission
//! opens the database), from the pure
//! [`connect_target`](crate::control_handle::connect_target). Every local
//! subsystem then asks [`active`] at its own entry point. The core tripwire
//! ([`thegn_core::remote_tripwire`]) proves that none was missed.
//!
//! Input is fail-closed: only the actions in [`action_allowed`] and the sidebar
//! navigation keys in [`sidebar_key_allowed`] run. Everything else acts on a
//! local session that does not exist here, and says so.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};

use termwiz::input::KeyCode;

use crate::element::{Source, Zone};
use crate::handlers::sidebar_keys::SidebarOutcome;
use crate::keymap::Action;

const UNSET: u8 = 0;
const LOCAL: u8 = 1;
const REMOTE: u8 = 2;

static MODE: AtomicU8 = AtomicU8::new(UNSET);

#[cfg(test)]
thread_local! {
    /// Per-thread, so one test's remote mode never leaks into its neighbours.
    static TEST_MODE: std::cell::Cell<u8> = const { std::cell::Cell::new(UNSET) };
}

/// Decide the mode for this process and arm the tripwire when it is remote.
/// The first call wins.
pub(crate) fn set(remote: bool) {
    let mode = if remote { REMOTE } else { LOCAL };
    if MODE
        .compare_exchange(UNSET, mode, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        tracing::debug!(target: "thegn::remote", "remote mode was already decided; keeping it");
        return;
    }
    if remote {
        thegn_core::remote_tripwire::arm();
    }
}

/// Whether this process draws a remote server. `false` when nobody decided
/// (command-line verbs, the daemon, tests).
pub(crate) fn active() -> bool {
    #[cfg(test)]
    if TEST_MODE.with(std::cell::Cell::get) == REMOTE {
        return true;
    }
    MODE.load(Ordering::Relaxed) == REMOTE
}

/// Run `start` only in a process that owns its machine: a remote client starts
/// no local subsystem.
pub(crate) fn unless_remote<T>(start: impl FnOnce() -> T) -> Option<T> {
    (!active()).then(start)
}

/// Remote mode on this test's thread until the guard drops.
#[cfg(test)]
pub(crate) struct TestGuard;

#[cfg(test)]
pub(crate) fn set_for_test() -> TestGuard {
    TEST_MODE.with(|mode| mode.set(REMOTE));
    TestGuard
}

#[cfg(test)]
impl Drop for TestGuard {
    fn drop(&mut self) {
        TEST_MODE.with(|mode| mode.set(UNSET));
    }
}

/// Whether the launch selects a remote server. A selection that cannot be used
/// (a malformed peer name) still counts: the launch is about to refuse it, and
/// it must not touch local state on the way.
pub(crate) fn selected(connect_flag: Option<&str>) -> bool {
    let inputs = crate::control_handle::ambient_connect_inputs(connect_flag);
    !matches!(crate::control_handle::connect_target(&inputs), Ok(None))
}

/// Where this client keeps its own state for the server `daemon_id`:
/// `$XDG_STATE_HOME/thegn/clients/<daemon_id>/`. The id comes off the wire, so
/// it is reduced to one safe path component first.
pub(crate) fn client_root(daemon_id: &str) -> PathBuf {
    thegn_core::util::xdg_state_home()
        .join("thegn")
        .join("clients")
        .join(thegn_core::account::home_component(daemon_id))
}

/// Whether `action` works without a local session, database or repository.
pub(crate) fn action_allowed(action: &Action) -> bool {
    matches!(
        action,
        Action::Redraw
            | Action::Help
            | Action::Quit
            | Action::Detach
            | Action::FocusLeft
            | Action::FocusRight
            | Action::FocusUp
            | Action::FocusDown
            | Action::FocusSidebar
            | Action::ToggleSidebar
            | Action::SidebarNarrower
            | Action::SidebarWider
            | Action::TogglePanel
            | Action::SwitchMode(_)
            | Action::ToggleKeyLock
    )
}

/// The sidebar keys that only move, fold, filter or resize. The others may
/// resolve a local repository before they return an outcome.
pub(crate) fn sidebar_key_allowed(key: &KeyCode, filtering: bool) -> bool {
    filtering
        || crate::input::is_escape_key(key)
        || matches!(
            key,
            KeyCode::UpArrow
                | KeyCode::DownArrow
                | KeyCode::LeftArrow
                | KeyCode::RightArrow
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Enter
                | KeyCode::Char('j' | 'k' | 'h' | 'l' | 'g' | 'G' | '/' | '<' | '>' | '?')
        )
}

/// Drop a sidebar outcome that acts on local state. `None` means it was
/// refused and the caller should say so.
pub(crate) fn admit_sidebar_outcome(outcome: SidebarOutcome) -> Option<SidebarOutcome> {
    match outcome {
        SidebarOutcome::NotHandled
        | SidebarOutcome::Redraw
        | SidebarOutcome::Defocus
        | SidebarOutcome::Relayout
        | SidebarOutcome::ShowHelp
        | SidebarOutcome::CopyText(_) => Some(outcome),
        _ => None,
    }
}

/// Only the center and the sidebar take the keyboard: the other zones open
/// local detail views. Returns whether the focus moved.
pub(crate) fn clamp_focus(focus: &mut crate::focus::FocusState) -> bool {
    use crate::focus::Zone;
    if matches!(focus.zone, Zone::Center | Zone::Sidebar) {
        return false;
    }
    focus.zone = Zone::Center;
    true
}

/// The status line for a refused action or key.
pub(crate) fn blocked_status() -> String {
    gap_text(ISSUE)
}

/// The issue that owns closing the gaps. No per-zone follow-up exists yet.
const ISSUE: &str = "THE-3732";

/// The zones a remote client cannot draw yet, each with the issue to follow.
/// Exactly the zones whose [`Zone::remote_source`] is [`Source::Seat`];
/// `test/remote-zones-ratchet.txt` pins the same set and only shrinks.
pub(crate) const REMOTE_GAP: &[(Zone, &str)] = &[(Zone::Panel, ISSUE), (Zone::Center, ISSUE)];

/// The placeholder text for `zone`, when this process is remote and the server
/// does not stream the zone.
pub(crate) fn placeholder(zone: Zone) -> Option<String> {
    if !active() || zone.remote_source() != Source::Seat {
        return None;
    }
    let issue = REMOTE_GAP
        .iter()
        .find(|(gap, _)| *gap == zone)
        .map_or(ISSUE, |(_, issue)| *issue);
    Some(gap_text(issue))
}

fn gap_text(issue: &str) -> String {
    crate::i18n_surface::remote_gap(issue)
}

/// Draw `text` as one dim line in the middle of `rect`, wrapped when the zone
/// is narrower than the sentence.
pub(crate) fn draw_placeholder(
    surface: &mut termwiz::surface::Surface,
    rect: crate::compositor::Rect,
    text: &str,
) {
    use crate::seg::{Line, Tok, seg};
    use thegn_core::theme::PaletteSlot as S;
    if rect.rows == 0 || rect.cols == 0 {
        return;
    }
    let wrapped = crate::detail::wrap_full_text(text, rect.cols.saturating_sub(4).max(1));
    let top = rect.rows.saturating_sub(wrapped.len()) / 2;
    let lines: Vec<Line> = (0..rect.rows)
        .map(
            |row| match row.checked_sub(top).and_then(|i| wrapped.get(i)) {
                Some(line) => {
                    let used = unicode_width::UnicodeWidthStr::width(line.as_str());
                    let indent = " ".repeat(rect.cols.saturating_sub(used) / 2);
                    Line::segs(vec![seg(Tok::Slot(S::Dim), format!("{indent}{line}"))])
                }
                None => Line::Blank,
            },
        )
        .collect();
    crate::seg::draw_lines(surface, rect, &lines, Tok::Slot(S::Panel));
}

/// One line at shutdown with the tripwire's counts, so a run can be checked
/// from its log.
pub(crate) fn report() {
    if !active() {
        return;
    }
    let counts = thegn_core::remote_tripwire::counts();
    tracing::info!(
        target: "thegn::remote",
        db_opens = counts.db_opens,
        git = counts.git,
        forge = counts.forge,
        sites = ?thegn_core::remote_tripwire::sites(),
        "remote mode local-access counts"
    );
}

#[cfg(test)]
#[path = "remote_mode_tests.rs"]
mod tests;
