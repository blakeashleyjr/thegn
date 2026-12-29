//! What a key press means to an open surface (help, settings, keymap, inbox).
//!
//! A surface owns the keyboard while it is open; the keymap is bypassed except
//! for the chords that open or close surfaces ([`toggle_action`]). The mapping
//! is one pure function so every surface reads the same keys the same way and
//! a test can pin them.

use thegn_term::input::{Key, Mods};

use crate::actions::{Binding, Chord, Keymap, Step, UiAction};
use crate::app::KeyInput;
use crate::app::search::{KeyEdit, edit_for_key};
use crate::ui::text_input::Edit;

/// A surface key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OKey {
    /// Esc: close (or clear, first, where a surface has a query).
    Close,
    /// Enter.
    Enter,
    /// Up.
    Up,
    /// Down.
    Down,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// Ctrl+Home: the first entry.
    Top,
    /// Ctrl+End: the last entry.
    Bottom,
    /// Left (no modifier).
    Left,
    /// Right (no modifier).
    Right,
    /// Tab.
    Tab,
    /// Shift+Tab.
    BackTab,
    /// Alt+Left: back in the help's history.
    Back,
    /// Alt+Right: forward.
    Forward,
    /// Space (activates a focused control; typed into a query elsewhere).
    Space,
    /// An edit of the query line.
    Edit(Edit),
    /// Paste: the shell reads the clipboard and answers with a paste event.
    Paste,
}

/// Map a key press; `None` for keys a surface ignores.
pub fn okey(k: &KeyInput) -> Option<OKey> {
    let m = k.mods;
    let (ctrl, alt, shift, sup) = (
        m.contains(Mods::CTRL),
        m.contains(Mods::ALT),
        m.contains(Mods::SHIFT),
        m.contains(Mods::SUPER),
    );
    let plain = !ctrl && !alt && !sup;
    match k.key {
        Some(Key::Escape) => return Some(OKey::Close),
        Some(Key::Enter) if !ctrl && !alt => return Some(OKey::Enter),
        Some(Key::Up) if plain => return Some(OKey::Up),
        Some(Key::Down) if plain => return Some(OKey::Down),
        Some(Key::PageUp) if plain => return Some(OKey::PageUp),
        Some(Key::PageDown) if plain => return Some(OKey::PageDown),
        Some(Key::Home) if ctrl && !alt => return Some(OKey::Top),
        Some(Key::End) if ctrl && !alt => return Some(OKey::Bottom),
        Some(Key::Tab) if shift && plain => return Some(OKey::BackTab),
        Some(Key::Tab) if plain => return Some(OKey::Tab),
        Some(Key::Left) if alt && !ctrl => return Some(OKey::Back),
        Some(Key::Right) if alt && !ctrl => return Some(OKey::Forward),
        Some(Key::Left) if plain && !shift => return Some(OKey::Left),
        Some(Key::Right) if plain && !shift => return Some(OKey::Right),
        Some(Key::Char(' ')) if plain && !shift => return Some(OKey::Space),
        _ => {}
    }
    match edit_for_key(k)? {
        KeyEdit::Edit(e) => Some(OKey::Edit(e)),
        KeyEdit::Paste => Some(OKey::Paste),
    }
}

/// The action of the binding that `key` + `mods` trigger by itself (one
/// chord, no leader), when it is one of the actions that open or close a
/// surface. Looked up in the live keymap so a user's rebinding works.
pub fn toggle_action(km: &Keymap, key: Key, mods: Mods) -> Option<UiAction> {
    let press = Chord::press(key, mods);
    let folded = press.super_as_ctrl();
    km.bindings().iter().find_map(|b: &Binding| {
        let [Step::Chord(c)] = b.seq.as_slice() else {
            return None;
        };
        let hit = *c == press || Some(*c) == folded;
        // Mode-scoped (Vim, Emacs) bindings are not surface toggles here.
        (hit && b.mode.is_none() && is_surface_action(&b.action)).then(|| b.action.clone())
    })
}

/// Whether `a` opens (or toggles) a surface.
pub fn is_surface_action(a: &UiAction) -> bool {
    matches!(
        a,
        UiAction::OpenHelp
            | UiAction::OpenSettings
            | UiAction::OpenKeymap
            | UiAction::OpenInbox
            | UiAction::ShowDiff
            | UiAction::OpenCi
            | UiAction::CiTrigger
            | UiAction::CiRerun
            | UiAction::CiCancel
            | UiAction::OpenPr
            | UiAction::OpenMergeQueue
            | UiAction::OpenPrQueue
            | UiAction::OpenUsage
            | UiAction::OpenMonitor
            | UiAction::OpenPipelineBoard
            | UiAction::OpenShares
            | UiAction::OpenCalendar
            | UiAction::MediaOpenPanel
            | UiAction::ThemeBuilderOpen
            | UiAction::SetupWizard
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: Key, mods: Mods) -> KeyInput {
        KeyInput {
            key: Some(k),
            text: None,
            mods,
        }
    }

    fn typed(c: char) -> KeyInput {
        KeyInput {
            key: Some(Key::Char(c)),
            text: Some(c.to_string()),
            mods: Mods::NONE,
        }
    }

    #[test]
    fn navigation_keys_and_their_modified_forms() {
        let n = Mods::NONE;
        assert_eq!(okey(&key(Key::Escape, n)), Some(OKey::Close));
        assert_eq!(okey(&key(Key::Enter, n)), Some(OKey::Enter));
        assert_eq!(okey(&key(Key::Up, n)), Some(OKey::Up));
        assert_eq!(okey(&key(Key::PageDown, n)), Some(OKey::PageDown));
        assert_eq!(okey(&key(Key::Home, Mods::CTRL)), Some(OKey::Top));
        assert_eq!(okey(&key(Key::End, Mods::CTRL)), Some(OKey::Bottom));
        assert_eq!(okey(&key(Key::Tab, n)), Some(OKey::Tab));
        assert_eq!(okey(&key(Key::Tab, Mods::SHIFT)), Some(OKey::BackTab));
        assert_eq!(okey(&key(Key::Left, Mods::ALT)), Some(OKey::Back));
        assert_eq!(okey(&key(Key::Right, Mods::ALT)), Some(OKey::Forward));
        assert_eq!(okey(&key(Key::Left, n)), Some(OKey::Left));
        // Shift+Left extends the query's selection: an edit, not a step.
        assert!(matches!(
            okey(&key(Key::Left, Mods::SHIFT)),
            Some(OKey::Edit(Edit::Left { extend: true, .. }))
        ));
        assert_eq!(okey(&key(Key::Char(' '), n)), Some(OKey::Space));
        assert_eq!(okey(&key(Key::F(5), n)), None);
    }

    #[test]
    fn text_and_clipboard_keys_edit_the_query() {
        assert_eq!(
            okey(&typed('x')),
            Some(OKey::Edit(Edit::Insert("x".into())))
        );
        assert_eq!(
            okey(&key(Key::Backspace, Mods::NONE)),
            Some(OKey::Edit(Edit::Backspace))
        );
        assert_eq!(okey(&key(Key::Char('v'), Mods::CTRL)), Some(OKey::Paste));
        assert_eq!(
            okey(&key(Key::Char('a'), Mods::CTRL)),
            Some(OKey::Edit(Edit::SelectAll))
        );
        assert_eq!(
            okey(&key(Key::Home, Mods::NONE)),
            Some(OKey::Edit(Edit::Home { extend: false }))
        );
    }

    #[test]
    fn only_the_surface_chords_pass_through_the_keymap() {
        let km = Keymap::new();
        let cs = Mods::CTRL | Mods::SHIFT;
        assert_eq!(
            toggle_action(&km, Key::F(1), Mods::NONE),
            Some(UiAction::OpenHelp)
        );
        assert_eq!(
            toggle_action(&km, Key::Char(','), Mods::CTRL),
            Some(UiAction::OpenSettings)
        );
        assert_eq!(
            toggle_action(&km, Key::Char(','), Mods::SUPER),
            Some(UiAction::OpenSettings),
            "Cmd+, on a Mac"
        );
        // The palette's chords are bound too, but they are not surfaces' to take.
        assert_eq!(toggle_action(&km, Key::Char('P'), cs), None);
        assert_eq!(toggle_action(&km, Key::Char('x'), Mods::NONE), None);
        assert!(
            is_surface_action(&UiAction::OpenInbox) && !is_surface_action(&UiAction::OpenPalette)
        );
    }
}
