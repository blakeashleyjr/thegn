//! Local lifecycle actions whose behavior does not need a daemon request.

use super::{App, Effect};
use crate::actions::UiAction;

/// Handle this lane's local lifecycle action. `detach` is the GUI's quit
/// effect: it sends the daemon nothing (no kill, no close), so daemon-backed
/// sessions keep running after the client goes. The shell decides what "goes"
/// means: the desktop exits, the browser returns to its landing state (see
/// [`crate::detach`]).
pub(super) fn dispatch(app: &mut App, action: &UiAction, effects: &mut Vec<Effect>) -> bool {
    if *action != UiAction::Detach {
        return false;
    }
    effects.push(Effect::Quit);
    app.urgent = true;
    true
}

#[cfg(test)]
mod tests {
    use super::super::{KeyInput, UiEvent};
    use super::*;
    use crate::theme::Theme;
    use thegn_term::input::{Key, Mods};

    fn key(key: Key, text: Option<&str>) -> UiEvent {
        UiEvent::Key(KeyInput {
            key: Some(key),
            text: text.map(str::to_owned),
            mods: Mods::NONE,
        })
    }

    #[test]
    fn detach_keeps_the_tui_id_and_help_label() {
        let action = UiAction::from_id("detach").expect("TUI action id");
        assert_eq!(action, UiAction::Detach);
        assert_eq!(action.tui_id(), Some("detach"));
        assert_eq!(action.label(), "Detach — quit, keep panes running");
    }

    #[test]
    fn palette_keyboard_detaches_demo_client_and_keeps_the_action_palette_only() {
        let mut app = App::new(Theme::default(), true);
        app.update(UiEvent::Key(KeyInput {
            key: Some(Key::Char(' ')),
            text: Some(" ".into()),
            mods: Mods::CTRL,
        }));
        assert!(
            app.palette.is_some(),
            "Ctrl+Space opens the command palette"
        );
        for ch in "detach".chars() {
            app.update(key(Key::Char(ch), Some(&ch.to_string())));
        }
        // "Close pane (detach)" ranks above it for this query; step to it.
        let at = app
            .palette
            .as_ref()
            .and_then(|p| p.items.iter().position(|i| i.action == UiAction::Detach))
            .expect("the palette offers detach");
        for _ in 0..at {
            app.update(key(Key::Down, None));
        }
        let item = app.palette.as_ref().and_then(|p| p.items.get(p.selected));
        assert_eq!(item.map(|i| i.action.clone()), Some(UiAction::Detach));
        assert!(
            item.is_some_and(|i| i.hint.is_none()),
            "no TUI default chord"
        );

        let effects = app.update(key(Key::Enter, None));
        assert!(effects.iter().any(|e| matches!(e, Effect::Quit)));
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Net(_))),
            "detach tells the daemon nothing: its sessions keep running"
        );
        assert!(app.demo, "the action is available in demo mode");
    }
}
