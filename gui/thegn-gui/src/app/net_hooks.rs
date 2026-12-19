//! What the app does with what the network driver reports about a pane,
//! beyond the plain state change: terminal events (title, bell, notification,
//! clipboard store), the daemon's actual PTY size after an attach, and focus
//! reports for programs that asked for them (DECSET 1004).
//!
//! Terminal output is attacker-influenced (anything `cat`ed to a pane), so
//! every event is bounded and sanitised here, and the only one with a side
//! effect outside the window — the clipboard store — needs an explicit
//! setting that defaults to off.

use std::time::Duration;

use thegn_gfx::pacing::Instant;
use thegn_term::events::{ClipboardKind, TermEvent};
use thegn_term::input::encode_focus;
use thegn_ui_core::PaneId;

use super::input::ImeTarget;
use super::{App, Effect, Focus};
use crate::net::NetCmd;
use thegn_term::emulator::PaneEmulator;

/// How long the bell's visual flash lasts.
pub const BELL_FLASH: Duration = Duration::from_millis(150);
/// Longest title kept (characters).
const TITLE_MAX: usize = 200;
/// Longest notice shown (characters).
const NOTICE_MAX: usize = 160;
/// Largest clipboard store honoured (bytes).
pub const CLIPBOARD_MAX: usize = 1 << 20;

/// Printable text from untrusted output: control characters dropped, length
/// bounded.
pub fn sanitize(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

impl App {
    /// A pane's program emitted a terminal event.
    pub(super) fn on_term_event(&mut self, pane: PaneId, event: TermEvent, fx: &mut Vec<Effect>) {
        let in_front = self.window_focused && self.input_target_id() == Some(pane);
        match event {
            TermEvent::Title(t) => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    let t = t.map(|t| sanitize(&t, TITLE_MAX)).filter(|t| !t.is_empty());
                    if p.title != t {
                        p.title = t;
                        self.damage.chrome = true;
                    }
                }
            }
            TermEvent::IconName(_) => {}
            TermEvent::Bell => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.bell_until = Some(self.now + BELL_FLASH);
                    p.attention |= !in_front;
                    self.damage.chrome = true;
                }
            }
            TermEvent::Notification { title, body } => {
                let text = match title {
                    Some(t) => format!(
                        "{}: {}",
                        sanitize(&t, TITLE_MAX),
                        sanitize(&body, NOTICE_MAX)
                    ),
                    None => sanitize(&body, NOTICE_MAX),
                };
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.attention |= !in_front;
                }
                self.notice = Some(text);
                self.damage.statusbar = true;
                self.damage.chrome = true;
            }
            TermEvent::ClipboardStore {
                kind: ClipboardKind::Clipboard,
                text,
            } => {
                if !self.osc52_write {
                    self.notice =
                        Some("a program tried to set the clipboard (OSC 52); blocked (enable osc52_write to allow)".into());
                    self.damage.statusbar = true;
                } else if text.len() <= CLIPBOARD_MAX {
                    fx.push(Effect::WriteClipboard(text));
                } else {
                    self.notice = Some(format!(
                        "clipboard store of {} bytes refused (limit {CLIPBOARD_MAX})",
                        text.len()
                    ));
                    self.damage.statusbar = true;
                }
            }
            // The primary selection is never written from terminal output.
            TermEvent::ClipboardStore {
                kind: ClipboardKind::Primary,
                ..
            } => {}
        }
    }

    /// When the earliest bell flash ends, while one is showing.
    pub(super) fn bell_deadline(&self) -> Option<Instant> {
        self.panes.values().filter_map(|p| p.bell_until).min()
    }

    /// End the flashes that are over.
    pub(super) fn expire_bells(&mut self, now: Instant) {
        let mut any = false;
        for p in self.panes.values_mut() {
            if p.bell_until.is_some_and(|t| t <= now) {
                p.bell_until = None;
                any = true;
            }
        }
        if any {
            self.damage.chrome = true;
        }
    }

    /// Tell programs that asked (DECSET 1004) when keyboard focus enters or
    /// leaves their pane, and clear the attention marker of the pane in
    /// front. Compares the focused pane to the last one reported, so every
    /// path that moves focus (clicks, keys, tab switches, the window losing
    /// focus) is covered by this one check.
    pub(super) fn report_focus(&mut self, fx: &mut Vec<Effect>) {
        let now = (self.window_focused && self.focus == Focus::Center)
            .then(|| self.input_target_id())
            .flatten();
        if let Some(id) = now
            && let Some(p) = self.panes.get_mut(&id)
            && p.attention
        {
            p.attention = false;
            self.damage.chrome = true;
        }
        if now == self.focus_reported {
            return;
        }
        let old = std::mem::replace(&mut self.focus_reported, now);
        for (pane, gained) in [(old, false), (now, true)] {
            let Some(id) = pane else { continue };
            let Some(p) = self.panes.get(&id) else {
                continue;
            };
            if !p.interactive {
                continue;
            }
            if let Some(bytes) = encode_focus(gained, &p.term.modes()) {
                fx.push(Effect::Net(NetCmd::Input { pane: id, bytes }));
            }
        }
    }

    /// Where the IME should open its candidate window: the focused pane's
    /// caret cell, or the palette's query row, in physical pixels
    /// `(x, y, w, h)`. `None` when no text target has focus.
    pub fn ime_cursor_area(&self) -> Option<(f32, f32, f32, f32)> {
        match self.ime_target() {
            ImeTarget::Nowhere => None,
            ImeTarget::Palette => self
                .palette_geom()
                .map(|g| (g.input.x, g.input.y, g.input.w, g.input.h)),
            ImeTarget::Dialog => {
                let d = self.dialog.as_ref()?;
                let i = d.editing_field()?;
                let window = self.layout().window;
                let (_, ctl) = d.geom(window, self.scale).fields.get(i).copied()?;
                Some((ctl.x, ctl.y, ctl.w, ctl.h))
            }
            ImeTarget::Search => {
                let rect = self.content_of(self.search()?.pane)?;
                let b = super::search::search_box(rect, self.scale);
                Some((b.x, b.y, b.w, b.h))
            }
            ImeTarget::Pane(id) => {
                let rect = self.content_of(id)?;
                let (row, col) = self.panes.get(&id)?.term.lock().cursor();
                let (cw, ch) = self.cell;
                Some((
                    rect.x + f32::from(col) * cw,
                    rect.y + f32::from(row) * ch,
                    cw,
                    ch,
                ))
            }
        }
    }

    /// The daemon says an interactive pane's screen is `got` (rows, cols).
    /// If that is not the size the pane asked for, ask again: the PTY and the
    /// pane must agree, and a resize lost or overridden before the attach
    /// would otherwise stay wrong until the next geometry change.
    pub(super) fn reconcile_attached_size(
        &mut self,
        pane: PaneId,
        got: (u16, u16),
        fx: &mut Vec<Effect>,
    ) {
        let Some(p) = self.panes.get_mut(&pane) else {
            return;
        };
        let Some(want) = p.sent else { return };
        if !p.interactive || want == got {
            return;
        }
        p.term.resize(want.0, want.1);
        self.damage.panes.insert(pane);
        fx.push(Effect::Net(NetCmd::Resize {
            pane,
            rows: want.0,
            cols: want.1,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::UiAction;
    use crate::app::UiEvent;
    use crate::demo;
    use crate::net::{NetEvent, PaneStatus};
    use crate::theme::Theme;
    use winit::event::Ime;

    fn app_with_shell() -> (App, PaneId) {
        let mut a = App::new(Theme::default(), true);
        a.update(UiEvent::Resized {
            width: 1600,
            height: 1000,
        });
        a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
        a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
        a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
        a.update(UiEvent::Action(UiAction::NewSession));
        let id = a.tabs[0].focus;
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: id,
            session: "s".into(),
        }));
        a.take_damage();
        (a, id)
    }

    fn term(a: &mut App, pane: PaneId, event: TermEvent) -> Vec<Effect> {
        a.update(UiEvent::Net(NetEvent::Term { pane, event }))
    }

    #[test]
    fn a_title_is_sanitised_and_bounded_and_reset_by_none() {
        let (mut a, id) = app_with_shell();
        term(
            &mut a,
            id,
            TermEvent::Title(Some(format!("vim\x1b[31m{}", "x".repeat(500)))),
        );
        let t = a.panes[&id].title.clone().unwrap();
        assert!(!t.contains('\x1b') && t.starts_with("vim[31m") && t.chars().count() == TITLE_MAX);
        assert!(a.take_damage().0.chrome);
        term(&mut a, id, TermEvent::Title(None));
        assert_eq!(a.panes[&id].title, None);
    }

    #[test]
    fn the_bell_flashes_briefly_and_marks_a_background_pane() {
        let (mut a, id) = app_with_shell();
        assert!(a.bell_deadline().is_none(), "no timer while nothing rings");
        a.update(UiEvent::Focused(false));
        term(&mut a, id, TermEvent::Bell);
        let until = a.bell_deadline().expect("a flash deadline");
        assert!(
            a.panes[&id].attention,
            "the window is not focused: attention marker"
        );
        a.update(UiEvent::Deadline { now: until });
        assert!(
            a.bell_deadline().is_none(),
            "the flash ends and its timer goes with it"
        );
        a.update(UiEvent::Focused(true));
        assert!(
            !a.panes[&id].attention,
            "focusing the pane clears the marker"
        );
    }

    #[test]
    fn a_notification_becomes_a_bounded_notice() {
        let (mut a, id) = app_with_shell();
        term(
            &mut a,
            id,
            TermEvent::Notification {
                title: Some("build".into()),
                body: format!("done\x07{}", "y".repeat(400)),
            },
        );
        let n = a.notice.clone().unwrap();
        assert!(n.starts_with("build: done") && !n.contains('\x07'));
        assert!(n.chars().count() <= TITLE_MAX + NOTICE_MAX + 2);
    }

    #[test]
    fn osc52_is_blocked_unless_the_setting_is_on() {
        let (mut a, id) = app_with_shell();
        let store = || TermEvent::ClipboardStore {
            kind: ClipboardKind::Clipboard,
            text: "secret".into(),
        };
        let fx = term(&mut a, id, store());
        assert!(!fx.iter().any(|e| matches!(e, Effect::WriteClipboard(_))));
        assert!(a.notice.as_deref().unwrap().contains("blocked"));
        a.osc52_write = true;
        let fx = term(&mut a, id, store());
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::WriteClipboard(t) if t == "secret"))
        );
        let fx = term(
            &mut a,
            id,
            TermEvent::ClipboardStore {
                kind: ClipboardKind::Clipboard,
                text: "z".repeat(CLIPBOARD_MAX + 1),
            },
        );
        assert!(!fx.iter().any(|e| matches!(e, Effect::WriteClipboard(_))));
        let fx = term(
            &mut a,
            id,
            TermEvent::ClipboardStore {
                kind: ClipboardKind::Primary,
                text: "p".into(),
            },
        );
        assert!(fx.is_empty(), "the primary selection is never written");
    }

    #[test]
    fn focus_reports_follow_the_window_and_only_reach_programs_that_asked() {
        let (mut a, id) = app_with_shell();
        // The program has not asked: nothing is sent.
        let fx = a.update(UiEvent::Focused(false));
        assert!(
            !fx.iter()
                .any(|e| matches!(e, Effect::Net(NetCmd::Input { .. })))
        );
        a.update(UiEvent::Focused(true));
        a.panes[&id].term.feed(b"\x1b[?1004h");
        let fx = a.update(UiEvent::Focused(false));
        let sent: Vec<_> = fx
            .iter()
            .filter_map(|e| {
                if let Effect::Net(NetCmd::Input { bytes, .. }) = e {
                    Some(bytes.clone())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(sent, vec![b"\x1b[O".to_vec()], "focus out");
        let fx = a.update(UiEvent::Focused(true));
        let sent: Vec<_> = fx
            .iter()
            .filter_map(|e| {
                if let Effect::Net(NetCmd::Input { bytes, .. }) = e {
                    Some(bytes.clone())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(sent, vec![b"\x1b[I".to_vec()], "focus in");
        // Repeating the same state sends nothing.
        let fx = a.update(UiEvent::Focused(true));
        assert!(
            fx.iter()
                .all(|e| !matches!(e, Effect::Net(NetCmd::Input { .. })))
        );
    }

    #[test]
    fn a_resize_before_the_session_exists_is_still_sent_for_the_driver_to_park() {
        let mut a = App::new(Theme::default(), true);
        a.update(UiEvent::Resized {
            width: 1600,
            height: 1000,
        });
        a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
        a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
        let fx = a.update(UiEvent::Action(UiAction::NewSession));
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::Net(NetCmd::Open { .. })))
        );
        // The layout changes before the Open resolved to a session id.
        let fx = a.update(UiEvent::Resized {
            width: 1200,
            height: 800,
        });
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::Net(NetCmd::Resize { .. }))),
            "the resize must reach the driver even with no session id yet: {fx:?}"
        );
    }

    #[test]
    fn the_ime_opens_at_the_caret_cell_and_only_while_a_text_target_has_focus() {
        let (mut a, id) = app_with_shell();
        a.panes[&id].term.feed(b"hello\r\nab");
        let (x, y, w, h) = a
            .ime_cursor_area()
            .expect("an interactive pane has a caret");
        let rect = a.content_of(id).unwrap();
        assert_eq!((w, h), a.cell);
        assert_eq!(
            (x, y),
            (rect.x + 2.0 * a.cell.0, rect.y + 1.0 * a.cell.1),
            "row 1, column 2"
        );
        // The palette owns composition while open.
        a.update(UiEvent::Action(UiAction::OpenPalette));
        let p = a.palette_geom().unwrap();
        assert_eq!(
            a.ime_cursor_area(),
            Some((p.input.x, p.input.y, p.input.w, p.input.h))
        );
        a.update(UiEvent::Action(UiAction::ClosePalette));
        // Focus in the sidebar: no text target, no IME.
        a.update(UiEvent::Action(UiAction::FocusSidebar));
        assert_eq!(a.ime_cursor_area(), None);
    }

    #[test]
    fn ime_events_keep_the_real_pane_caret_geometry_through_commit_and_resume() {
        let (mut a, id) = app_with_shell();
        a.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: id,
            status: PaneStatus::Attached {
                cols: 120,
                rows: 40,
            },
        }));
        a.panes[&id].term.feed(b"hello\r\nab");
        let pane_rect = a.content_of(id).expect("focused pane has geometry");
        let cell = a.cell;
        let caret_area = (
            pane_rect.x + 2.0 * cell.0,
            pane_rect.y + cell.1,
            cell.0,
            cell.1,
        );
        assert_eq!(a.ime_cursor_area(), Some(caret_area));
        assert!(
            a.ime_target_ready(),
            "the attached pane can accept IME input"
        );

        let preedit = crate::keys::ime(&Ime::Preedit("にほ".into(), Some((0, 3))))
            .expect("preedit is an app event");
        let fx = a.update(preedit);
        assert_eq!(a.preedit().map(|p| p.text.as_str()), Some("にほ"));
        assert_eq!(a.ime_cursor_area(), Some(caret_area));
        assert!(
            pane_inputs(&fx).is_empty(),
            "preedit remains visual and sends no pane input"
        );

        let commit = crate::keys::ime(&Ime::Commit("日本".into())).expect("commit is an app event");
        let fx = a.update(commit);
        assert_eq!(a.preedit(), None);
        assert_eq!(
            pane_inputs(&fx),
            vec![(id, "日本".as_bytes().to_vec())],
            "the first composition commits exactly once to the focused pane"
        );
        assert_eq!(a.ime_cursor_area(), Some(caret_area));

        // Leave a browser composition active when the page backgrounds. The
        // hidden input invalidates its session and sends this clear before a
        // reconnect can move the live pane caret.
        let interrupted = a.update(UiEvent::ImePreedit {
            text: "中".into(),
            cursor: Some((3, 3)),
        });
        assert_eq!(a.preedit().map(|p| p.text.as_str()), Some("中"));
        assert!(pane_inputs(&interrupted).is_empty());
        let cancelled = a.update(UiEvent::ImePreedit {
            text: String::new(),
            cursor: None,
        });
        assert_eq!(a.preedit(), None, "background cancels preedit");
        assert!(
            pane_inputs(&cancelled).is_empty(),
            "cancel is never committed"
        );

        // Browser resume reconnects the pane and replaces its view with a
        // real terminal snapshot whose cursor moved to a new cell.
        a.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: id,
            status: PaneStatus::Reconnecting("backgrounded".into()),
        }));
        assert!(
            !a.ime_target_ready(),
            "a reconnect suspends IME input while preserving its pane target"
        );
        a.panes[&id].term.resync(40, 120, b"\x1b[8;11H");
        a.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: id,
            status: PaneStatus::Attached {
                cols: 120,
                rows: 40,
            },
        }));
        assert!(
            a.ime_target_ready(),
            "the resumed snapshot restores IME input"
        );
        let resumed_rect = a.content_of(id).expect("resumed pane remains laid out");
        let resumed_area = (
            resumed_rect.x + 10.0 * cell.0,
            resumed_rect.y + 7.0 * cell.1,
            cell.0,
            cell.1,
        );
        assert_eq!(a.ime_cursor_area(), Some(resumed_area));

        let resumed_preedit = crate::keys::ime(&Ime::Preedit("かな".into(), Some((0, 6))))
            .expect("resumed preedit is an app event");
        let fx = a.update(resumed_preedit);
        assert_eq!(a.ime_cursor_area(), Some(resumed_area));
        assert!(
            pane_inputs(&fx).is_empty(),
            "resumed preedit sends no pane input"
        );
        let resumed_commit =
            crate::keys::ime(&Ime::Commit("仮名".into())).expect("resumed commit is an app event");
        let fx = a.update(resumed_commit);
        assert_eq!(
            pane_inputs(&fx),
            vec![(id, "仮名".as_bytes().to_vec())],
            "a post-resume composition commits exactly once to the resumed pane"
        );
        assert_eq!(a.ime_cursor_area(), Some(resumed_area));

        a.update(UiEvent::Resized {
            width: 1200,
            height: 800,
        });
        let resized_rect = a.content_of(id).expect("focused pane remains laid out");
        assert_eq!(
            a.ime_cursor_area(),
            Some((
                resized_rect.x + 10.0 * cell.0,
                resized_rect.y + 7.0 * cell.1,
                cell.0,
                cell.1,
            )),
            "the anchor follows the pane when the viewport changes"
        );
    }

    #[cfg(target_arch = "wasm32")]
    #[test]
    fn hidden_input_composition_tracks_pane_caret_and_resnapshot() {
        use crate::shell::UserEvent;

        let (mut a, id) = app_with_shell();
        attached(&mut a, id, 40, 120);
        a.panes[&id].term.feed(b"hello\r\nab");
        let pane_rect = a.content_of(id).expect("focused pane has geometry");
        let cell = a.cell;
        let first_area = (
            pane_rect.x + 2.0 * cell.0,
            pane_rect.y + cell.1,
            cell.0,
            cell.1,
        );
        assert_eq!(a.ime_cursor_area(), Some(first_area));
        assert_eq!(
            crate::web_ime::css_anchor(first_area, 2.5),
            (
                first_area.0 / 2.5,
                first_area.1 / 2.5,
                first_area.2 / 2.5,
                first_area.3 / 2.5,
            ),
            "the hidden textarea candidate anchor uses CSS pixels"
        );

        let session = 41;
        let start = crate::web_ime::composition_start(session, true)
            .expect("compositionstart reaches the app");
        assert!(matches!(start, UserEvent::ImePreedit { session: 41, .. }));
        for preedit in ["に", "にほ"] {
            let event = crate::web_ime::composition_update(
                session,
                Some(session),
                true,
                preedit.into(),
            )
            .expect("active composition update reaches the app");
            let UserEvent::ImePreedit { text, .. } = event else {
                panic!("compositionupdate must produce preedit")
            };
            let effects = a.update(UiEvent::ImePreedit {
                text: text.clone(),
                cursor: Some((text.len(), text.len())),
            });
            assert!(pane_inputs(&effects).is_empty());
            assert_eq!(a.preedit().map(|p| p.text.as_str()), Some(preedit));
            assert_eq!(a.ime_cursor_area(), Some(first_area));
        }
        let UserEvent::ImeCommit { text, .. } = crate::web_ime::composition_end(
            session,
            true,
            "日本".into(),
        )
        .expect("compositionend commits text") else {
            panic!("compositionend must produce a commit")
        };
        let effects = a.update(UiEvent::Ime(text));
        assert_eq!(pane_inputs(&effects), vec![(id, "日本".as_bytes().to_vec())]);

        // Backgrounding invalidates the old session before its delayed commit
        // can be delivered; the accepted cancellation clears visual preedit.
        let old_session = session;
        let current_session = old_session + 1;
        a.update(UiEvent::ImePreedit {
            text: "中".into(),
            cursor: Some((3, 3)),
        });
        let UserEvent::ImeCancel { session: cancel_session } =
            crate::web_ime::composition_end(current_session, true, String::new())
                .expect("empty compositionend cancels")
        else {
            panic!("empty compositionend must cancel")
        };
        assert_eq!(cancel_session, current_session);
        a.update(UiEvent::ImePreedit {
            text: String::new(),
            cursor: None,
        });
        assert!(!crate::web_ime::accepts_session(current_session, old_session));
        assert_eq!(a.preedit(), None);

        a.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: id,
            status: PaneStatus::Reconnecting("backgrounded".into()),
        }));
        assert!(!a.ime_target_ready());
        a.panes[&id].term.resync(40, 120, b"\x1b[8;11H");
        attached(&mut a, id, 40, 120);
        let resumed_rect = a.content_of(id).expect("resumed pane remains laid out");
        let resumed_area = (
            resumed_rect.x + 10.0 * cell.0,
            resumed_rect.y + 7.0 * cell.1,
            cell.0,
            cell.1,
        );
        assert_eq!(a.ime_cursor_area(), Some(resumed_area));
        assert_eq!(
            crate::web_ime::css_anchor(resumed_area, 2.5),
            (
                resumed_area.0 / 2.5,
                resumed_area.1 / 2.5,
                resumed_area.2 / 2.5,
                resumed_area.3 / 2.5,
            )
        );
        let resumed_session = current_session + 1;
        let UserEvent::ImePreedit { text, .. } = crate::web_ime::composition_update(
            resumed_session,
            Some(resumed_session),
            true,
            "かな".into(),
        )
        .expect("new session can compose after resnapshot") else {
            panic!("compositionupdate must produce preedit")
        };
        assert!(pane_inputs(&a.update(UiEvent::ImePreedit {
            cursor: Some((text.len(), text.len())),
            text,
        }))
        .is_empty());
        let UserEvent::ImeCommit { text, .. } = crate::web_ime::input_commit(
            false,
            false,
            true,
            "仮名".into(),
            resumed_session,
        )
        .expect("mobile input-only edit commits") else {
            panic!("eligible input event must commit")
        };
        assert_eq!(
            pane_inputs(&a.update(UiEvent::Ime(text))),
            vec![(id, "仮名".as_bytes().to_vec())]
        );
        assert!(crate::web_ime::input_commit(
            false,
            true,
            true,
            "stale".into(),
            resumed_session,
        )
        .is_none());
    }

    fn pane_inputs(effects: &[Effect]) -> Vec<(PaneId, Vec<u8>)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Net(NetCmd::Input { pane, bytes }) => Some((*pane, bytes.clone())),
                _ => None,
            })
            .collect()
    }

    fn attached(a: &mut App, id: PaneId, rows: u16, cols: u16) -> Vec<Effect> {
        a.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: id,
            status: PaneStatus::Attached { cols, rows },
        }))
    }

    fn resized(fx: &[Effect]) -> Option<(u16, u16)> {
        fx.iter().find_map(|e| match e {
            Effect::Net(NetCmd::Resize { rows, cols, .. }) => Some((*rows, *cols)),
            _ => None,
        })
    }

    #[test]
    fn an_attach_at_another_size_is_corrected_once() {
        let (mut a, id) = app_with_shell();
        let want = a.panes[&id].sent.expect("fit sent");
        let fx = attached(&mut a, id, 24, 80);
        assert_eq!(
            resized(&fx),
            Some(want),
            "the first screen is reconciled: {fx:?}"
        );
        // The same screen again (a resync after a gap) asks for nothing more.
        let fx = attached(&mut a, id, 24, 80);
        assert_eq!(resized(&fx), None, "{fx:?}");
    }

    #[test]
    fn an_attach_that_agrees_asks_for_nothing() {
        let (mut a, id) = app_with_shell();
        let want = a.panes[&id].sent.expect("fit sent");
        let fx = attached(&mut a, id, want.0, want.1);
        assert_eq!(resized(&fx), None, "agreeing: nothing to do");
    }

    /// A reconnect must not resize the shared PTY: another client may have
    /// resized it while this one was away, and re-asserting our size would
    /// fight it. Also across a daemon that came back with a NEW epoch.
    #[test]
    fn a_reconnect_never_resizes_the_pty_even_when_the_screen_differs() {
        let (mut a, id) = app_with_shell();
        let want = a.panes[&id].sent.expect("fit sent");
        attached(&mut a, id, want.0, want.1);
        a.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: id,
            status: PaneStatus::Reconnecting("connection reset".into()),
        }));
        let fx = attached(&mut a, id, 40, 120);
        assert_eq!(
            resized(&fx),
            None,
            "the snapshot after a reconnect is taken as it is: {fx:?}"
        );
        assert_eq!(
            a.panes[&id].sent,
            Some(want),
            "what the pane last asked for is unchanged"
        );
        // A fresh attach of the same pane (detach and attach again) is a first screen again.
        a.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: id,
            status: PaneStatus::Connecting,
        }));
        let fx = attached(&mut a, id, 40, 120);
        assert_eq!(resized(&fx), Some(want), "{fx:?}");
    }

    #[test]
    fn a_pane_that_is_not_interactive_is_never_resized_by_an_attach() {
        let (mut a, id) = app_with_shell();
        a.panes.get_mut(&id).unwrap().interactive = false;
        let fx = attached(&mut a, id, 99, 99);
        assert_eq!(resized(&fx), None);
    }
}
