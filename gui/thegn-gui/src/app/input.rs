//! Keyboard, IME and pointer routing for [`App`].
//!
//! The policy itself is data and pure functions elsewhere:
//! [`crate::actions::keymap`] decides which binding a key press triggers (per
//! [`Ctx`], with the key lock, sequences and the leader), [`encode`] turns a
//! key into PTY bytes, [`mouse`] decides who gets a press or a wheel notch.
//! This module gathers the facts from `App`, applies the decision, and owns the
//! small amount of state that outlives one event: a pending key sequence, the
//! key lock and the IME composition.

use thegn_gfx::pacing::Instant;
use thegn_term::emulator::{MouseMode, PaneEmulator};
use thegn_term::input::{Key, Mods, MouseButton, MouseKind};
use thegn_ui_core::PaneId;

use super::search::{KeyEdit, edit_for_key};
use super::{App, Drag, Effect, Focus, KeyInput, PointerButton, UiAction};
use crate::actions::help::{HelpGroup, help};
use crate::actions::{
    Ctx, Feed, InputMode, Keymap, OverrideReport, PaletteKey, Query, SeqState, SidebarKey,
};
use crate::layout;
use crate::net::NetCmd;
use crate::ui::text_input::Edit;

mod encode;
mod ime;
mod mouse;

pub use encode::pty_bytes;
pub use ime::{ImeTarget, Preedit};
pub use mouse::{
    PressCtx, PressRoute, WheelCtx, WheelRoute, press_route, wheel_arrows, wheel_route,
};

/// A step of the sidebar width keys, in logical px.
const SIDEBAR_STEP: f32 = 20.0;

/// Input state that outlives one event.
#[derive(Debug, Default)]
pub struct InputState {
    keymap: Keymap,
    pub(super) seq: SeqState,
    pub(super) mode: InputMode,
    key_lock: bool,
    pub(super) preedit: Option<Preedit>,
    /// The status-bar hint this module put up for a pending sequence.
    pending_notice: Option<String>,
}

impl InputState {
    /// Focus left the window: nothing may stay half-typed.
    pub(super) fn on_focus_lost(&mut self) {
        self.seq.clear();
        self.preedit = None;
    }
}

/// The character `text` consists of, when it is exactly one printable one.
fn single_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let c = chars.next().filter(|c| !c.is_control())?;
    chars.next().is_none().then_some(c)
}

impl App {
    /// The current keyboard layer.
    pub fn input_mode(&self) -> InputMode {
        self.input.mode
    }

    /// The keymap in force (the name predates user keymaps: this is what
    /// `hints` and `primary_hint` read).
    pub fn bindings(&self) -> &Keymap {
        &self.input.keymap
    }

    /// Replace the keymap (a user's defaults + overrides).
    pub fn set_keymap(&mut self, keymap: Keymap) {
        self.input.keymap = keymap;
        self.input.seq.clear();
        self.sync_pending_notice();
    }

    /// Apply `[keybinds]`-style `(action-id, chord)` overrides to the keymap.
    pub fn apply_keybinds(&mut self, pairs: &[(&str, &str)]) -> OverrideReport {
        self.input.seq.clear();
        self.input.keymap.apply_overrides(pairs)
    }

    /// Apply overrides to one named input mode.
    pub fn apply_mode_keybinds(
        &mut self,
        mode: InputMode,
        pairs: &[(&str, &str)],
    ) -> OverrideReport {
        self.input.seq.clear();
        self.input.keymap.apply_mode_overrides(mode, pairs)
    }

    /// Whether the key lock is on.
    pub fn key_lock(&self) -> bool {
        self.input.key_lock
    }

    /// The keymap as help groups (the palette and help overlay render this).
    pub fn help(&self) -> Vec<HelpGroup> {
        help(&self.input.keymap)
    }

    /// The chords typed of a pending key sequence, as text (`Ctrl+Shift+Space`),
    /// or `None` when idle.
    pub fn pending_keys(&self) -> Option<String> {
        let typed = self.input.seq.typed();
        (!typed.is_empty()).then(|| {
            typed
                .iter()
                .map(|c| c.label())
                .collect::<Vec<_>>()
                .join(" ")
        })
    }

    /// The keys that would continue the pending sequence, with what each does.
    pub fn which_key(&self) -> Vec<(String, UiAction)> {
        self.input.keymap.continuations_in_mode(
            &self.input.seq,
            Query {
                ctx: self.key_ctx(),
                locked: self.input.key_lock,
            },
            self.input.mode,
        )
    }

    /// The composition in progress, if any (draw it at the caret).
    pub fn preedit(&self) -> Option<&Preedit> {
        self.input.preedit.as_ref()
    }

    /// Where composition and committed text land right now.
    pub fn ime_target(&self) -> ImeTarget {
        if let Some(d) = &self.dialog {
            // A dialog is modal: composition goes to its focused text field,
            // and nowhere (never to a pane underneath) while a button, toggle
            // or list has the focus.
            if d.is_editing() {
                ImeTarget::Dialog
            } else {
                ImeTarget::Nowhere
            }
        } else if self.search.is_some() {
            ImeTarget::Search
        } else if self.palette.is_some() {
            ImeTarget::Palette
        } else if self.typing() {
            self.tab()
                .map_or(ImeTarget::Nowhere, |t| ImeTarget::Pane(t.focus))
        } else {
            ImeTarget::Nowhere
        }
    }

    /// Whether the current IME target can accept input right now. Keep a pane
    /// target selected across reconnects, but suspend its browser input until
    /// the fresh terminal snapshot is attached.
    pub fn ime_target_ready(&self) -> bool {
        match self.ime_target() {
            ImeTarget::Pane(id) => self.panes.get(&id).is_some_and(|pane| {
                matches!(&pane.status, crate::net::PaneStatus::Attached { .. })
            }),
            ImeTarget::Nowhere | ImeTarget::Palette | ImeTarget::Dialog | ImeTarget::Search => true,
        }
    }

    /// Where a key press lands.
    pub fn key_ctx(&self) -> Ctx {
        if self.search.is_some() {
            Ctx::TextInput
        } else if self.palette.is_some() {
            Ctx::Palette
        } else if self.focus == Focus::Sidebar {
            Ctx::Chrome
        } else if self.focus == Focus::Panel && self.panel_present() {
            Ctx::Panel
        } else if self.focused().is_some_and(|p| p.interactive) {
            Ctx::PaneInteractive
        } else {
            Ctx::PaneObserver
        }
    }

    /// The pending-sequence deadline, if a sequence is pending (no timer
    /// exists otherwise).
    pub(super) fn input_deadline(&self) -> Option<Instant> {
        self.input.seq.deadline()
    }

    /// Abandon a pending sequence whose deadline passed.
    pub(super) fn expire_input(&mut self, now: Instant) {
        if self.input.seq.expire(now) {
            self.sync_pending_notice();
        }
    }

    // ---- keys -------------------------------------------------------------

    /// Whether an autorepeat of `k` would answer a question a single press is
    /// for: the pairing question, a dialog's activating key or Escape, the
    /// Connections picker's Enter (its first Enter asks, its second applies)
    /// and its Escape while it is asking, a pull request link's Enter (one
    /// whose text is not its address asks first), the replacement
    /// confirmation's Enter, Space and Escape. Checked in the order `on_key`
    /// routes keys.
    fn repeat_answers_a_question(&self, k: &KeyInput) -> bool {
        if self.pair.is_some() {
            return true;
        }
        if let Some(d) = &self.dialog {
            return k.key == Some(Key::Escape) || d.activated_by(k);
        }
        match &self.surfaces.overlay {
            // Escape also goes back and closes there; only a pending
            // confirmation makes it an answer.
            Some(crate::surfaces::Overlay::Bindings(s)) => {
                k.key == Some(Key::Enter) || (k.key == Some(Key::Escape) && s.confirm.is_some())
            }
            Some(crate::surfaces::Overlay::PullRequest(_)) => k.key == Some(Key::Enter),
            Some(crate::surfaces::Overlay::Search(s))
                if s.mode == crate::surfaces::search::Mode::Confirm =>
            {
                matches!(k.key, Some(Key::Enter | Key::Char(' ') | Key::Escape))
            }
            _ => false,
        }
    }

    pub(super) fn on_key(&mut self, mut k: KeyInput, repeat: bool, fx: &mut Vec<Effect>) {
        self.mods = k.mods;
        #[cfg(target_os = "macos")]
        let option_text = !self.prefs().option_as_meta
            && k.mods.contains(Mods::ALT)
            && !k.mods.contains(Mods::CTRL)
            && !k.mods.contains(Mods::SUPER)
            && k.text
                .as_deref()
                .is_some_and(|text| !text.is_empty() && !text.chars().any(char::is_control));
        #[cfg(not(target_os = "macos"))]
        let option_text = false;
        // Keep the one editor shortcut that intentionally uses Option as
        // Meta. Other Option presses belong to the layout text layer, so do
        // not let their physical keys trigger global, surface, or mode binds.
        let option_meta_binding = option_text
            && self.input.mode == crate::actions::InputMode::Emacs
            && k.key == Some(Key::Char('x'))
            && !self.tui_active()
            && self.pair.is_none()
            && self.dialog.is_none()
            && self.surfaces.overlay.is_none()
            && self.menu.is_none()
            && !self.sb.filter_editing
            && self.input.preedit.is_none()
            && self.search.is_none()
            && self.palette.is_none();
        if option_text && !option_meta_binding {
            k = KeyInput {
                key: None,
                text: k.text.clone(),
                mods: Mods::NONE,
            };
            self.mods = Mods::NONE;
        }
        // Timers are delivered as separate events. A key may arrive after its
        // deadline but before that timer event, so expire synchronously before
        // trying either matcher.
        self.expire_input(self.now);
        // A held key repeats: text and terminal input want that, but a question
        // answered by one press must not be answered again by the repeat.
        if repeat && self.repeat_answers_a_question(&k) {
            return;
        }
        // A pending pairing question takes every key.
        if self.pair.is_some() {
            self.pair_key(&k, fx);
            return;
        }
        // A dialog asked from inside a surface (discard, cancel a run, push) is
        // above it: it takes the keys, so Enter on a fresh confirmation is
        // Cancel's and never the surface's.
        if self.dialog.is_some() {
            self.dialog_key(&k, fx);
            return;
        }
        // An open surface (help, settings, keymap, inbox) owns the keyboard too.
        if self.surfaces.overlay.is_some() {
            self.surface_key(&k, fx);
            return;
        }
        // A sidebar dialog or menu, a drag in progress, the filter line.
        if self.overlay_key(&k, fx) {
            return;
        }
        // The IME owns the keyboard while composing: nothing is forwarded.
        if self.input.preedit.is_some() {
            return;
        }
        // TUI mode: the keymap is bypassed; the leader leaves, the rest is the TUI's.
        if self.tui_active() {
            self.apply_touch_control(&mut k);
            self.tui_key(&k, fx);
            return;
        }
        let ctx = self.key_ctx();
        if let Some(key) = k.key {
            let q = Query {
                ctx,
                locked: self.input.key_lock,
            };
            let feed = self.input.keymap.feed_in_mode(
                &mut self.input.seq,
                key,
                k.mods,
                q,
                self.input.mode,
                self.now,
            );
            self.sync_pending_notice();
            match feed {
                Feed::Action(a) => {
                    self.dispatch(a, fx);
                    return;
                }
                Feed::Pending => {
                    // Only one prefix may own the next key. The keymap wins
                    // when a GUI chord starts while an editor prefix is live.
                    return;
                }
                Feed::Aborted => return,
                Feed::Pass => {
                    // The Emacs M-x binding gets first chance to match. An
                    // unclaimed Option press falls back to layout text instead
                    // of sending an ESC-prefixed key.
                    if option_meta_binding {
                        k.key = None;
                        k.mods = Mods::NONE;
                    }
                }
            }
        }
        match ctx {
            Ctx::Palette => self.palette_type(&k, fx),
            Ctx::PaneInteractive => {
                self.apply_touch_control(&mut k);
                self.type_into_focused(&k, fx);
            }
            Ctx::TextInput => self.search_type(&k, fx),
            Ctx::Chrome | Ctx::Panel | Ctx::PaneObserver => {}
        }
    }

    /// Keep the status-bar hint in step with the pending sequence.
    fn sync_pending_notice(&mut self) {
        let want = self.pending_keys().map(|k| format!("{k} …  (Esc cancels)"));
        if want == self.input.pending_notice {
            return;
        }
        if self.notice == self.input.pending_notice {
            self.notice = None;
        }
        if let Some(w) = &want {
            self.notice = Some(w.clone());
        }
        self.input.pending_notice = want;
        self.damage.statusbar = true;
        self.urgent = true;
    }

    /// A key the keymap did not claim, in the palette's query line: the same
    /// editing every text input has (select all, word delete, Home/End, the
    /// clipboard).
    fn palette_type(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        // The pane search's scope keys (Alt+S, Alt+Shift+S).
        if self.pane_search_key(k) {
            return;
        }
        match edit_for_key(k) {
            Some(KeyEdit::Paste) => fx.push(Effect::ReadClipboard),
            Some(KeyEdit::Edit(e)) => self.palette_edit(e, fx),
            None => {}
        }
    }

    /// Apply one edit to the palette's query and refilter when it changed.
    pub(super) fn palette_edit(&mut self, e: Edit, fx: &mut Vec<Effect>) {
        let Some(p) = &mut self.palette else { return };
        let out = p.input.apply(e);
        if let Some(text) = out.clipboard {
            fx.push(Effect::WriteClipboard(text));
        }
        p.query = p.input.text().to_string();
        if out.changed {
            self.refilter();
        } else {
            self.input_chrome();
        }
    }

    pub(super) fn type_into_focused(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        let Some(p) = self.focused() else { return };
        if let Some(b) = pty_bytes(k, &Self::modes(p)) {
            self.send_to_focused(b, fx);
        }
    }

    /// Use up the accessory row's Ctrl latch; `true` when it was set. A latch
    /// the row is not showing is left alone: it must not alter a key unseen.
    fn take_touch_control(&mut self) -> bool {
        if !self.touch_control || !self.touch_accessory_visible() {
            return false;
        }
        self.touch_control = false;
        self.input_chrome();
        true
    }

    /// Fold the accessory row's Ctrl latch into a key bound for the program.
    /// In a native pane this runs after the keymap, like the row's own keys: a
    /// latched letter is the program's, never a client shortcut.
    fn apply_touch_control(&mut self, k: &mut KeyInput) {
        // A dead key's own press types nothing: the latch waits for the letter.
        if k.key.is_none() && k.text.as_deref().is_none_or(str::is_empty) {
            return;
        }
        if !self.take_touch_control() {
            return;
        }
        if k.key.is_none() {
            k.key = k.text.as_deref().and_then(single_char).map(Key::Char);
        }
        if k.key.is_some() {
            k.mods |= Mods::CTRL;
        }
    }

    // ---- IME --------------------------------------------------------------

    /// The IME's composition changed (empty `text` ends it).
    pub(super) fn on_preedit(&mut self, text: String, cursor: Option<(usize, usize)>) {
        self.input.seq.clear();
        self.sync_pending_notice();
        let next = (!text.is_empty()).then_some(Preedit { text, cursor });
        if next == self.input.preedit {
            return;
        }
        let shown = || {
            next.clone().map(|p| crate::ui::text_input::Preedit {
                text: p.text,
                cursor: p.cursor,
            })
        };
        if let Some(d) = self.dialog.as_mut() {
            d.set_preedit(shown());
        } else if self.search.is_some() {
            self.search_preedit(shown());
        } else if let Some(crate::surfaces::Overlay::Bindings(state)) = &mut self.surfaces.overlay {
            state.filter.set_preedit(shown());
        } else if let Some(crate::surfaces::Overlay::Launch(state)) = &mut self.surfaces.overlay {
            state.filter.set_preedit(shown());
        }
        self.input.preedit = next;
        self.damage_ime();
    }

    /// The IME committed `text`: delivered as ordinary text, and the
    /// composition ends.
    pub(super) fn on_ime_commit(&mut self, text: String, fx: &mut Vec<Effect>) {
        if self.pair.is_some() {
            // The confirmation takes no text.
            return;
        }
        if self.surfaces.overlay.is_some() {
            if self.input.preedit.take().is_some() {
                self.damage_ime();
            }
            let t: String = text.chars().filter(|c| !c.is_control()).collect();
            self.surface_commit(&t);
            return;
        }
        if self.dialog.is_some() {
            // The commit ends the composition the dialog's field was showing.
            self.input.preedit = None;
        }
        if self.overlay_text(&text, fx) {
            return;
        }
        if self.input.preedit.take().is_some() {
            self.damage_ime();
        }
        if self.search.is_some() {
            let t: String = text.chars().filter(|c| !c.is_control()).collect();
            self.search_preedit(None);
            self.search_insert(&t, false);
        } else if self.palette.is_some() {
            let t: String = text.chars().filter(|c| !c.is_control()).collect();
            self.palette_edit(Edit::Insert(t), fx);
        } else if self.typing() {
            // Any commit uses up the accessory row's Ctrl; only a single
            // character has a Ctrl form, longer text is typed as it is.
            if self.take_touch_control()
                && let Some(c) = single_char(&text)
            {
                let k = KeyInput {
                    // A soft keyboard capitalises by itself: this is Ctrl+C,
                    // not Ctrl+Shift+C.
                    key: Some(Key::Char(c.to_ascii_lowercase())),
                    text: None,
                    mods: Mods::CTRL,
                };
                if self.tui_active() {
                    self.tui_key(&k, fx);
                } else {
                    self.type_into_focused(&k, fx);
                }
                return;
            }
            self.send_to_focused(text.into_bytes(), fx);
        }
    }

    fn damage_ime(&mut self) {
        match self.ime_target() {
            ImeTarget::Pane(id) => {
                self.damage.panes.insert(id);
                // The composition is drawn by the overlay zone.
                self.damage.chrome = true;
                self.urgent = true;
            }
            ImeTarget::Palette | ImeTarget::Search | ImeTarget::Dialog | ImeTarget::Nowhere => {
                self.input_chrome()
            }
        }
    }

    // ---- actions owned by input ----------------------------------------------

    /// Run the actions that exist for input: key lock, history paging, sidebar
    /// and palette navigation, sidebar width, theme cycling.
    pub(super) fn dispatch_input(&mut self, action: UiAction, fx: &mut Vec<Effect>) {
        match action {
            UiAction::ToggleKeyLock => {
                self.input.key_lock = !self.input.key_lock;
                self.notice = Some(
                    if self.input.key_lock {
                        "key lock on: every key goes to the program (toggle again to unlock)"
                    } else {
                        "key lock off"
                    }
                    .into(),
                );
                self.damage.statusbar = true;
                self.urgent = true;
            }
            UiAction::ScrollUp | UiAction::ScrollDown => {
                if self.focus == Focus::Center {
                    let page = i32::from(self.focused_content_rows());
                    self.scroll_focused(if action == UiAction::ScrollUp {
                        page
                    } else {
                        -page
                    });
                }
            }
            UiAction::SidebarNarrower | UiAction::SidebarWider => {
                let d = if action == UiAction::SidebarWider {
                    SIDEBAR_STEP
                } else {
                    -SIDEBAR_STEP
                };
                let w = (self.sidebar_w + d).clamp(layout::SIDEBAR_MIN, layout::SIDEBAR_MAX);
                if w != self.sidebar_w {
                    self.sidebar_w = w;
                    self.geometry();
                }
            }
            UiAction::CycleTheme => self.cycle_theme(),
            UiAction::BackToSidebar => {
                if self.sidebar_visible {
                    self.dispatch(UiAction::FocusSidebar, fx);
                }
            }
            UiAction::Sidebar(k) => self.sidebar_key(k, fx),
            UiAction::Panel(k) => self.panel_key(k, fx),
            UiAction::PaletteNav(k) => self.palette_nav(k, fx),
            _ => {}
        }
    }

    fn cycle_theme(&mut self) {
        let names = self.theme_names();
        let next = names
            .iter()
            .position(|n| *n == self.theme.name)
            .map_or(0, |i| (i + 1) % names.len());
        if let Some(t) = names.get(next).and_then(|n| self.resolve_theme(n)) {
            self.notice = Some(format!("theme: {}", t.name));
            self.theme = t;
            self.damage.statusbar = true;
            self.geometry();
        }
    }

    fn palette_nav(&mut self, k: PaletteKey, fx: &mut Vec<Effect>) {
        match k {
            PaletteKey::Run => self.palette_run(None, fx),
            PaletteKey::Up => self.palette_move(-1),
            PaletteKey::Down => self.palette_move(1),
            PaletteKey::PageUp => self.palette_move(-(layout::PALETTE_VISIBLE as isize)),
            PaletteKey::PageDown => self.palette_move(layout::PALETTE_VISIBLE as isize),
            PaletteKey::Backspace => self.palette_edit(Edit::Backspace, fx),
        }
    }

    fn sidebar_key(&mut self, k: SidebarKey, fx: &mut Vec<Effect>) {
        if self.focus != Focus::Sidebar {
            return;
        }
        let idx = self
            .selected
            .as_ref()
            .and_then(|s| self.rows.iter().position(|r| &r.key == s));
        let n = self.rows.len();
        if n == 0 {
            return;
        }
        let go = |app: &mut Self, i: usize, fx: &mut Vec<Effect>| {
            let key = app.rows[i].key.clone();
            app.select(key, fx);
        };
        match k {
            SidebarKey::Down => go(self, idx.map_or(0, |i| (i + 1).min(n - 1)), fx),
            SidebarKey::Up => go(self, idx.map_or(0, |i| i.saturating_sub(1)), fx),
            SidebarKey::First => go(self, 0, fx),
            SidebarKey::Last => go(self, n - 1, fx),
            SidebarKey::Open | SidebarKey::Collapse => {
                if let Some(i) = idx {
                    self.activate_row(i, k == SidebarKey::Collapse, fx);
                }
            }
            SidebarKey::NewSession => {
                let wt = self.panel_worktree();
                self.open_shell(wt, None, fx);
            }
        }
    }

    // ---- pointer --------------------------------------------------------------

    /// A press inside pane `id`'s content area.
    pub(super) fn press_pane(
        &mut self,
        id: PaneId,
        button: PointerButton,
        focus_click: bool,
        x: f32,
        y: f32,
        fx: &mut Vec<Effect>,
    ) {
        let b = match button {
            PointerButton::Left => MouseButton::Left,
            PointerButton::Middle => MouseButton::Middle,
            PointerButton::Right => MouseButton::Right,
        };
        // The scrollbar's strip, and a Ctrl+click on a link, are the client's
        // whatever the program is doing with the mouse.
        if button == PointerButton::Left {
            if let Some(grab) = self.scrollbar_press(id, x, y) {
                self.drag = Some(Drag::Scrollbar { pane: id, grab });
                return;
            }
            if !focus_click && self.mods.contains(Mods::CTRL) && self.open_link_at(id, x, y, fx) {
                self.drag = Some(Drag::Local);
                return;
            }
        }
        let l = self.layout();
        let cell = self.pane_cell(&l, id, x, y);
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let reporting = p.interactive && Self::modes(p).mouse != MouseMode::None;
        let route = press_route(PressCtx {
            focus_click,
            interactive: p.interactive,
            reporting,
            shift: self.mods.contains(Mods::SHIFT),
        });
        p.pointer = cell;
        match route {
            PressRoute::Report => {
                p.button = Some(b);
                self.drag = Some(Drag::Pane(id));
                self.mouse_to_pane(id, MouseKind::Press(b), fx);
            }
            // The drag and release that follow belong to the client, not the program.
            PressRoute::FocusOnly => self.drag = Some(Drag::Local),
            PressRoute::LocalSelect if button == PointerButton::Left => {
                self.select_press(id, x, y);
                self.drag = Some(Drag::Select(id));
            }
            PressRoute::LocalSelect => self.drag = Some(Drag::Local),
        }
    }

    /// `lines` of wheel over pane `id` at `(x, y)`.
    pub(super) fn wheel_pane(
        &mut self,
        id: PaneId,
        lines: f32,
        x: f32,
        y: f32,
        fx: &mut Vec<Effect>,
    ) {
        // Accumulate fractional (touchpad) deltas into whole lines.
        let n = match self.panes.get_mut(&id) {
            Some(p) => {
                p.wheel_accum += lines;
                let n = p.wheel_accum.trunc();
                p.wheel_accum -= n;
                n as i32
            }
            None => return,
        };
        let Some(p) = self.panes.get(&id) else { return };
        let modes = Self::modes(p);
        let alt_screen = p.term.lock().alt_screen();
        let route = wheel_route(WheelCtx {
            interactive: p.interactive,
            reporting: modes.mouse != MouseMode::None,
            shift: self.mods.contains(Mods::SHIFT),
            alt_screen,
            alternate_scroll: modes.alternate_scroll,
        });
        if route == WheelRoute::Scrollback {
            // Whole rows scroll now; the remainder is a sub-row glide.
            self.scroll_smooth(id, n);
            return;
        }
        if let Some(p) = self.panes.get_mut(&id) {
            p.scroll_frac = 0.0;
        }
        if n == 0 {
            return;
        }
        match route {
            WheelRoute::Report => {
                let l = self.layout();
                let cell = self.pane_cell(&l, id, x, y);
                if let Some(p) = self.panes.get_mut(&id) {
                    p.pointer = cell;
                }
                let kind = if n > 0 {
                    MouseKind::WheelUp
                } else {
                    MouseKind::WheelDown
                };
                for _ in 0..n.unsigned_abs().min(mouse::MAX_WHEEL_STEPS as u32) {
                    self.mouse_to_pane(id, kind, fx);
                }
            }
            WheelRoute::ArrowKeys => {
                let bytes = wheel_arrows(n, &modes);
                if !bytes.is_empty() {
                    fx.push(Effect::Net(NetCmd::Input { pane: id, bytes }));
                }
            }
            WheelRoute::Scrollback => {}
        }
    }
}
