//! TUI mode: the whole of thegn's terminal UI, full-window, inside the client.
//!
//! A bridge while the native UI reaches parity (tasks 8a.*): the client opens
//! a daemon session whose program is `thegn` itself, attaches to it
//! interactively and gives it the entire window with the client chrome hidden.
//! It is a terminal session, not the TUI compiled to wasm, and not a pane
//! inside the native panes: every key and pointer event goes to the TUI, and
//! one chord (the keymap's leader) returns to the native UI.
//!
//! # Design
//!
//! - The TUI is an ordinary [`Pane`](super::Pane) in an ordinary
//!   [`Tab`](super::Tab), so output, resize, focus reporting, bracketed paste,
//!   mouse reporting (SGR) and scrollback all use the paths every pane uses.
//!   What changes while the mode is on is routing and geometry, in three
//!   places and no more: [`App::layout`] returns [`fullscreen`] (so nothing
//!   else is drawn or hit-tested), `on_key` calls [`App::tui_key`] before the
//!   keymap, and `hit` answers "the TUI pane" for every point.
//! - Leaving **detaches**: the tab goes away, the session keeps running, and
//!   the client remembers its id to re-attach on the next entry. A client
//!   never adopts another client's TUI session unless asked to share it
//!   ([`UiAction::EnterTuiModeSession`]), so two browsers get two TUIs.
//! - The TUI exiting, or failing to open, returns to the native UI with a
//!   notice ([`ending`]); the failure is also logged (`console.error` in the
//!   browser). While it starts or the connection drops, a one-line banner is
//!   drawn over the window's last row ([`banner`]) without resizing the PTY.
//! - Window resizes reach the PTY after a trailing debounce
//!   ([`Debounce`]): a drag would otherwise redraw a full-screen TUI at every
//!   intermediate size.
//!
//! # What the hosted TUI sees
//!
//! [`launch_spec`] fixes its terminal identity: `TERM=xterm-256color`,
//! `COLORTERM=truecolor` and a UTF-8 `LC_CTYPE`, which its capability probe
//! (`thegn_proto::termcaps::detect`) turns into truecolor with basic Unicode
//! glyphs. It does not claim a "modern" terminal name (Nerd-font glyphs would
//! draw the notdef box: the client bundles no symbol font), and sets
//! `THEGN_PROBE_MS=0` because nothing answers its DA/XTVERSION probe (the
//! daemon runs no query responder for sessions; see the lane report).

use std::time::Duration;

use thegn_gfx::Rect;
use thegn_gfx::pacing::Instant;
use thegn_proto::control_dto::{OpenSpec, SessionProgram};
use thegn_term::input::{Key, Mods};
use thegn_ui_core::PaneId;
use thegn_ui_core::session::LOCAL_ID_BASE;

use super::{App, Effect, Focus, KeyInput};
use crate::actions::{Chord, UiAction};
use crate::layout::{HeaderShed, Layout, PANE_HEADER_H, PANE_PAD, PaneGeom, pane_geom};
use crate::net::{ConnState, NetCmd, NetEvent, OpenKind, PaneStatus};

/// The program a TUI-mode session runs: thegn.
///
/// Against a daemon that advertises [`SESSION_PROGRAM_TUI`] the client asks for
/// [`SessionProgram::Tui`] and the daemon starts its own executable. Against an
/// older one the bare name is the fallback `argv`, looked up on the daemon's
/// `PATH`, never a client-supplied path.
pub const TUI_PROGRAM: &str = "thegn";

/// The `Hello.features` entry of a daemon that resolves
/// [`SessionProgram::Tui`] itself.
pub const SESSION_PROGRAM_TUI: &str = thegn_proto::features::FEATURE_SESSION_PROGRAM_TUI;

/// Whether a roster row's program is the thegn TUI: the daemon reports the
/// basename of whatever it launched, and a daemon-chosen executable may carry
/// its directory.
pub fn is_tui_program(program: &str) -> bool {
    program == TUI_PROGRAM
        || std::path::Path::new(program)
            .file_name()
            .is_some_and(|n| n == TUI_PROGRAM)
}

/// The id of the TUI's pane: this window's own, outside the shared session
/// model (whose ids are all below [`LOCAL_ID_BASE`], and which never reaches
/// this one).
pub const TUI_PANE: PaneId = LOCAL_ID_BASE - 1;

/// How long the window size must hold still before the PTY follows it.
pub const RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);

/// The longest a resize may be postponed by a window that keeps moving.
pub const RESIZE_MAX_WAIT: Duration = Duration::from_millis(250);

/// The `modifyOtherKeys` level thegn's TUI enables at startup (termwiz pushes
/// level 2); assumed until its output says otherwise, because a screen
/// snapshot taken by a re-attaching client need not replay the mode.
pub const TUI_MODIFY_OTHER_KEYS: u8 = 2;

/// The terminal identity of a TUI-mode session. See the module docs.
pub fn launch_env() -> Vec<(String, String)> {
    [
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("LC_CTYPE", "C.UTF-8"),
        ("TERM_PROGRAM", "thegn-gui"),
        ("THEGN_PROBE_MS", "0"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// What to ask the daemon for: thegn, at the window's size, with
/// [`launch_env`]. Everything else (cwd, sandbox, `THEGN_CONTROL_SOCKET`)
/// is the daemon's to decide.
///
/// With `daemon_chooses` (the daemon advertised [`SESSION_PROGRAM_TUI`]) the
/// spec names [`SessionProgram::Tui`] and leaves `argv` empty, as the daemon
/// requires; without it the bare-name `argv` fallback is sent. Both carry only
/// environment keys the daemon allows on a program launch.
pub fn launch_spec(rows: u16, cols: u16, daemon_chooses: bool) -> OpenSpec {
    let (argv, program) = if daemon_chooses {
        (Vec::new(), Some(SessionProgram::Tui))
    } else {
        (vec![TUI_PROGRAM.to_string()], None)
    };
    OpenSpec {
        argv,
        program,
        env: launch_env(),
        rows,
        cols,
        ..OpenSpec::default()
    }
}

/// Where a key press goes in TUI mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRoute {
    /// The escape chord: back to the native UI.
    Leave,
    /// Everything else: to the TUI, encoded for the modes it set.
    Forward,
}

/// Route a key press: only `leader` is the client's; the keymap is bypassed
/// entirely. A Super-modified press also matches the leader with Super read as
/// Ctrl, the same fold the keymap applies (a Mac's Cmd).
pub fn route_key(leader: Chord, key: Option<Key>, mods: Mods) -> KeyRoute {
    let Some(key) = key else {
        return KeyRoute::Forward;
    };
    let press = Chord::press(key, mods);
    if press == leader || press.super_as_ctrl() == Some(leader) {
        KeyRoute::Leave
    } else {
        KeyRoute::Forward
    }
}

/// Whether the client still acts on `action` while the TUI owns the window.
/// Everything that edits the native layout or opens a native overlay would act
/// on a UI nobody can see; font zoom, paste and leaving are about the window.
pub fn allowed_while_active(action: &UiAction) -> bool {
    matches!(
        action,
        UiAction::LeaveTuiMode
            | UiAction::Quit
            | UiAction::ZoomIn
            | UiAction::ZoomOut
            | UiAction::ZoomReset
            | UiAction::Paste
    )
}

/// Why the TUI ended, as the notice the native UI shows; `None` while the pane
/// is still (or again) working. `Exited` also means the session is gone.
pub fn ending(status: &PaneStatus) -> Option<(String, bool)> {
    match status {
        PaneStatus::Exited(Some(code)) => Some((
            format!("thegn exited (code {code}); back in the native UI"),
            true,
        )),
        PaneStatus::Exited(None) => Some(("thegn exited; back in the native UI".to_string(), true)),
        PaneStatus::Error(e) => Some((format!("TUI mode ended: {e}"), false)),
        PaneStatus::Connecting | PaneStatus::Attached { .. } | PaneStatus::Reconnecting(_) => None,
    }
}

/// The one-line banner over the window's last row, or `None` when the TUI is
/// up and nothing needs saying. `leave` is the escape chord's label.
pub fn banner(status: &PaneStatus, conn: &ConnState, leave: &str) -> Option<String> {
    let tail = format!("{leave} returns to the native UI");
    match (status, conn) {
        (PaneStatus::Reconnecting(_), _) | (_, ConnState::Reconnecting(_)) => {
            Some(format!("Reconnecting to the daemon…  ·  {tail}"))
        }
        (_, ConnState::Failed(e)) => Some(format!("Daemon unreachable: {e}  ·  {tail}")),
        (PaneStatus::Connecting, _) => Some(format!("Starting thegn…  ·  {tail}")),
        _ => None,
    }
}

/// `base` with every chrome zone collapsed and the pane `pane` given the whole
/// window, no header: what [`App::layout`] returns in TUI mode. Zero-height
/// rects (not absent ones) keep the zones' clips valid; a clip with no area
/// draws nothing.
pub fn fullscreen(mut base: Layout, pane: PaneId) -> Layout {
    let w = base.window;
    let none = Rect::new(w.x, w.y, w.w, 0.0);
    let dot = Rect::new(w.x, w.y, 0.0, 0.0);
    base.masthead = none;
    base.tabbar = none;
    base.center = none;
    base.pin_strip = None;
    base.pin_panes.clear();
    base.drawer = None;
    base.bottom_band = none;
    base.status = Rect::new(w.x, w.y + w.h, w.w, 0.0);
    base.sidebar = None;
    base.sidebar_edge = None;
    base.panel = None;
    base.panel_edge = None;
    base.splitters.clear();
    base.tabs.clear();
    base.new_tab = dot;
    base.mast_palette = dot;
    base.mast_sidebar = dot;
    base.mast_panel = dot;
    base.mast_tui = dot;
    base.panes = vec![PaneGeom {
        id: pane,
        outer: w,
        header: Rect::new(w.x, w.y, w.w, 0.0),
        content: w,
        mode: dot,
        buttons: [dot; 4],
        overflow: dot,
        shed: HeaderShed::Full,
    }];
    base
}

/// `base` with only pane `pane`, above a key row `band` logical px high: what
/// is left when the soft keyboard covers most of the window. `row` is a
/// terminal row's height (physical px); one fits whenever the window can hold
/// one at all. The pane keeps its header if there is room for both.
pub(super) fn above_key_row(base: Layout, pane: PaneId, band: f32, row: f32) -> Layout {
    let (w, s) = (base.window, base.scale);
    let in_drawer = base.drawer.is_some_and(|d| d.id == pane);
    let in_pins = base.pin_panes.iter().any(|p| p.id == pane);
    let mut l = fullscreen(base, pane);
    let band = (band * s).round().min((w.h - row.ceil()).max(0.0));
    let room = Rect::new(w.x, w.y, w.w, w.h - band);
    l.bottom_band = Rect::new(w.x, w.y + room.h, w.w, band);
    l.mast_terminal = Rect::new(w.x, w.y, 0.0, 0.0);
    let (header, pad) = ((PANE_HEADER_H * s).round(), (PANE_PAD * s).round());
    let full = pane_geom(pane, room, header, pad, s);
    if full.content.h >= row {
        l.panes = vec![full];
    } else {
        for p in &mut l.panes {
            p.outer = room;
            p.content = room;
        }
    }
    // The pane stays in the zone that draws it.
    if in_drawer {
        l.drawer = l.panes.pop();
    } else if in_pins {
        l.pin_strip = Some(room);
        l.pin_panes = std::mem::take(&mut l.panes);
    } else {
        l.center = room;
    }
    l
}

/// A trailing debounce for the PTY size, with a ceiling on the delay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Debounce {
    /// The size to apply (rows, cols).
    target: Option<(u16, u16)>,
    /// The earliest moment it will be applied.
    due: Option<Instant>,
    /// When the pending run of changes began (for the ceiling).
    since: Option<Instant>,
}

impl Debounce {
    /// The window now wants `size`: push the deadline out, but never past
    /// [`RESIZE_MAX_WAIT`] after the first change of this run.
    pub fn arm(&mut self, size: (u16, u16), now: Instant) {
        let since = *self.since.get_or_insert(now);
        self.target = Some(size);
        self.due = Some((now + RESIZE_DEBOUNCE).min(since + RESIZE_MAX_WAIT));
    }

    /// The window is back at the size the PTY has: nothing to apply.
    pub fn cancel(&mut self) {
        *self = Self::default();
    }

    /// The deadline, if a resize is pending. `None` costs no timer.
    pub fn deadline(&self) -> Option<Instant> {
        self.due
    }

    /// The size to apply if its deadline has passed (and clear it).
    pub fn take_due(&mut self, now: Instant) -> Option<(u16, u16)> {
        let due = self.due?;
        if now < due {
            return None;
        }
        let size = self.target;
        self.cancel();
        size
    }
}

/// Where the native UI was when TUI mode began. Which tab was shown is this
/// client's view of the session model, which TUI mode never touches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Restore {
    focus: Focus,
}

/// Which session to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// This client's own TUI session: re-attach the remembered one while it
    /// lives, else open a fresh one.
    Own,
    /// Share this existing session.
    Session(String),
}

/// TUI-mode state held by the [`App`].
#[derive(Debug, Default)]
pub struct TuiMode {
    /// The pane showing the TUI; `Some` exactly while the mode is on.
    pane: Option<PaneId>,
    restore: Option<Restore>,
    /// This client's own TUI session, remembered across leave and enter.
    session: Option<String>,
    /// Enter the mode when the daemon first greets (`--tui`, `#tui`).
    start_pending: bool,
    resize: Debounce,
}

impl TuiMode {
    /// The mode is on.
    pub fn active(&self) -> bool {
        self.pane.is_some()
    }

    fn is(&self, pane: PaneId) -> bool {
        self.pane == Some(pane)
    }

    /// The remembered session of this client's own TUI.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    fn begin(&mut self, pane: PaneId, restore: Restore) {
        self.pane = Some(pane);
        self.restore = Some(restore);
        self.resize.cancel();
    }

    fn end(&mut self) -> Option<(PaneId, Option<Restore>)> {
        let pane = self.pane.take()?;
        self.resize.cancel();
        Some((pane, self.restore.take()))
    }
}

impl App {
    /// Whether TUI mode is on.
    pub fn tui_active(&self) -> bool {
        self.tui.active()
    }

    /// Enter TUI mode once the daemon has greeted (`--tui`, `#tui`).
    pub fn request_tui_on_start(&mut self) {
        self.tui.start_pending = true;
    }

    /// The layout in force: the native one, or [`fullscreen`] in TUI mode.
    pub(super) fn tui_layout(&self, base: Layout) -> Layout {
        match self.tui.pane {
            Some(pane) => fullscreen(base, pane),
            None => base,
        }
    }

    /// While the mode is on, every point on the window is the TUI.
    pub(super) fn tui_hit_pane(&self) -> Option<PaneId> {
        self.tui
            .pane
            .filter(|_| self.palette.is_none() && self.pair.is_none())
    }

    /// The palette entries for TUI mode: enter (own session), and one per live
    /// `thegn` session on the daemon that is not this client's own.
    pub(super) fn tui_palette_actions(&self) -> Vec<UiAction> {
        let mut v = vec![UiAction::EnterTuiMode];
        let own = self.tui.session();
        v.extend(
            self.sessions
                .iter()
                .filter(|s| {
                    s.exited_at_ms.is_none()
                        && is_tui_program(&s.program)
                        && Some(s.id.as_str()) != own
                })
                .map(|s| UiAction::EnterTuiModeSession(s.id.clone())),
        );
        v
    }

    /// Whether `session` is on the roster and has not exited.
    fn session_is_live(&self, session: &str) -> bool {
        self.sessions
            .iter()
            .any(|s| s.id == session && s.exited_at_ms.is_none())
    }

    /// The banner over the last row, if the TUI needs one (see [`banner`]).
    pub fn tui_banner(&self) -> Option<String> {
        let pane = self.panes.get(&self.tui.pane?)?;
        banner(&pane.status, &self.conn, &self.bindings().leader.label())
    }

    /// Dispatch the three TUI-mode actions; `false` when `action` is not one.
    pub(super) fn tui_dispatch(&mut self, action: &UiAction, fx: &mut Vec<Effect>) -> bool {
        match action {
            UiAction::EnterTuiMode => self.enter_tui(Target::Own, fx),
            UiAction::EnterTuiModeSession(id) => self.enter_tui(Target::Session(id.clone()), fx),
            UiAction::LeaveTuiMode => {
                if self.tui.active() {
                    self.leave_tui(None, fx);
                }
            }
            _ => return false,
        }
        true
    }

    /// Open (or re-attach) the TUI and show it full-window.
    pub(super) fn enter_tui(&mut self, target: Target, fx: &mut Vec<Effect>) {
        if self.tui.active() || self.pair.is_some() {
            return;
        }
        self.palette = None;
        self.close_search(false);
        let session = match target {
            Target::Own => self.tui.session.clone().filter(|s| self.session_is_live(s)),
            Target::Session(s) => Some(s),
        };
        let restore = Restore { focus: self.focus };
        // A shared session was not opened by this client.
        let owned = session.is_none();
        let id = TUI_PANE;
        self.panes.remove(&id);
        self.new_runtime(id, session.clone(), true, owned, None, 24, 80);
        if let Some(p) = self.panes.get_mut(&id) {
            p.spawned = true;
        }
        self.tui.begin(id, restore);
        self.project();
        self.focus = Focus::Center;
        // The pane gets the whole window: size the PTY for it before it opens.
        let (rows, cols) = self.fit(self.layout().window);
        let term = {
            let Some(p) = self.panes.get_mut(&id) else {
                return;
            };
            p.label = "thegn".to_string();
            p.sent = Some((rows, cols));
            p.term.resize(rows, cols);
            p.term.assume_modify_other_keys(TUI_MODIFY_OTHER_KEYS);
            p.term.clone()
        };
        fx.push(Effect::Net(match session {
            Some(session) => NetCmd::Attach {
                pane: id,
                term,
                session,
                interactive: true,
                rows,
                cols,
            },
            None => NetCmd::Open {
                pane: id,
                term,
                worktree: None,
                rows,
                cols,
                kind: OpenKind::Tui,
            },
        }));
        self.geometry();
    }

    /// Leave TUI mode: detach the pane (the session keeps running), restore the
    /// native UI where it was, and say why when there is a reason.
    pub(super) fn leave_tui(&mut self, notice: Option<String>, fx: &mut Vec<Effect>) {
        let Some((pane, restore)) = self.tui.end() else {
            return;
        };
        self.panes.remove(&pane);
        fx.push(Effect::Net(NetCmd::Detach { pane }));
        self.project();
        match restore {
            Some(r) if !self.tabs.is_empty() => self.focus = r.focus,
            _ => self.focus = Focus::Sidebar,
        }
        if let Some(n) = notice {
            self.notice = Some(n);
            self.damage.statusbar = true;
        }
        self.geometry();
    }

    /// A key press in TUI mode: the leader leaves, everything else is typed
    /// into the TUI under the modes it set.
    pub(super) fn tui_key(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        let leader = self.bindings().leader;
        match route_key(leader, k.key, k.mods) {
            KeyRoute::Leave => self.leave_tui(None, fx),
            KeyRoute::Forward => {
                let Some(pane) = self.focused() else { return };
                if let Some(bytes) = keys::tui_key_bytes(k, &Self::modes(pane)) {
                    self.send_to_focused(bytes, fx);
                }
            }
        }
    }

    /// Watch the network events that decide TUI mode's life; called before the
    /// event is applied, so the pane may already be gone by then.
    pub(super) fn tui_observe(&mut self, ev: &NetEvent, fx: &mut Vec<Effect>) {
        match ev {
            NetEvent::Hello { .. } if self.tui.start_pending => {
                self.tui.start_pending = false;
                self.enter_tui(Target::Own, fx);
            }
            NetEvent::PaneSession { pane, session } if self.tui.is(*pane) => {
                self.tui.session = Some(session.clone());
            }
            NetEvent::PaneStatus { pane, status } if self.tui.is(*pane) => match ending(status) {
                Some((notice, session_gone)) => {
                    if session_gone {
                        self.tui.session = None;
                    }
                    if matches!(status, PaneStatus::Error(_)) {
                        log::error!("TUI mode: {notice}");
                    }
                    self.leave_tui(Some(notice), fx);
                }
                // Starting, attached, reconnecting: the banner follows the status.
                None => self.geometry(),
            },
            NetEvent::Conn(_) if self.tui.active() => self.geometry(),
            _ => {}
        }
    }

    /// The window now wants the TUI pane at `fit`: apply it after the debounce
    /// (at once when it already is that size, which cancels a pending change).
    pub(super) fn tui_size_wanted(&mut self, pane: PaneId, fit: (u16, u16)) {
        let Some(p) = self.panes.get(&pane) else {
            return;
        };
        if p.sent == Some(fit) {
            self.tui.resize.cancel();
        } else if self.tui.resize.deadline().is_none() || self.tui.resize.target != Some(fit) {
            self.tui.resize.arm(fit, self.now);
        }
    }

    /// The pending resize's deadline, for the shell's timer.
    pub(super) fn tui_deadline(&self) -> Option<Instant> {
        self.tui.resize.deadline()
    }

    /// Apply the resize whose deadline passed.
    pub(super) fn tui_fire(&mut self, now: Instant, fx: &mut Vec<Effect>) {
        let Some((rows, cols)) = self.tui.resize.take_due(now) else {
            return;
        };
        let Some(id) = self.tui.pane else { return };
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        if p.sent == Some((rows, cols)) {
            return;
        }
        p.sent = Some((rows, cols));
        p.term.resize(rows, cols);
        self.damage.panes.insert(id);
        self.urgent = true;
        fx.push(Effect::Net(NetCmd::Resize {
            pane: id,
            rows,
            cols,
        }));
    }

    /// The TUI's pane, when the mode is on (for the render side).
    pub fn tui_pane(&self) -> Option<PaneId> {
        self.tui.pane
    }
}

mod keys;

pub use keys::tui_key_bytes;

#[cfg(test)]
mod tests;
