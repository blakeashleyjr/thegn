//! IME composition state.

/// An in-progress composition (the "preedit"): text the IME is still editing,
/// shown at the caret but not yet sent anywhere.
///
/// While one exists the IME owns the keyboard: the app forwards no key events
/// ([`super::super::App`]'s `on_key` returns early), so a key that selects a
/// candidate or moves inside the composition never reaches the PTY. The final
/// text arrives as a commit and is delivered as ordinary text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preedit {
    /// The composing text.
    pub text: String,
    /// The IME's cursor inside `text`, as a byte range; `None` hides it.
    pub cursor: Option<(usize, usize)>,
}

impl Preedit {
    /// Byte offset at which a caret should be drawn inside `text` (the
    /// cursor's start, else the end).
    pub fn caret(&self) -> usize {
        self.cursor
            .map_or(self.text.len(), |(s, _)| s.min(self.text.len()))
    }
}

/// Where composition (and committed text) lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImeTarget {
    /// The palette's query line.
    Palette,
    /// The pane search overlay's input line.
    Search,
    /// The focused text field of the open dialog (new worktree, rename, ...).
    Dialog,
    /// The focused interactive pane's caret.
    Pane(thegn_ui_core::PaneId),
    /// Nowhere: composition is pointless (no text field has focus).
    Nowhere,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_caret_is_the_cursor_start_or_the_end_and_never_past_it() {
        let p = |text: &str, cursor| Preedit {
            text: text.into(),
            cursor,
        };
        assert_eq!(p("にほん", Some((3, 6))).caret(), 3);
        assert_eq!(p("にほん", None).caret(), 9);
        assert_eq!(p("ab", Some((9, 9))).caret(), 2);
    }
}
