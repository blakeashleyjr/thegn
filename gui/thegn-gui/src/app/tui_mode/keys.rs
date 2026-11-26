//! Keys for the hosted TUI: what a terminal emulator at xterm's
//! `modifyOtherKeys` level 2 sends, which is what thegn's TUI asks for.
//!
//! The TUI turns the mode on at startup (termwiz pushes level 2) and its chord
//! matching depends on it: with the legacy bytes Ctrl+Shift+P arrives as Ctrl+P
//! and Super is lost altogether. The shared encoder (`thegn_term::input`) is
//! byte-identical to the host's *child-pane* encoding and only knows the
//! Shift+Enter part of the mode, so TUI mode adds the rest here, for the one
//! pane that needs it: every character key held with Ctrl or Super is sent as
//! `CSI 27 ; <modifiers> ; <code> ~`. Everything else (arrows and other
//! functional keys with their `CSI 1 ; m X` forms, Alt+char as ESC-prefixed,
//! Shift+Enter, text) is the ordinary encoding.

use thegn_term::input::{Key, Mods, TermModes};

use crate::app::KeyInput;
use crate::app::input::pty_bytes;

/// The bytes for `k` typed into the TUI under `modes`.
pub fn tui_key_bytes(k: &KeyInput, modes: &TermModes) -> Option<Vec<u8>> {
    if modes.extended_keys
        && modes.kitty.is_empty()
        && let Some(bytes) = modify_other_keys(k)
    {
        return Some(bytes);
    }
    pty_bytes(k, modes)
}

/// `CSI 27 ; m ; code ~` for a character key with Ctrl or Super; `None` for any
/// other key. The code is the character the key makes: shifted letters are
/// upper case, as xterm sends them.
fn modify_other_keys(k: &KeyInput) -> Option<Vec<u8>> {
    let Key::Char(c) = k.key? else { return None };
    if !k.mods.contains(Mods::CTRL) && !k.mods.contains(Mods::SUPER) {
        return None;
    }
    let code = if k.mods.contains(Mods::SHIFT) && c.is_alphabetic() {
        c.to_uppercase().next().unwrap_or(c)
    } else {
        c
    };
    Some(format!("\x1b[27;{};{}~", modifier_param(k.mods), u32::from(code)).into_bytes())
}

/// xterm's modifier parameter: 1 + Shift 1 + Alt 2 + Ctrl 4 + Super 8.
fn modifier_param(mods: Mods) -> u8 {
    [
        (Mods::SHIFT, 1),
        (Mods::ALT, 2),
        (Mods::CTRL, 4),
        (Mods::SUPER, 8),
    ]
    .into_iter()
    .filter(|(m, _)| mods.contains(*m))
    .fold(1, |acc, (_, bit)| acc + bit)
}
