//! Keys while the diff surface is open: **one focus model**.
//!
//! The surface has two keyboard owners, the commit message editor and the
//! diff (file list and hunk), and exactly one of them has the keyboard
//! ([`DiffFocus`]; shown by a focus ring and exposed to a screen reader).
//!
//! - **Editor focused.** Every key goes to the editor, except Esc (leave the
//!   surface) and Ctrl+G (the one chord that switches focus). Nothing else
//!   fires: not Tab or Down (they do not move through the diff), not Ctrl+U
//!   or Ctrl+P (they are not git chords), not a surface chord. Enter adds a
//!   line; Ctrl+Enter commits, once per press: a held key's repeats are
//!   latched until any other key arrives.
//! - **Diff focused.** Up/Down step through the files, PageUp/PageDown
//!   through the hunks, Tab flips unified and side by side, Shift+Up/Down
//!   select lines (Esc drops the selection, then leaves). `s` stages (or, in
//!   the Staged view, unstages) the selected lines, else the hunk; `f` the
//!   whole file; `d` asks to discard it; `1`/`2`/`3` pick the Branch, Unstaged
//!   and Staged views. Other typing does nothing here; it never reaches the
//!   editor.
//!
//! Pushing and pulling are not keys of this surface at all: they are buttons
//! (and the leader chords of the keymap), and each asks for confirmation.

use thegn_term::input::{Key, Mods};

use super::{App, Effect, KeyInput};
use crate::surfaces::diff::{DiffFocus, DiffMode, FileLoad};
use crate::surfaces::diff_bar::code;
use crate::surfaces::keys::OKey;
use crate::surfaces::{Overlay, SurfaceHit};
use crate::ui::text_input::Edit;

impl App {
    /// Whether the open diff's message editor has the keyboard. An editor the
    /// window has no room to show cannot own the keys: they go to the diff.
    pub fn diff_editor_focused(&self) -> bool {
        matches!(
            self.surfaces.overlay.as_ref(),
            Some(Overlay::Diff(s)) if s.focus == DiffFocus::Editor
        ) && self.diff_editor_shown()
    }

    /// Whether the diff box has room for the message editor at this size.
    fn diff_editor_shown(&self) -> bool {
        self.surface_geom().is_none_or(|g| {
            !crate::surfaces::geom::diff_areas(g.body, self.scale)
                .editor
                .is_empty()
        })
    }

    /// Give the keyboard to `focus`.
    pub(super) fn set_diff_focus(&mut self, focus: DiffFocus) {
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay
            && s.focus != focus
        {
            s.focus = focus;
            s.rev = s.rev.wrapping_add(1);
            self.input_chrome();
        }
    }

    /// A key while the diff is open; `ok` is its reading as a surface key.
    pub(super) fn diff_key(&mut self, k: &KeyInput, ok: Option<OKey>, fx: &mut Vec<Effect>) {
        let ctrl = k.mods.contains(Mods::CTRL);
        let ctrl_enter = ctrl && k.key == Some(Key::Enter);
        if !ctrl_enter && let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
            s.commit_key_latched = false;
        }
        if ctrl && !k.mods.contains(Mods::ALT) && k.key == Some(Key::Char('g')) {
            let to = if self.diff_editor_focused() {
                DiffFocus::Diff
            } else {
                DiffFocus::Editor
            };
            self.set_diff_focus(to);
            return;
        }
        if self.diff_editor_focused() {
            self.editor_key(ctrl_enter, ok, fx);
        } else if self.daemon_features.git_index_v1
            && k.mods.contains(Mods::SHIFT)
            && matches!(ok, Some(OKey::Up | OKey::Down))
        {
            self.extend_line_selection(ok == Some(OKey::Down));
        } else if let Some(c) = diff_chord(k) {
            self.diff_chord_action(c, fx);
        } else if let Some(ok) = ok {
            self.list_key(ok, fx);
        }
        self.input_chrome();
    }

    /// Shift+Up / Shift+Down: move the selected end of the line range one row
    /// (the anchor stays), starting at the first row when nothing is selected.
    fn extend_line_selection(&mut self, down: bool) {
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay
            && let FileLoad::Ready(body) = &s.file
            && let Some(hunk) = body.hunks.get(s.hunk_selected)
        {
            let rows = hunk.lines.len();
            s.step_line(if down { 1 } else { -1 }, rows, true);
        }
    }

    /// A diff chord (`s`, `f`, `d`, `1`-`3`): what it does depends on the view
    /// and the selection, and every one goes through the button of the same
    /// meaning, so a key can do exactly what the button may.
    fn diff_chord_action(&mut self, chord: DiffChord, fx: &mut Vec<Effect>) {
        let Some((against, selecting)) =
            self.with_diff(|s, _| (s.against, s.selection().is_some()))
        else {
            return;
        };
        use thegn_proto::control_dto::GitDiffAgainst as A;
        let c = match chord {
            DiffChord::StageSelection if against == A::Base => code::STAGE,
            DiffChord::StageSelection if selecting => code::LINES,
            DiffChord::StageSelection => code::HUNK,
            DiffChord::StageFile if against == A::Head => code::UNSTAGE,
            DiffChord::StageFile => code::STAGE,
            DiffChord::Discard => code::DISCARD,
            DiffChord::View(A::Base) => code::VIEW_BRANCH,
            DiffChord::View(A::Index) => code::VIEW_UNSTAGED,
            DiffChord::View(A::Head) => code::VIEW_STAGED,
        };
        self.diff_action(c, fx);
    }

    fn editor_key(&mut self, ctrl_enter: bool, ok: Option<OKey>, fx: &mut Vec<Effect>) {
        if ctrl_enter {
            let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay else {
                return;
            };
            if !s.commit_key_latched {
                s.commit_key_latched = true;
                self.surface_click(SurfaceHit::Action(7), fx);
            }
            return;
        }
        let edit = match ok {
            Some(OKey::Close) => return self.close_overlay(),
            Some(OKey::Paste) => {
                fx.push(Effect::ReadClipboard);
                return;
            }
            Some(OKey::Enter) => Edit::Insert("\n".into()),
            Some(OKey::Space) => Edit::Insert(" ".into()),
            Some(OKey::Edit(e)) => e,
            Some(OKey::Left) => Edit::Left {
                word: false,
                extend: false,
            },
            Some(OKey::Right) => Edit::Right {
                word: false,
                extend: false,
            },
            // Tab, the arrows up and down, paging: the editor has no use for
            // them and the diff must not hear them.
            _ => return,
        };
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
            s.message.apply(edit);
            s.rev = s.rev.wrapping_add(1);
        }
    }

    fn list_key(&mut self, ok: OKey, fx: &mut Vec<Effect>) {
        let (mut close, mut load, mut more_hunks) = (false, false, false);
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
            match ok {
                // Esc drops a line selection first; a second one leaves.
                OKey::Close if s.selection().is_some() => {
                    s.clear_selection();
                    s.rev = s.rev.wrapping_add(1);
                }
                OKey::Close => close = true,
                OKey::Up => {
                    s.step_file(-1);
                    load = true;
                }
                OKey::Down => {
                    s.step_file(1);
                    load = true;
                }
                OKey::PageUp => {
                    s.hunk_selected = s.hunk_selected.saturating_sub(1);
                    s.line_top = 0;
                    s.line_anchor = None;
                    s.line_selected = None;
                }
                OKey::PageDown => {
                    if let FileLoad::Ready(body) = &s.file {
                        if s.hunk_selected + 1 < body.hunks.len() {
                            s.hunk_selected += 1;
                            s.line_top = 0;
                            s.line_anchor = None;
                            s.line_selected = None;
                        } else if body.next_offset.is_some() {
                            more_hunks = true;
                        }
                    }
                }
                OKey::Tab => {
                    s.mode = if s.mode == DiffMode::Unified {
                        DiffMode::SideBySide
                    } else {
                        DiffMode::Unified
                    };
                    s.line_top = 0;
                }
                _ => {}
            }
        }
        if close {
            self.close_overlay();
        }
        if load {
            self.load_selected_diff(fx);
        }
        if more_hunks {
            self.load_more_diff(true, fx);
        }
    }
}

/// A diff chord: a plain letter or digit while the diff (not the message
/// editor) has the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffChord {
    /// `s`: stage or unstage the selected lines, else the hunk.
    StageSelection,
    /// `f`: stage or unstage the whole file.
    StageFile,
    /// `d`: discard the file (after a confirmation).
    Discard,
    /// `1`, `2`, `3`: the Branch, Unstaged and Staged views.
    View(thegn_proto::control_dto::GitDiffAgainst),
}

fn diff_chord(k: &KeyInput) -> Option<DiffChord> {
    use thegn_proto::control_dto::GitDiffAgainst as A;
    if k.mods.contains(Mods::CTRL) || k.mods.contains(Mods::ALT) || k.mods.contains(Mods::SUPER) {
        return None;
    }
    match k.key? {
        Key::Char('s') => Some(DiffChord::StageSelection),
        Key::Char('f') => Some(DiffChord::StageFile),
        Key::Char('d') => Some(DiffChord::Discard),
        Key::Char('1') => Some(DiffChord::View(A::Base)),
        Key::Char('2') => Some(DiffChord::View(A::Index)),
        Key::Char('3') => Some(DiffChord::View(A::Head)),
        _ => None,
    }
}
