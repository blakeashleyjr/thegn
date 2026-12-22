//! The sidebar's one-letter keys, as ordinary bindings.
//!
//! They live in their own table so the sidebar's vocabulary (the TUI's: `n`
//! new worktree, `f` file, `r` rename, `p` pin, `d` close, `m` menu, `/`
//! filter) reads in one place. (Rename is `r` only: the TUI's `F2` is the GUI's
//! latency key.) They are bound in the sidebar context only, so
//! none of them can reach a program; the two reorder chords the TUI binds
//! globally (`Ctrl+Alt+Up/Down`) are global here too, but yield to a program
//! that is being typed into.

use thegn_term::input::{Key, Mods};

use super::UiAction;
use super::chord::{Chord, Step};
use super::keymap::{Binding, Ctxs, Source};

/// The sidebar's default bindings.
pub fn defaults() -> Vec<Binding> {
    let mut v = Vec::new();
    let mut add = |c: Chord, when: Ctxs, yields: bool, action: UiAction| {
        v.push(Binding {
            seq: vec![Step::Chord(c)],
            when,
            mode: None,
            yields,
            action,
            source: Source::Default,
        });
    };
    let (none, shift) = (Mods::NONE, Mods::SHIFT);
    for (c, a) in [
        (Chord::ch(none, 'n'), UiAction::NewWorktree),
        (Chord::ch(shift, 'n'), UiAction::NewProject),
        (Chord::ch(none, 'b'), UiAction::BranchWorktree),
        (Chord::ch(none, 'f'), UiAction::MoveWorktreeToFolder),
        (Chord::ch(none, 'r'), UiAction::RenameItem),
        (Chord::ch(none, 'p'), UiAction::TogglePin),
        (Chord::ch(none, 'd'), UiAction::CloseWorktree),
        (Chord::named(none, Key::Delete), UiAction::CloseWorktree),
        (Chord::ch(none, 'm'), UiAction::SidebarMenu),
        (Chord::ch(none, '/'), UiAction::SidebarFilter),
        (Chord::ch(none, 'c'), UiAction::CopyWorktreePath),
        (Chord::named(shift, Key::Up), UiAction::MoveItemUp),
        (Chord::named(shift, Key::Down), UiAction::MoveItemDown),
    ] {
        add(c, Ctxs::CHROME, false, a);
    }
    let ctrl_alt = Mods::CTRL | Mods::ALT;
    add(
        Chord::named(ctrl_alt, Key::Up),
        Ctxs::GLOBAL,
        true,
        UiAction::MoveItemUp,
    );
    add(
        Chord::named(ctrl_alt, Key::Down),
        Ctxs::GLOBAL,
        true,
        UiAction::MoveItemDown,
    );
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Keymap;

    #[test]
    fn the_sidebar_keys_bind_only_in_the_sidebar_and_collide_with_nothing() {
        let table = defaults();
        for (i, a) in table.iter().enumerate() {
            for b in &table[i + 1..] {
                assert!(
                    a.seq != b.seq || a.when != b.when,
                    "{:?} and {:?} share a trigger",
                    a.action,
                    b.action
                );
            }
        }
        // One-letter keys are sidebar-only; only the two Ctrl+Alt chords are global.
        assert_eq!(table.iter().filter(|b| b.when == Ctxs::GLOBAL).count(), 2);
        let km = Keymap::new();
        let n = Step::Chord(Chord::ch(Mods::NONE, 'n'));
        let on_n: Vec<&UiAction> = km
            .bindings()
            .iter()
            .filter(|b| b.when.has(crate::actions::Ctx::Chrome) && b.seq == vec![n])
            .map(|b| &b.action)
            .collect();
        // 'n' creates a worktree in the sidebar; `+` is what opens a shell there.
        assert_eq!(on_n, [&UiAction::NewWorktree]);
        assert!(
            km.bindings()
                .iter()
                .any(|b| b.action == UiAction::Sidebar(crate::actions::SidebarKey::NewSession))
        );
    }
}
