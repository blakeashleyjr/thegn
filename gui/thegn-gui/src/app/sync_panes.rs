//! Decisions for the local `sync-panes` action (tmux `synchronize-panes`).
//!
//! Sync mirrors **typed** input (key presses and IME commits) from the focused
//! pane to the other interactive panes of one tab. Three rules keep a broadcast
//! from reaching a place the user did not look at:
//!
//! * **Observers are never a destination, and never a source.** An observer is
//!   a view; typing while one is focused sends nothing at all (it does not fall
//!   through to the interactive panes).
//! * **The scope is the tab, as it was when sync went on.** Switching tab, or a
//!   pane appearing that was not there (another client split, a restore), turns
//!   sync off with a notice. A pane going away is harmless and keeps it on.
//! * **Paste is never mirrored.** A paste can be large and multi-line; fanning
//!   it out to every shell on one chord is the mistake this guards against. It
//!   goes to the focused pane only, and the status line says so.

use thegn_ui_core::PaneId;
use thegn_ui_core::session::TabId;

/// What sync was switched on for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    /// The tab it covers.
    pub tab: TabId,
    /// Every pane (observers included) the tab had at that moment.
    pub panes: Vec<PaneId>,
}

/// Why sync turned itself off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// A different tab is shown (or there is none).
    TabChanged,
    /// A pane joined the tab after sync went on.
    PaneJoined,
}

impl Ended {
    /// The status text.
    pub fn notice(self) -> &'static str {
        match self {
            Self::TabChanged => "sync panes off: the tab changed",
            Self::PaneJoined => "sync panes off: a new pane joined this tab",
        }
    }
}

/// Whether `scope` still describes the shown tab: `active` is its id and
/// `current` the ids of the panes it now has.
pub fn check(scope: &Scope, active: Option<TabId>, current: &[PaneId]) -> Result<(), Ended> {
    if active != Some(scope.tab) {
        return Err(Ended::TabChanged);
    }
    if current.iter().any(|id| !scope.panes.contains(id)) {
        return Err(Ended::PaneJoined);
    }
    Ok(())
}

/// Where typed input goes. `focused` is the pane that has the keyboard and
/// `panes` every pane of the tab, each as `(id, interactive)`.
///
/// Sync off: the focused pane if it is interactive. Sync on: every interactive
/// pane, but only when the focused one is interactive too.
pub fn destinations(
    sync: bool,
    focused: (PaneId, bool),
    panes: impl IntoIterator<Item = (PaneId, bool)>,
) -> Vec<PaneId> {
    if !focused.1 {
        return Vec::new();
    }
    if !sync {
        return vec![focused.0];
    }
    panes
        .into_iter()
        .filter_map(|(id, interactive)| interactive.then_some(id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrored_input_never_targets_observers() {
        let all = [(1, true), (2, false), (3, true)];
        assert_eq!(destinations(true, (1, true), all), [1, 3]);
    }

    #[test]
    fn an_observer_is_never_a_source_either() {
        let all = [(1, true), (2, false), (3, true)];
        assert!(destinations(true, (2, false), all).is_empty());
        assert!(destinations(false, (2, false), all).is_empty());
    }

    #[test]
    fn without_sync_only_the_focused_interactive_pane_receives() {
        let all = [(1, true), (2, true)];
        assert_eq!(destinations(false, (2, true), all), [2]);
    }

    #[test]
    fn the_scope_holds_while_panes_only_leave() {
        let scope = Scope {
            tab: 7,
            panes: vec![1, 2, 3],
        };
        assert_eq!(check(&scope, Some(7), &[1, 2, 3]), Ok(()));
        assert_eq!(check(&scope, Some(7), &[1, 3]), Ok(()));
    }

    #[test]
    fn a_new_pane_or_another_tab_ends_it() {
        let scope = Scope {
            tab: 7,
            panes: vec![1, 2],
        };
        assert_eq!(check(&scope, Some(7), &[1, 2, 9]), Err(Ended::PaneJoined));
        assert_eq!(check(&scope, Some(8), &[1, 2]), Err(Ended::TabChanged));
        assert_eq!(check(&scope, None, &[]), Err(Ended::TabChanged));
    }
}
