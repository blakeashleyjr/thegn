//! A text input that defaults to one line and can opt into a compact
//! multi-line editor.
//!
//! The model ([`TextInput`]) is pure: a string, a caret and an optional
//! selection anchor (byte offsets, always on char boundaries), plus an IME
//! **preedit** slot that is drawn but not part of the text. Clipboard is a
//! hook, not a dependency: `Copy`/`Cut` return the text for the shell to put
//! on the system clipboard and `Paste` takes text the shell read.

use std::ops::Range;

use thegn_gfx::Rect;

use super::painter::Painter;
use super::tokens::{Type, border, size};

/// IME composition in progress: shown at the caret, not yet committed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preedit {
    /// The composing text.
    pub text: String,
    /// The IME's own cursor within it (byte offsets), if it reports one.
    pub cursor: Option<(usize, usize)>,
}

/// An editing operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// Type text (replaces the selection).
    Insert(String),
    /// Backspace.
    Backspace,
    /// Delete forward.
    Delete,
    /// Ctrl+Backspace.
    BackspaceWord,
    /// Ctrl+Delete.
    DeleteWord,
    /// Move left, by word, extending the selection.
    Left {
        /// By word.
        word: bool,
        /// Shift held.
        extend: bool,
    },
    /// Move right.
    Right {
        /// By word.
        word: bool,
        /// Shift held.
        extend: bool,
    },
    /// Move to the start.
    Home {
        /// Shift held.
        extend: bool,
    },
    /// Move to the end.
    End {
        /// Shift held.
        extend: bool,
    },
    /// Select everything.
    SelectAll,
    /// Copy the selection.
    Copy,
    /// Cut the selection.
    Cut,
    /// Paste clipboard text (newlines become spaces: it is one line).
    Paste(String),
}

/// What an edit did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The text changed.
    pub changed: bool,
    /// Text for the system clipboard (copy, cut).
    pub clipboard: Option<String>,
}

/// The input's model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    text: String,
    caret: usize,
    anchor: usize,
    preedit: Option<Preedit>,
    multiline: bool,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl TextInput {
    /// An empty input.
    pub fn new() -> Self {
        Self::default()
    }

    /// An input holding `text`, caret at the end.
    pub fn with_text(text: &str) -> Self {
        Self {
            text: text.to_string(),
            caret: text.len(),
            anchor: text.len(),
            preedit: None,
            multiline: false,
        }
    }

    /// Allow newline insertion and preserve pasted line breaks.
    pub fn set_multiline(&mut self, multiline: bool) {
        self.multiline = multiline;
    }

    /// The text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The caret's byte offset.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The selected byte range (empty when there is no selection).
    pub fn selection(&self) -> Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    /// The composing text, if any.
    pub fn preedit(&self) -> Option<&Preedit> {
        self.preedit.as_ref()
    }

    /// Set or clear the IME preedit (cleared on commit).
    pub fn set_preedit(&mut self, p: Option<Preedit>) {
        self.preedit = p.filter(|p| !p.text.is_empty());
    }

    /// Replace the whole text (caret to the end, selection cleared).
    pub fn set_text(&mut self, text: &str) {
        self.text.clear();
        self.text.push_str(text);
        self.caret = self.text.len();
        self.anchor = self.caret;
    }

    fn prev_boundary(&self, from: usize) -> usize {
        self.text[..from]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self, from: usize) -> usize {
        self.text[from..]
            .chars()
            .next()
            .map_or(from, |c| from + c.len_utf8())
    }

    fn word_left(&self, from: usize) -> usize {
        let mut i = from;
        while i > 0 && !is_word(self.text[..i].chars().next_back().unwrap_or(' ')) {
            i = self.prev_boundary(i);
        }
        while i > 0 && is_word(self.text[..i].chars().next_back().unwrap_or(' ')) {
            i = self.prev_boundary(i);
        }
        i
    }

    fn word_right(&self, from: usize) -> usize {
        let mut i = from;
        while i < self.text.len() && !is_word(self.text[i..].chars().next().unwrap_or(' ')) {
            i = self.next_boundary(i);
        }
        while i < self.text.len() && is_word(self.text[i..].chars().next().unwrap_or(' ')) {
            i = self.next_boundary(i);
        }
        i
    }

    fn delete_selection(&mut self) -> bool {
        let r = self.selection();
        if r.is_empty() {
            return false;
        }
        self.text.replace_range(r.clone(), "");
        self.caret = r.start;
        self.anchor = r.start;
        true
    }

    fn move_to(&mut self, to: usize, extend: bool) {
        self.caret = to;
        if !extend {
            self.anchor = to;
        }
    }

    fn insert(&mut self, s: &str) -> bool {
        let had = self.delete_selection();
        if s.is_empty() {
            return had;
        }
        self.text.insert_str(self.caret, s);
        self.caret += s.len();
        self.anchor = self.caret;
        true
    }

    /// Apply one edit.
    pub fn apply(&mut self, edit: Edit) -> Outcome {
        let mut out = Outcome::default();
        match edit {
            Edit::Insert(s) => {
                self.preedit = None;
                out.changed = self.insert(&s);
            }
            Edit::Paste(s) => {
                let one_line: String = if self.multiline {
                    s.chars().filter(|c| *c != '\r').collect()
                } else {
                    s.chars()
                        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                        .collect()
                };
                out.changed = self.insert(&one_line);
            }
            Edit::Backspace => {
                out.changed = self.delete_selection();
                if !out.changed && self.caret > 0 {
                    let p = self.prev_boundary(self.caret);
                    self.text.replace_range(p..self.caret, "");
                    self.caret = p;
                    self.anchor = p;
                    out.changed = true;
                }
            }
            Edit::Delete => {
                out.changed = self.delete_selection();
                if !out.changed && self.caret < self.text.len() {
                    let n = self.next_boundary(self.caret);
                    self.text.replace_range(self.caret..n, "");
                    out.changed = true;
                }
            }
            Edit::BackspaceWord => {
                out.changed = self.delete_selection();
                if !out.changed && self.caret > 0 {
                    let p = self.word_left(self.caret);
                    self.text.replace_range(p..self.caret, "");
                    self.caret = p;
                    self.anchor = p;
                    out.changed = true;
                }
            }
            Edit::DeleteWord => {
                out.changed = self.delete_selection();
                if !out.changed && self.caret < self.text.len() {
                    let n = self.word_right(self.caret);
                    self.text.replace_range(self.caret..n, "");
                    out.changed = true;
                }
            }
            Edit::Left { word, extend } => {
                let r = self.selection();
                let to = if !extend && !r.is_empty() {
                    r.start
                } else if word {
                    self.word_left(self.caret)
                } else {
                    self.prev_boundary(self.caret)
                };
                self.move_to(to, extend);
            }
            Edit::Right { word, extend } => {
                let r = self.selection();
                let to = if !extend && !r.is_empty() {
                    r.end
                } else if word {
                    self.word_right(self.caret)
                } else {
                    self.next_boundary(self.caret)
                };
                self.move_to(to, extend);
            }
            Edit::Home { extend } => self.move_to(0, extend),
            Edit::End { extend } => self.move_to(self.text.len(), extend),
            Edit::SelectAll => {
                self.anchor = 0;
                self.caret = self.text.len();
            }
            Edit::Copy => {
                let r = self.selection();
                if !r.is_empty() {
                    out.clipboard = Some(self.text[r].to_string());
                }
            }
            Edit::Cut => {
                let r = self.selection();
                if !r.is_empty() {
                    out.clipboard = Some(self.text[r].to_string());
                    out.changed = self.delete_selection();
                }
            }
        }
        out
    }
}

impl Painter<'_> {
    /// Draw `input` in `r`: text (or `placeholder` when empty and not
    /// composing), the selection, the IME preedit underlined at the caret and
    /// the caret itself (when `focused`). When the text is wider than `r`
    /// the tail ending at the caret is shown. Returns the caret rectangle (for
    /// `set_ime_cursor_area`).
    pub fn text_input(
        &mut self,
        r: Rect,
        input: &TextInput,
        placeholder: &str,
        focused: bool,
    ) -> Rect {
        let ty = self.style(Type::Title);
        let roles = self.roles();
        let (text_c, muted, sel_c, accent) =
            (roles.text, roles.text_3, roles.selection, roles.accent);
        let caret_w = self.px(size::CARET_W);
        let pre = input.preedit().map(|p| p.text.as_str()).unwrap_or("");
        let text = input.text();
        let caret = input.caret();

        // The visible start: the smallest char boundary so that the caret
        // (plus composing text) fits.
        let budget = (r.w - caret_w).max(0.0);
        let width_to_caret = |me: &mut Self, from: usize| {
            me.measure(&text[from..caret], &ty)
                + if pre.is_empty() {
                    0.0
                } else {
                    me.measure(pre, &ty)
                }
        };
        let mut start = 0;
        if width_to_caret(self, 0) > budget {
            let bounds: Vec<usize> = text
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(text.len()))
                .filter(|i| *i <= caret)
                .collect();
            let k = bounds.partition_point(|b| width_to_caret(self, *b) > budget);
            start = bounds.get(k).copied().unwrap_or(caret);
        }

        if text.is_empty() && pre.is_empty() {
            self.text_fit(placeholder, &ty, r.x, r.y, r.h, r.w, muted);
        }
        let sel = input.selection();
        let line_h = self.line(Type::Title);
        let band_y = r.y + ((r.h - line_h) / 2.0).round();
        // Selection highlight under the text.
        if focused && !sel.is_empty() {
            let (a, b) = (sel.start.max(start), sel.end.max(start));
            let x0 = r.x + self.measure(&text[start..a], &ty);
            let x1 = r.x + self.measure(&text[start..b], &ty);
            self.fill(
                Rect::new(x0.round(), band_y, (x1 - x0).round(), line_h),
                sel_c,
            );
        }
        // Text before the caret, the preedit, then the rest.
        let head = &text[start..caret];
        let hw = self.text(head, &ty, r.x, r.y, r.h, text_c);
        let mut x = r.x + hw;
        if !pre.is_empty() {
            let pw = self.text(pre, &ty, x, r.y, r.h, text_c);
            let underline = self.px(border::HAIR).max(self.hair());
            self.fill(
                Rect::new(
                    x.round(),
                    band_y + line_h - underline,
                    pw.round(),
                    underline,
                ),
                accent,
            );
            x += pw;
        }
        let caret_x = x;
        let tail = &text[caret..];
        self.text_fit(tail, &ty, x, r.y, r.h, (r.x + r.w - x).max(0.0), text_c);
        let caret_rect = Rect::new(caret_x.round(), band_y, caret_w, line_h);
        if focused {
            self.fill(caret_rect, accent);
        }
        caret_rect
    }

    /// Draw a small multi-line editor. Lines do not wrap; long lines are
    /// clipped to the field width, and the viewport follows the caret line.
    pub fn text_input_multiline(
        &mut self,
        r: Rect,
        input: &TextInput,
        placeholder: &str,
        focused: bool,
    ) -> Rect {
        let ty = self.style(Type::Body);
        let roles = self.roles();
        let line_h = self.line(Type::Body).max(1.0);
        let visible = (r.h / line_h).floor().max(1.0) as usize;
        let text = input.text();
        if text.is_empty() {
            self.text_fit(placeholder, &ty, r.x, r.y, r.h, r.w, roles.text_3);
        }
        let caret = input.caret().min(text.len());
        let before = &text[..caret];
        let caret_line = before.bytes().filter(|b| *b == b'\n').count();
        let first = caret_line.saturating_add(1).saturating_sub(visible);
        let start_y = r.y;
        let mut caret_rect = Rect::new(r.x, r.y, self.px(size::CARET_W), line_h);
        for (index, line) in text.split('\n').enumerate().skip(first).take(visible) {
            let y = start_y + index.saturating_sub(first) as f32 * line_h;
            self.text_fit(line, &ty, r.x, y, line_h, r.w, roles.text);
            if index == caret_line {
                let line_start = before.rfind('\n').map_or(0, |i| i + 1);
                let caret_x = r.x + self.measure(&text[line_start..caret], &ty);
                caret_rect = Rect::new(caret_x.round(), y, self.px(size::CARET_W), line_h);
            }
        }
        if focused {
            self.fill(caret_rect, roles.accent);
        }
        caret_rect
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(start: &str, caret: usize, edits: &[Edit]) -> (TextInput, Vec<Outcome>) {
        let mut t = TextInput::with_text(start);
        t.caret = caret;
        t.anchor = caret;
        let outs = edits.iter().cloned().map(|e| t.apply(e)).collect();
        (t, outs)
    }

    #[test]
    fn editing_ops_table() {
        use Edit::*;
        // (start, caret, edits, expected text, expected caret)
        let cases: Vec<(&str, usize, Vec<Edit>, &str, usize)> = vec![
            ("", 0, vec![Insert("ab".into())], "ab", 2),
            ("ab", 1, vec![Insert("X".into())], "aXb", 2),
            ("abc", 3, vec![Backspace], "ab", 2),
            ("abc", 0, vec![Backspace], "abc", 0),
            ("abc", 0, vec![Delete], "bc", 0),
            ("abc", 3, vec![Delete], "abc", 3),
            ("héllo", 3, vec![Backspace], "hllo", 1),
            ("héllo", 1, vec![Delete], "hllo", 1),
            ("ab cd ef", 8, vec![BackspaceWord], "ab cd ", 6),
            ("ab cd ef", 8, vec![BackspaceWord, BackspaceWord], "ab ", 3),
            ("ab cd ef", 0, vec![DeleteWord], " cd ef", 0),
            ("foo_bar baz", 0, vec![DeleteWord], " baz", 0),
            (
                "abc",
                3,
                vec![
                    Left {
                        word: false,
                        extend: false,
                    },
                    Left {
                        word: false,
                        extend: false,
                    },
                ],
                "abc",
                1,
            ),
            (
                "abc",
                0,
                vec![Left {
                    word: false,
                    extend: false,
                }],
                "abc",
                0,
            ),
            (
                "abc",
                3,
                vec![Right {
                    word: false,
                    extend: false,
                }],
                "abc",
                3,
            ),
            (
                "ab cd",
                5,
                vec![Left {
                    word: true,
                    extend: false,
                }],
                "ab cd",
                3,
            ),
            (
                "ab cd",
                0,
                vec![Right {
                    word: true,
                    extend: false,
                }],
                "ab cd",
                2,
            ),
            ("ab cd", 2, vec![Home { extend: false }], "ab cd", 0),
            ("ab cd", 2, vec![End { extend: false }], "ab cd", 5),
            (
                "日本語",
                6,
                vec![Left {
                    word: false,
                    extend: false,
                }],
                "日本語",
                3,
            ),
            ("abc", 1, vec![Paste("x\ny".into())], "ax ybc", 4),
        ];
        for (start, caret, edits, text, at) in cases {
            let (t, _) = run(start, caret, &edits);
            assert_eq!(
                (t.text(), t.caret()),
                (text, at),
                "{start:?} @{caret} {edits:?}"
            );
            assert!(t.text().is_char_boundary(t.caret()), "caret on a boundary");
        }
    }

    #[test]
    fn multiline_paste_preserves_line_breaks_only_when_enabled() {
        let mut one_line = TextInput::new();
        one_line.apply(Edit::Paste("subject\nbody".into()));
        assert_eq!(one_line.text(), "subject body");

        let mut multiline = TextInput::new();
        multiline.set_multiline(true);
        multiline.apply(Edit::Paste("subject\r\nbody".into()));
        assert_eq!(multiline.text(), "subject\nbody");
    }

    #[test]
    fn selection_extends_collapses_and_is_replaced_by_typing() {
        use Edit::*;
        let (mut t, _) = run(
            "hello world",
            0,
            &[Right {
                word: true,
                extend: true,
            }],
        );
        assert_eq!(t.selection(), 0..5);
        t.apply(Right {
            word: false,
            extend: true,
        });
        assert_eq!(t.selection(), 0..6);
        // Left without shift collapses to the selection's start.
        t.apply(Left {
            word: false,
            extend: false,
        });
        assert_eq!((t.selection(), t.caret()), (0..0, 0));
        t.apply(SelectAll);
        assert_eq!(t.selection(), 0..11);
        let o = t.apply(Insert("x".into()));
        assert!(o.changed);
        assert_eq!((t.text(), t.caret()), ("x", 1));
        // Backspace over a selection deletes just the selection.
        let (mut t, _) = run(
            "abcdef",
            1,
            &[
                Right {
                    word: false,
                    extend: true,
                },
                Right {
                    word: false,
                    extend: true,
                },
                Backspace,
            ],
        );
        assert_eq!((t.text(), t.caret()), ("adef", 1));
        t.apply(End { extend: true });
        assert_eq!(t.selection(), 1..4);
        t.apply(Right {
            word: false,
            extend: false,
        });
        assert_eq!(t.caret(), 4, "right collapses to the end of the selection");
    }

    #[test]
    fn clipboard_hooks_copy_cut_and_paste() {
        use Edit::*;
        let (mut t, _) = run(
            "one two",
            0,
            &[Right {
                word: true,
                extend: true,
            }],
        );
        let o = t.apply(Copy);
        assert_eq!(o.clipboard.as_deref(), Some("one"));
        assert!(!o.changed && t.text() == "one two");
        let o = t.apply(Cut);
        assert_eq!(
            (o.clipboard.as_deref(), o.changed, t.text()),
            (Some("one"), true, " two")
        );
        assert_eq!(
            t.apply(Cut),
            Outcome::default(),
            "cut with no selection does nothing"
        );
        assert_eq!(t.apply(Copy), Outcome::default());
        let o = t.apply(Paste("a\r\nb".into()));
        assert!(o.changed);
        assert_eq!(
            t.text(),
            "a  b two",
            "pasted newlines flatten to spaces: it is one line"
        );
    }

    #[test]
    fn ime_preedit_is_a_slot_not_text_and_commit_clears_it() {
        let mut t = TextInput::with_text("ab");
        t.set_preedit(Some(Preedit {
            text: "にほ".into(),
            cursor: Some((0, 3)),
        }));
        assert_eq!(t.text(), "ab", "composing text is not committed");
        assert_eq!(t.preedit().unwrap().text, "にほ");
        t.apply(Edit::Insert("日本".into()));
        assert_eq!(t.text(), "ab日本");
        assert!(t.preedit().is_none());
        t.set_preedit(Some(Preedit::default()));
        assert!(t.preedit().is_none(), "an empty preedit is no preedit");
    }

    #[test]
    fn unchanged_edits_report_no_change() {
        use Edit::*;
        let (_, outs) = run(
            "abc",
            3,
            &[
                Delete,
                Right {
                    word: false,
                    extend: false,
                },
                Insert(String::new()),
            ],
        );
        assert!(outs.iter().all(|o| !o.changed));
        let (_, outs) = run("abc", 0, &[Backspace, BackspaceWord]);
        assert!(outs.iter().all(|o| !o.changed));
    }
}
