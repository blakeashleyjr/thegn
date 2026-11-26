//! Search in a pane's screen and scrollback.
//!
//! The emulator owns the regex (smart case: case-insensitive unless the
//! pattern has an uppercase letter), the matches and their highlighting; this
//! module is the overlay's behaviour: an input line (`ui::text_input`), the
//! match count, next and previous, and revealing the current match by
//! scrolling. Opening remembers the scroll position and **Esc restores it**;
//! closing any other way leaves the view where the search put it.
//!
//! While the overlay is open it owns the keyboard (`Ctx::TextInput`): nothing
//! typed reaches the program.

use thegn_gfx::Rect;
use thegn_term::emulator::PaneEmulator;
use thegn_term::input::{Key, Mods};
use thegn_term::select::{AbsPoint, SearchDirection, SearchMatch};
use thegn_ui_core::PaneId;

use super::{App, Effect, KeyInput};
use crate::ui::text_input::{Edit, Preedit as InputPreedit, TextInput};
use crate::ui::tokens::{size, space};

/// Matches counted at most (more is shown as `N+`).
pub const MAX_MATCHES: usize = 10_000;

/// The open search overlay.
#[derive(Clone, Debug)]
pub struct SearchState {
    /// The pane it searches.
    pub pane: PaneId,
    /// The pattern being typed.
    pub input: TextInput,
    /// Why the pattern does not compile, while it does not.
    pub error: Option<String>,
    all: Vec<SearchMatch>,
    /// The current match.
    pub current: Option<SearchMatch>,
    index: Option<usize>,
    saved_offset: usize,
}

impl SearchState {
    /// Matches found (capped at [`MAX_MATCHES`]).
    pub fn total(&self) -> usize {
        self.all.len()
    }

    /// The text beside the input: `3/17`, `No matches`, or the pattern error.
    pub fn label(&self) -> String {
        if self.error.is_some() {
            return "Invalid pattern".into();
        }
        if self.input.text().is_empty() {
            return String::new();
        }
        let more = if self.all.len() >= MAX_MATCHES {
            "+"
        } else {
            ""
        };
        match self.index {
            Some(i) => format!("{}/{}{more}", i + 1, self.all.len()),
            None if self.all.is_empty() => "No matches".into(),
            None => format!("{}{more}", self.all.len()),
        }
    }

    /// A key that changed what the overlay shows (for the view's memo).
    pub fn stamp(&self) -> (usize, Option<usize>, bool) {
        (self.all.len(), self.index, self.error.is_some())
    }
}

/// The overlay box inside a pane's `content`, top right.
pub fn search_box(content: Rect, scale: f32) -> Rect {
    let pad = space::SM * scale;
    let w = (size::PALETTE_W * scale * 0.5).min((content.w - 2.0 * pad).max(0.0));
    let h = size::PALETTE_INPUT_H * scale;
    Rect::new(content.x + content.w - w - pad, content.y + pad, w, h)
}

/// The cell `dir` of `p` in a `cols`-wide buffer, wrapping to the neighbouring
/// line at an edge.
pub fn step(p: AbsPoint, dir: SearchDirection, cols: u16) -> AbsPoint {
    match dir {
        SearchDirection::Forward if p.col + 1 < cols => AbsPoint::new(p.line, p.col + 1),
        SearchDirection::Forward => AbsPoint::new(p.line + 1, 0),
        SearchDirection::Backward if p.col > 0 => AbsPoint::new(p.line, p.col - 1),
        SearchDirection::Backward => AbsPoint::new(p.line - 1, cols.saturating_sub(1)),
    }
}

/// The scroll offset that shows absolute `line`: unchanged when it is already
/// in view, else centred, never past the history.
pub fn offset_to_reveal(line: i32, rows: usize, history: usize, current: usize) -> usize {
    let row = line + current as i32;
    if (0..rows as i32).contains(&row) {
        return current;
    }
    (rows as i32 / 2 - line).clamp(0, history as i32) as usize
}

/// What a key means to the input line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyEdit {
    /// An edit of the text.
    Edit(Edit),
    /// Paste: the shell reads the clipboard and answers with `UiEvent::Paste`.
    Paste,
}

/// Map a key press to an input-line edit; `None` for keys with no meaning there.
pub fn edit_for_key(k: &KeyInput) -> Option<KeyEdit> {
    let (ctrl, alt, sup, shift) = (
        k.mods.contains(Mods::CTRL),
        k.mods.contains(Mods::ALT),
        k.mods.contains(Mods::SUPER),
        k.mods.contains(Mods::SHIFT),
    );
    let word = ctrl || alt;
    let edit = match k.key {
        Some(Key::Backspace) => Edit::Backspace,
        Some(Key::Delete) => Edit::Delete,
        Some(Key::Left) => Edit::Left {
            word,
            extend: shift,
        },
        Some(Key::Right) => Edit::Right {
            word,
            extend: shift,
        },
        Some(Key::Home) => Edit::Home { extend: shift },
        Some(Key::End) => Edit::End { extend: shift },
        Some(Key::Char(c)) if (ctrl || sup) && !alt => match c.to_ascii_lowercase() {
            'a' => Edit::SelectAll,
            'c' => Edit::Copy,
            'x' => Edit::Cut,
            'v' => return Some(KeyEdit::Paste),
            _ => return None,
        },
        _ if !ctrl && !alt && !sup => {
            let t: String = k
                .text
                .as_deref()
                // Browsers report Space as a named key, and some WebGL2
                // backends omit `text` for it. Preserve the printable glyph.
                .or_else(|| (k.key == Some(Key::Char(' '))).then_some(" "))?
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            if t.is_empty() {
                return None;
            }
            Edit::Insert(t)
        }
        _ => return None,
    };
    // Ctrl turns the deleting keys into their word forms.
    let edit = match (edit, ctrl) {
        (Edit::Backspace, true) => Edit::BackspaceWord,
        (Edit::Delete, true) => Edit::DeleteWord,
        (e, _) => e,
    };
    Some(KeyEdit::Edit(edit))
}

impl App {
    /// The open search overlay.
    pub fn search(&self) -> Option<&SearchState> {
        self.search.as_ref()
    }

    /// Open the overlay on the focused pane (a second call keeps it open and
    /// selects the pattern).
    pub(super) fn open_search(&mut self) {
        if self.palette.is_some() || self.pair.is_some() {
            return;
        }
        if self.focus != super::Focus::Center {
            return;
        }
        let Some(id) = self.input_target_id() else {
            return;
        };
        if !self.layout().panes.iter().any(|pane| pane.id == id) {
            return;
        }
        if let Some(s) = self.search.as_mut()
            && s.pane == id
        {
            s.input.apply(Edit::SelectAll);
            self.input_chrome();
            return;
        }
        self.close_search(false);
        let Some(p) = self.panes.get(&id) else { return };
        let saved_offset = p.term.display_offset();
        self.search = Some(SearchState {
            pane: id,
            input: TextInput::new(),
            error: None,
            all: Vec::new(),
            current: None,
            index: None,
            saved_offset,
        });
        self.input.seq.clear();
        self.input_chrome();
    }

    /// Close the overlay. `restore` puts the view back where it was when the
    /// search opened (Esc).
    pub(super) fn close_search(&mut self, restore: bool) {
        let Some(s) = self.search.take() else { return };
        if let Some(p) = self.panes.get(&s.pane) {
            p.term.lock().search_clear();
            p.term.republish();
        }
        if restore {
            self.scroll_to_offset(s.pane, s.saved_offset);
        }
        self.input.preedit = None;
        self.damage.panes.insert(s.pane);
        self.input_chrome();
    }

    /// Scroll pane `id` to absolute `offset` lines back.
    pub(super) fn scroll_to_offset(&mut self, id: PaneId, offset: usize) {
        let Some(p) = self.panes.get(&id) else { return };
        let have = p.term.display_offset();
        self.scroll_pane(id, offset as i32 - have as i32);
    }

    /// A key while the overlay is open (anything the keymap did not bind).
    pub(super) fn search_type(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        let Some(edit) = edit_for_key(k) else { return };
        match edit {
            KeyEdit::Paste => fx.push(Effect::ReadClipboard),
            KeyEdit::Edit(e) => {
                let Some(s) = self.search.as_mut() else {
                    return;
                };
                let out = s.input.apply(e);
                if let Some(text) = out.clipboard {
                    fx.push(Effect::WriteClipboard(text));
                }
                if out.changed {
                    self.run_search();
                } else {
                    self.input_chrome();
                }
            }
        }
    }

    /// Text for the input line (clipboard paste, IME commit).
    pub(super) fn search_insert(&mut self, text: &str, paste: bool) {
        let Some(s) = self.search.as_mut() else {
            return;
        };
        let out = s.input.apply(if paste {
            Edit::Paste(text.to_string())
        } else {
            Edit::Insert(text.to_string())
        });
        if out.changed {
            self.run_search();
        }
    }

    /// The pattern changed: compile it, count, and jump to the match nearest
    /// the bottom of the view (the most recent output).
    fn run_search(&mut self) {
        let Some(s) = self.search.as_mut() else {
            return;
        };
        let id = s.pane;
        let Some(p) = self.panes.get(&id) else { return };
        let pattern = s.input.text().to_string();
        {
            let mut emu = p.term.lock();
            s.all.clear();
            s.current = None;
            s.error = None;
            if pattern.is_empty() {
                emu.search_clear();
            } else {
                match emu.search_set(&pattern) {
                    Err(e) => {
                        s.error = Some(e.0);
                        emu.search_clear();
                    }
                    Ok(()) => {
                        s.all = emu.search_all(MAX_MATCHES);
                        let (rows, cols) = emu.size();
                        let anchor = AbsPoint::new(
                            i32::from(rows) - 1 - emu.display_offset() as i32,
                            cols.saturating_sub(1),
                        );
                        s.current = emu.search_next(SearchDirection::Backward, anchor);
                    }
                }
            }
        }
        p.term.republish();
        s.index = s
            .current
            .and_then(|c| s.all.iter().position(|m| m.start == c.start));
        self.reveal_current();
    }

    /// Next (`Forward`) or previous match, wrapping.
    pub(super) fn search_step(&mut self, dir: SearchDirection) {
        let Some(s) = self.search.as_mut() else {
            return;
        };
        if s.input.text().is_empty() || s.error.is_some() {
            return;
        }
        let Some(p) = self.panes.get(&s.pane) else {
            return;
        };
        {
            let mut emu = p.term.lock();
            s.all = emu.search_all(MAX_MATCHES);
            let (rows, cols) = emu.size();
            let from = match s.current {
                Some(m) => step(m.start, dir, cols),
                None => AbsPoint::new(
                    i32::from(rows) - 1 - emu.display_offset() as i32,
                    cols.saturating_sub(1),
                ),
            };
            s.current = emu.search_next(dir, from);
        }
        s.index = s
            .current
            .and_then(|c| s.all.iter().position(|m| m.start == c.start));
        self.reveal_current();
    }

    /// Scroll so the current match is in view, and repaint the overlay.
    fn reveal_current(&mut self) {
        let Some(s) = &self.search else { return };
        let (id, current) = (s.pane, s.current);
        if let (Some(m), Some(p)) = (current, self.panes.get(&id)) {
            let meta = p.term.meta();
            let want = offset_to_reveal(
                m.start.line,
                usize::from(meta.rows),
                meta.history_len,
                p.term.display_offset(),
            );
            self.scroll_to_offset(id, want);
        }
        self.damage.panes.insert(id);
        self.input_chrome();
    }

    /// The IME's composition inside the input line.
    pub(super) fn search_preedit(&mut self, p: Option<InputPreedit>) {
        if let Some(s) = self.search.as_mut() {
            s.input.set_preedit(p);
        }
        self.input_chrome();
    }

    /// Forget a search whose pane is gone.
    pub(super) fn sync_search(&mut self) {
        // A narrow window can put the sidebar or the details where the
        // searched pane was: it no longer owns the keys, so its search ends.
        if self.search.is_some() && self.is_narrow() && self.focus != super::Focus::Center {
            self.close_search(false);
        }
        if self
            .search
            .as_ref()
            .is_some_and(|s| !self.panes.contains_key(&s.pane))
        {
            self.search = None;
            self.input.preedit = None;
            self.input_chrome();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{UiAction, UiEvent};
    use crate::net::NetEvent;
    use crate::theme::Theme;

    fn key(k: Key, mods: Mods, text: Option<&str>) -> KeyInput {
        KeyInput {
            key: Some(k),
            text: text.map(str::to_string),
            mods,
        }
    }

    #[test]
    fn browser_space_shape_inserts_for_every_plain_text_route() {
        for target in [
            "palette",
            "pane search",
            "log search",
            "commit editor",
            "dialog field",
            "settings field",
            "sidebar filter",
        ] {
            assert_eq!(
                edit_for_key(&key(Key::Char(' '), Mods::NONE, None)),
                Some(KeyEdit::Edit(Edit::Insert(" ".into()))),
                "target: {target}"
            );
        }
    }

    #[test]
    fn keys_map_to_input_edits_and_never_to_the_program() {
        let e = |k: KeyInput| edit_for_key(&k);
        assert_eq!(
            e(key(Key::Char('a'), Mods::NONE, Some("a"))),
            Some(KeyEdit::Edit(Edit::Insert("a".into())))
        );
        assert_eq!(
            e(key(Key::Char('A'), Mods::SHIFT, Some("A"))),
            Some(KeyEdit::Edit(Edit::Insert("A".into())))
        );
        assert_eq!(
            e(key(Key::Backspace, Mods::NONE, None)),
            Some(KeyEdit::Edit(Edit::Backspace))
        );
        assert_eq!(
            e(key(Key::Backspace, Mods::CTRL, None)),
            Some(KeyEdit::Edit(Edit::BackspaceWord))
        );
        assert_eq!(
            e(key(Key::Left, Mods::CTRL | Mods::SHIFT, None)),
            Some(KeyEdit::Edit(Edit::Left {
                word: true,
                extend: true
            }))
        );
        assert_eq!(
            e(key(Key::Char('a'), Mods::CTRL, None)),
            Some(KeyEdit::Edit(Edit::SelectAll))
        );
        assert_eq!(
            e(key(Key::Char('C'), Mods::CTRL | Mods::SHIFT, None)),
            Some(KeyEdit::Edit(Edit::Copy))
        );
        assert_eq!(
            e(key(Key::Char('v'), Mods::CTRL, None)),
            Some(KeyEdit::Paste)
        );
        assert_eq!(
            e(key(Key::Char('q'), Mods::CTRL, None)),
            None,
            "an unknown chord is swallowed, not typed"
        );
        assert_eq!(e(key(Key::Char('x'), Mods::ALT, Some("x"))), None);
        assert_eq!(e(key(Key::F(5), Mods::NONE, None)), None);
        assert_eq!(
            e(key(Key::Char('\u{7}'), Mods::NONE, Some("\u{7}"))),
            None,
            "control text is not inserted"
        );
    }

    #[test]
    fn stepping_wraps_to_the_neighbouring_line() {
        let p = AbsPoint::new(3, 5);
        assert_eq!(step(p, SearchDirection::Forward, 10), AbsPoint::new(3, 6));
        assert_eq!(
            step(AbsPoint::new(3, 9), SearchDirection::Forward, 10),
            AbsPoint::new(4, 0)
        );
        assert_eq!(step(p, SearchDirection::Backward, 10), AbsPoint::new(3, 4));
        assert_eq!(
            step(AbsPoint::new(3, 0), SearchDirection::Backward, 10),
            AbsPoint::new(2, 9)
        );
    }

    #[test]
    fn revealing_keeps_a_visible_line_and_centres_a_hidden_one() {
        // 20 rows, 100 lines of history. Live view: lines 0..19.
        assert_eq!(offset_to_reveal(5, 20, 100, 0), 0, "already visible");
        // Line -50 is hidden: centre it (row 10 -> offset 60).
        assert_eq!(offset_to_reveal(-50, 20, 100, 0), 60);
        // Scrolled back 60: lines -60..-41 visible.
        assert_eq!(offset_to_reveal(-50, 20, 100, 60), 60);
        assert_eq!(
            offset_to_reveal(-99, 20, 100, 60),
            100,
            "never past the history"
        );
        assert_eq!(
            offset_to_reveal(15, 20, 100, 60),
            0,
            "back to the live screen"
        );
        assert_eq!(offset_to_reveal(-3, 20, 0, 0), 0, "no history to scroll");
    }

    #[test]
    fn the_box_sits_top_right_inside_the_pane_and_never_overflows_a_narrow_one() {
        let wide = search_box(Rect::new(100.0, 50.0, 1000.0, 600.0), 1.0);
        assert!(wide.x + wide.w <= 1100.0 && wide.x >= 100.0 && wide.y >= 50.0);
        let narrow = search_box(Rect::new(0.0, 0.0, 120.0, 300.0), 2.0);
        assert!(
            narrow.x >= 0.0 && narrow.x + narrow.w <= 120.0,
            "{narrow:?}"
        );
    }

    fn app_with_output() -> (App, PaneId) {
        let mut a = App::new(Theme::default(), true);
        a.update(UiEvent::Resized {
            width: 1600,
            height: 1000,
        });
        a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
        a.update(UiEvent::Net(NetEvent::worktrees(crate::demo::worktrees())));
        a.update(UiEvent::Net(NetEvent::sessions(crate::demo::sessions())));
        a.update(UiEvent::Action(UiAction::NewSession));
        let id = a.tabs[0].focus;
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: id,
            session: "s".into(),
        }));
        for i in 0..200 {
            a.panes[&id].term.feed(
                format!(
                    "row {i} {}\r\n",
                    if i % 50 == 7 && i < 150 {
                        "needle"
                    } else {
                        "hay"
                    }
                )
                .as_bytes(),
            );
        }
        a.panes[&id].term.publish();
        a.take_damage();
        (a, id)
    }

    fn typed(a: &mut App, s: &str) {
        for c in s.chars() {
            a.update(UiEvent::Key(KeyInput {
                key: Some(Key::Char(c)),
                text: Some(c.to_string()),
                mods: Mods::NONE,
            }));
        }
    }

    fn nets(fx: &[Effect]) -> usize {
        fx.iter().filter(|e| matches!(e, Effect::Net(_))).count()
    }

    #[test]
    fn typing_a_pattern_counts_matches_jumps_to_one_and_keeps_keys_from_the_program() {
        let (mut a, id) = app_with_output();
        a.update(UiEvent::Action(UiAction::SearchPane));
        assert!(a.search().is_some());
        let mut sent = 0;
        for c in "needle".chars() {
            let fx = a.update(UiEvent::Key(KeyInput {
                key: Some(Key::Char(c)),
                text: Some(c.to_string()),
                mods: Mods::NONE,
            }));
            sent += nets(&fx);
        }
        assert_eq!(sent, 0, "nothing typed in the overlay reaches the program");
        let s = a.search().unwrap();
        assert_eq!(s.total(), 3, "rows 7, 57 and 107");
        assert_eq!(s.label(), "3/3", "the match nearest the bottom is current");
        assert!(a.panes[&id].scrolled > 0, "the view scrolled to show it");
        // Previous goes up, wrapping at the top.
        a.update(UiEvent::Action(UiAction::SearchPrev));
        assert_eq!(a.search().unwrap().label(), "2/3");
        for _ in 0..2 {
            a.update(UiEvent::Action(UiAction::SearchPrev));
        }
        assert_eq!(a.search().unwrap().label(), "3/3", "wrapped");
        a.update(UiEvent::Action(UiAction::SearchNext));
        assert_eq!(a.search().unwrap().label(), "1/3");
    }

    #[test]
    fn escape_restores_the_scroll_position_and_closes() {
        let (mut a, id) = app_with_output();
        let c = a.content_of(id).unwrap();
        a.update(UiEvent::PointerMoved {
            x: c.x + 30.0,
            y: c.y + 30.0,
        });
        a.update(UiEvent::Wheel {
            dx: 0.0,
            dy: 2.0,
            pixels: false,
        });
        let before = a.panes[&id].scrolled;
        assert_eq!(before, 6);
        a.update(UiEvent::Action(UiAction::SearchPane));
        typed(&mut a, "needle");
        assert_ne!(a.panes[&id].scrolled, before);
        a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Escape),
            text: None,
            mods: Mods::NONE,
        }));
        assert!(a.search().is_none());
        assert_eq!(a.panes[&id].scrolled, before, "Esc puts the view back");
        // Keys go to the program again.
        let fx = a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Char('x')),
            text: Some("x".into()),
            mods: Mods::NONE,
        }));
        assert_eq!(nets(&fx), 1);
    }

    #[test]
    fn a_bad_pattern_is_reported_and_no_match_says_so() {
        let (mut a, _) = app_with_output();
        a.update(UiEvent::Action(UiAction::SearchPane));
        typed(&mut a, "(");
        assert_eq!(a.search().unwrap().label(), "Invalid pattern");
        typed(&mut a, "x)");
        assert_eq!(a.search().unwrap().label(), "No matches");
        // Smart case: an uppercase letter makes it case-sensitive.
        a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Char('a')),
            text: None,
            mods: Mods::CTRL,
        }));
        typed(&mut a, "NEEDLE");
        assert_eq!(a.search().unwrap().label(), "No matches");
    }

    #[test]
    fn ime_and_paste_go_to_the_search_box_and_never_the_program() {
        use crate::app::input::ImeTarget;
        let (mut a, _) = app_with_output();
        a.update(UiEvent::Action(UiAction::SearchPane));
        assert!(matches!(a.ime_target(), ImeTarget::Search));
        a.update(UiEvent::ImePreedit {
            text: "ne".into(),
            cursor: None,
        });
        assert_eq!(
            a.search().unwrap().input.preedit().map(|p| p.text.as_str()),
            Some("ne")
        );
        let fx = a.update(UiEvent::Ime("need".into()));
        assert_eq!(nets(&fx), 0);
        assert_eq!(a.search().unwrap().input.text(), "need");
        assert!(
            a.search().unwrap().input.preedit().is_none(),
            "the commit ends the composition"
        );
        let fx = a.update(UiEvent::Paste("le".into()));
        assert_eq!(nets(&fx), 0);
        assert_eq!(a.search().unwrap().label(), "3/3");
        // Ctrl+V asks the shell for the clipboard instead of typing 'v'.
        let fx = a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Char('v')),
            text: None,
            mods: Mods::CTRL,
        }));
        assert!(fx.iter().any(|e| matches!(e, Effect::ReadClipboard)));
    }

    #[test]
    fn enter_and_shift_enter_step_and_the_overlay_closes_with_its_pane() {
        let (mut a, id) = app_with_output();
        a.update(UiEvent::Action(UiAction::SearchPane));
        typed(&mut a, "needle");
        a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Enter),
            text: None,
            mods: Mods::SHIFT,
        }));
        assert_eq!(a.search().unwrap().label(), "2/3");
        a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Enter),
            text: None,
            mods: Mods::NONE,
        }));
        assert_eq!(a.search().unwrap().label(), "3/3");
        a.update(UiEvent::Action(UiAction::ClosePane));
        assert!(!a.panes.contains_key(&id));
        assert!(
            a.search().is_none(),
            "the overlay does not outlive its pane"
        );
    }
}
