//! winit input → the app's neutral input types: the platform edge.
//!
//! Everything toolkit-specific about a key press is decided here, once, and the
//! app core ([`crate::app`]) only ever sees a [`KeyInput`]:
//!
//! - **Layers that type text are not chords.** AltGr (German `AltGr+ß` → `\`,
//!   French `AltGr+0` → `@`, Polish `AltGr+a` → `ą`), Windows' Ctrl+Alt ≡ AltGr
//!   convention, and macOS Option (`Option+L` → `¬`) deliver *text*, with no
//!   modifiers: they never match an Alt binding and are never ESC-prefixed.
//!   macOS Option can instead be Meta ([`KeyPolicy::option_as_meta`], default
//!   off, so Option types characters as it does in every Mac terminal).
//! - **Ctrl chords use the key, not the glyph.** On a Cyrillic layout Ctrl+C
//!   arrives as Ctrl+`с`; the physical key restores `c` so the program gets
//!   0x03.
//! - **The numeric keypad** is told apart from the main block (NumLock on
//!   types digits, off navigates).
//! - **IME** composition becomes [`UiEvent::ImePreedit`] / [`UiEvent::Ime`].

use thegn_term::input::{Key as TKey, KeypadKey, Mods};
use winit::event::{ElementState, Ime, KeyEvent, MouseButton};
use winit::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey, PhysicalKey};
use winit::window::CursorIcon;

use crate::app::{CursorKind, KeyInput, PointerButton, UiEvent};

/// winit modifiers → terminal modifiers.
pub fn mods(m: ModifiersState) -> Mods {
    let mut out = Mods::NONE;
    if m.shift_key() {
        out |= Mods::SHIFT;
    }
    if m.control_key() {
        out |= Mods::CTRL;
    }
    if m.alt_key() {
        out |= Mods::ALT;
    }
    if m.super_key() {
        out |= Mods::SUPER;
    }
    out
}

/// winit's logical key and location → `thegn_term`'s neutral key.
///
/// The keypad (`KeyLocation::Numpad`) maps to [`TKey::Keypad`] when NumLock is
/// on (winit reports the digit or operator) and to the navigation key when it
/// is off (winit reports `Home`, `ArrowLeft`, …).
pub fn translate(k: &Key, location: KeyLocation) -> Option<TKey> {
    let numpad = location == KeyLocation::Numpad;
    Some(match k {
        Key::Named(n) => match n {
            NamedKey::Enter if numpad => TKey::Keypad(KeypadKey::Enter),
            NamedKey::Enter => TKey::Enter,
            NamedKey::Backspace => TKey::Backspace,
            NamedKey::Tab => TKey::Tab,
            NamedKey::Escape => TKey::Escape,
            NamedKey::Space => TKey::Char(' '),
            NamedKey::ArrowLeft => TKey::Left,
            NamedKey::ArrowRight => TKey::Right,
            NamedKey::ArrowUp => TKey::Up,
            NamedKey::ArrowDown => TKey::Down,
            NamedKey::Home => TKey::Home,
            NamedKey::End => TKey::End,
            NamedKey::Insert => TKey::Insert,
            NamedKey::Delete => TKey::Delete,
            NamedKey::PageUp => TKey::PageUp,
            NamedKey::PageDown => TKey::PageDown,
            NamedKey::F1 => TKey::F(1),
            NamedKey::F2 => TKey::F(2),
            NamedKey::F3 => TKey::F(3),
            NamedKey::F4 => TKey::F(4),
            NamedKey::F5 => TKey::F(5),
            NamedKey::F6 => TKey::F(6),
            NamedKey::F7 => TKey::F(7),
            NamedKey::F8 => TKey::F(8),
            NamedKey::F9 => TKey::F(9),
            NamedKey::F10 => TKey::F(10),
            NamedKey::F11 => TKey::F(11),
            NamedKey::F12 => TKey::F(12),
            _ => return None,
        },
        Key::Character(s) => {
            let mut chars = s.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            if numpad {
                return Some(match c {
                    '0'..='9' => TKey::Keypad(KeypadKey::Digit(c as u8 - b'0')),
                    '.' | ',' => TKey::Keypad(KeypadKey::Decimal),
                    '+' => TKey::Keypad(KeypadKey::Add),
                    '-' => TKey::Keypad(KeypadKey::Subtract),
                    '*' => TKey::Keypad(KeypadKey::Multiply),
                    '/' => TKey::Keypad(KeypadKey::Divide),
                    '=' => TKey::Keypad(KeypadKey::Equals),
                    other => TKey::Char(other),
                });
            }
            TKey::Char(c)
        }
        // A dead key's own press types nothing; the composed character
        // arrives with the next key's text.
        _ => return None,
    })
}

/// A modifier key itself, as the platform reports its press and release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModKey {
    /// Shift.
    Shift,
    /// Control.
    Ctrl,
    /// Left Alt / Option.
    LeftAlt,
    /// Right Alt / Option.
    RightAlt,
    /// AltGraph: the layer-3 key (right Alt on most non-US layouts).
    AltGr,
    /// Super / Meta / Cmd.
    Super,
}

/// The modifier a key *is*, if any.
pub fn modifier_key(k: &Key, location: KeyLocation) -> Option<ModKey> {
    match k {
        Key::Named(NamedKey::Control) => Some(ModKey::Ctrl),
        Key::Named(NamedKey::Shift) => Some(ModKey::Shift),
        Key::Named(NamedKey::Alt) if location == KeyLocation::Right => Some(ModKey::RightAlt),
        Key::Named(NamedKey::Alt) => Some(ModKey::LeftAlt),
        Key::Named(NamedKey::AltGraph) => Some(ModKey::AltGr),
        Key::Named(NamedKey::Super | NamedKey::Meta) => Some(ModKey::Super),
        _ => None,
    }
}

/// The US-layout character of a physical key, for the few places that need
/// "the key, not the glyph" (Ctrl chords on a non-Latin layout, Option-as-Meta).
pub fn physical_char(code: KeyCode) -> Option<char> {
    use KeyCode as K;
    Some(match code {
        K::KeyA => 'a',
        K::KeyB => 'b',
        K::KeyC => 'c',
        K::KeyD => 'd',
        K::KeyE => 'e',
        K::KeyF => 'f',
        K::KeyG => 'g',
        K::KeyH => 'h',
        K::KeyI => 'i',
        K::KeyJ => 'j',
        K::KeyK => 'k',
        K::KeyL => 'l',
        K::KeyM => 'm',
        K::KeyN => 'n',
        K::KeyO => 'o',
        K::KeyP => 'p',
        K::KeyQ => 'q',
        K::KeyR => 'r',
        K::KeyS => 's',
        K::KeyT => 't',
        K::KeyU => 'u',
        K::KeyV => 'v',
        K::KeyW => 'w',
        K::KeyX => 'x',
        K::KeyY => 'y',
        K::KeyZ => 'z',
        K::Digit0 => '0',
        K::Digit1 => '1',
        K::Digit2 => '2',
        K::Digit3 => '3',
        K::Digit4 => '4',
        K::Digit5 => '5',
        K::Digit6 => '6',
        K::Digit7 => '7',
        K::Digit8 => '8',
        K::Digit9 => '9',
        K::Minus => '-',
        K::Equal => '=',
        K::BracketLeft => '[',
        K::BracketRight => ']',
        K::Backslash => '\\',
        K::Semicolon => ';',
        K::Quote => '\'',
        K::Comma => ',',
        K::Period => '.',
        K::Slash => '/',
        K::Backquote => '`',
        K::Space => ' ',
        _ => return None,
    })
}

/// The host the keyboard policy is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    /// macOS: Option types characters.
    Mac,
    /// Windows: AltGr is reported as Ctrl+Alt.
    Windows,
    /// Everything else (X11, Wayland, the browser).
    Other,
}

/// The host this binary was built for.
pub const HOST: Host = if cfg!(target_os = "macos") {
    Host::Mac
} else if cfg!(target_os = "windows") {
    Host::Windows
} else {
    Host::Other
};

/// How platform quirks resolve into text-or-chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyPolicy {
    /// The platform.
    pub host: Host,
    /// macOS: Option acts as Meta (`ESC`-prefixed chords) instead of typing
    /// its layer (`Option+L` → `¬`). Off by default, matching every Mac
    /// terminal; chords then use Cmd.
    pub option_as_meta: bool,
}

impl Default for KeyPolicy {
    fn default() -> Self {
        Self {
            host: HOST,
            option_as_meta: false,
        }
    }
}

/// The modifiers in force when a key is released to the app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModState {
    /// Shift.
    pub shift: bool,
    /// Control (on Windows this includes AltGr's fake Control).
    pub ctrl: bool,
    /// Alt / Option, either side.
    pub alt: bool,
    /// The AltGraph key is down.
    pub altgr: bool,
    /// Super / Cmd.
    pub sup: bool,
}

/// What the platform said about one key press, before the policy decides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyFact {
    /// The neutral key, when it has one.
    pub key: Option<TKey>,
    /// The text the layout committed for this press.
    pub text: Option<String>,
    /// The key's US-layout character.
    pub physical: Option<char>,
}

/// Decide how a key press reaches the app: as **text** (a layout layer typed
/// it) or as a **chord** (modifiers + key). See the module docs.
pub fn resolve(f: &KeyFact, ms: ModState, p: KeyPolicy) -> KeyInput {
    let printable = f
        .text
        .as_deref()
        .filter(|t| !t.is_empty() && !t.chars().any(char::is_control));
    // winit exposes printable Ctrl+Alt browser key values as text. On macOS,
    // it also derives `KeyEvent.text` from the logical key, so Ctrl+Option
    // letters carry text even though the user pressed a shortcut. Recognize
    // selectors from the physical key when possible and discard that
    // synthesized text. A real AltGr key still owns its layout layer.
    let selector_key = f.physical.or(match f.key {
        Some(TKey::Char(c)) => Some(c),
        _ => None,
    });
    let mode_selector = (cfg!(target_arch = "wasm32") || p.host == Host::Mac)
        && ms.ctrl
        && ms.alt
        && !ms.altgr
        && matches!(selector_key, Some('n' | 'v' | 'e'));
    // Ctrl+Alt is a shortcut chord unless the platform identified a real
    // AltGr layer. Do not turn configured selectors such as Ctrl+Alt+J into
    // layout text merely because the browser supplied a printable glyph.
    let ctrl_alt_chord =
        ms.ctrl && ms.alt && !ms.altgr && (p.host == Host::Mac || cfg!(target_arch = "wasm32"));
    // The selector chord takes precedence over synthesized Option text. A
    // plain Option press still owns its layout layer, and real AltGr remains
    // a text layer even when its physical key is N, V, or E.
    let option_as_text = ms.alt && !ms.ctrl && p.host == Host::Mac && !p.option_as_meta;
    // A dead Option key has no text yet. Do not turn its physical key into an
    // Alt chord: the next key (or an IME commit) will carry the composition.
    if option_as_text && f.key.is_none() && printable.is_none() {
        return KeyInput {
            key: None,
            text: None,
            mods: Mods::NONE,
        };
    }
    let layer = !ms.sup && (ms.altgr || (ms.ctrl && ms.alt && !ctrl_alt_chord));
    if let (true, Some(t)) = (layer, printable) {
        let mut cs = t.chars();
        let key = match (cs.next(), cs.next()) {
            (Some(c), None) => Some(TKey::Char(c)),
            _ => None,
        };
        return KeyInput {
            key,
            text: Some(t.to_string()),
            mods: Mods::NONE,
        };
    }
    let mut mods = Mods::NONE;
    if ms.shift {
        mods |= Mods::SHIFT;
    }
    // Windows reports AltGr as Ctrl+Alt: the Ctrl is the layer's, not the user's.
    if ms.ctrl && !(ms.altgr && p.host == Host::Windows) {
        mods |= Mods::CTRL;
    }
    if ms.alt || ms.altgr {
        mods |= Mods::ALT;
    }
    if ms.sup {
        mods |= Mods::SUPER;
    }
    let mut key = f.key;
    // macOS can report Ctrl+Option selectors as dead keys on some layouts.
    // The physical key is still the selector even when winit has no logical
    // key or committed text for that press.
    if ctrl_alt_chord && let Some(c) = f.physical {
        key = Some(TKey::Char(c));
    } else if mode_selector && let Some(c) = selector_key {
        key = Some(TKey::Char(c));
    }
    if option_as_text && let Some(c) = f.physical {
        key = Some(TKey::Char(c));
    }
    // Ctrl chords are about the key, not the glyph (Ctrl+С on a Russian layout
    // is Ctrl+C); Option-as-Meta wants the base letter, not `∫`.
    let base = mods.contains(Mods::CTRL)
        || (mods.contains(Mods::ALT) && p.host == Host::Mac && p.option_as_meta);
    if base
        && let Some(TKey::Char(c)) = key
        && !c.is_ascii()
        && let Some(pc) = f.physical
    {
        key = Some(TKey::Char(pc));
    }
    // The browser reports Space as a named key and winit's web backend may
    // attach no text to it, while every text field types from `text`. Space is
    // the one printable key whose text is knowable from the key alone, so it is
    // supplied here, once, for an unmodified press: no consumer has to know.
    let text = (!mode_selector && !ctrl_alt_chord)
        .then(|| f.text.clone())
        .flatten()
        .or_else(|| {
            let chord =
                mods.contains(Mods::CTRL) || mods.contains(Mods::ALT) || mods.contains(Mods::SUPER);
            (key == Some(TKey::Char(' ')) && !chord).then(|| " ".to_string())
        });
    KeyInput { key, text, mods }
}

const ALL_MODS: [Mods; 4] = [Mods::SHIFT, Mods::CTRL, Mods::ALT, Mods::SUPER];

#[derive(Clone, Copy, Debug, Default)]
struct Held {
    shift: bool,
    ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    altgr: bool,
    sup: bool,
}

impl Held {
    fn set(&mut self, m: ModKey, down: bool) {
        match m {
            ModKey::Shift => self.shift = down,
            ModKey::Ctrl => self.ctrl = down,
            ModKey::LeftAlt => self.left_alt = down,
            ModKey::RightAlt => self.right_alt = down,
            ModKey::AltGr => self.altgr = down,
            ModKey::Super => self.sup = down,
        }
    }
}

/// Puts the right modifiers on every key press, whatever order the
/// platform reports them in, and resolves AltGr / Option into text.
///
/// winit's web backend delivers a chord's `KeyboardInput` *before* the
/// `ModifiersChanged` that carries its modifier flags (`window_target.rs`:
/// `once(KeyboardInput).chain(modifiers_changed)`), and browser automation may
/// send no separate Control/Shift keydown at all. So a key press is held as
/// pending and released — with the modifiers known by then — on the next
/// `ModifiersChanged`, the next key, any other event, or the end of the
/// event batch (`about_to_wait`). Held modifier keys (from their own
/// press/release events) are unioned in, so a missing `ModifiersChanged`
/// cannot drop a chord either; a reported release clears them. AltGraph is
/// tracked on its own (winit's modifier flags do not carry it on X11/Wayland),
/// so it is cleared only by its own release or [`ChordGate::reset`].
#[derive(Debug, Default)]
pub struct ChordGate {
    reported: Mods,
    held: Held,
    pending: Option<KeyFact>,
    /// The pending press is an autorepeat.
    pending_repeat: bool,
    /// The press most recently released by `flush` was an autorepeat.
    released_repeat: bool,
    policy: KeyPolicy,
}

impl ChordGate {
    /// A gate with an explicit policy (tests, a configured `option_as_meta`).
    pub fn with_policy(policy: KeyPolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    /// Change `option_as_meta` (macOS) at run time.
    pub fn set_option_as_meta(&mut self, on: bool) {
        self.policy.option_as_meta = on;
    }

    /// The modifier state in force.
    pub fn mod_state(&self) -> ModState {
        let (r, h) = (self.reported, self.held);
        ModState {
            shift: r.contains(Mods::SHIFT) || h.shift,
            ctrl: r.contains(Mods::CTRL) || h.ctrl,
            alt: r.contains(Mods::ALT) || h.left_alt || h.right_alt,
            altgr: h.altgr,
            sup: r.contains(Mods::SUPER) || h.sup,
        }
    }

    /// The modifiers in force, as the terminal encoder sees them (AltGr
    /// counts as Alt).
    pub fn mods(&self) -> Mods {
        let m = self.mod_state();
        let mut out = Mods::NONE;
        for (on, bit) in [
            (m.shift, Mods::SHIFT),
            (m.ctrl, Mods::CTRL),
            (m.alt || m.altgr, Mods::ALT),
            (m.sup, Mods::SUPER),
        ] {
            if on {
                out |= bit;
            }
        }
        out
    }

    /// The platform reported modifier state `m`; releases the pending key
    /// with it.
    pub fn on_modifiers(&mut self, m: Mods) -> Option<KeyInput> {
        for b in ALL_MODS {
            if !m.contains(b) {
                match b {
                    Mods::SHIFT => self.held.shift = false,
                    Mods::CTRL => self.held.ctrl = false,
                    Mods::ALT => {
                        self.held.left_alt = false;
                        self.held.right_alt = false;
                    }
                    _ => self.held.sup = false,
                }
            }
        }
        self.reported = m;
        self.flush()
    }

    /// A key event. Returns the key press made ready by it (a previously
    /// pending one); a new non-modifier press becomes pending.
    pub fn on_key(
        &mut self,
        fact: KeyFact,
        modifier: Option<ModKey>,
        pressed: bool,
    ) -> Option<KeyInput> {
        self.on_key_event(fact, modifier, pressed, false)
    }

    /// A key event, with whether the platform reported it as an autorepeat.
    /// Otherwise the same as [`ChordGate::on_key`].
    pub fn on_key_event(
        &mut self,
        fact: KeyFact,
        modifier: Option<ModKey>,
        pressed: bool,
        repeat: bool,
    ) -> Option<KeyInput> {
        let ready = self.flush();
        match (modifier, pressed) {
            (Some(m), down) => self.held.set(m, down),
            (None, true) => {
                self.pending = Some(fact);
                self.pending_repeat = repeat;
            }
            (None, false) => {}
        }
        ready
    }

    /// The app event for a press the gate just released.
    fn released_event(&self, key: KeyInput) -> UiEvent {
        if self.released_repeat {
            UiEvent::KeyRepeat(key)
        } else {
            UiEvent::Key(key)
        }
    }

    /// [`ChordGate::flush`], as the app event.
    pub fn flush_event(&mut self) -> Option<UiEvent> {
        let key = self.flush()?;
        Some(self.released_event(key))
    }

    /// [`ChordGate::on_modifiers`], as the app event.
    pub fn modifiers_event(&mut self, m: Mods) -> Option<UiEvent> {
        let key = self.on_modifiers(m)?;
        Some(self.released_event(key))
    }

    /// Release the pending key press, if any.
    pub fn flush(&mut self) -> Option<KeyInput> {
        let fact = self.pending.take()?;
        self.released_repeat = std::mem::take(&mut self.pending_repeat);
        Some(resolve(&fact, self.mod_state(), self.policy))
    }

    /// Whether the key press last released (by `on_key`, `on_modifiers` or
    /// `flush`) was an autorepeat.
    pub fn released_repeat(&self) -> bool {
        self.released_repeat
    }

    /// Forget everything (focus lost). The policy survives.
    pub fn reset(&mut self) {
        *self = Self {
            policy: self.policy,
            ..Self::default()
        };
    }
}

/// What the gate reads from one platform key event.
#[derive(Clone, Copy, Debug)]
pub struct KeyParts<'a> {
    /// The layout's key.
    pub logical: &'a Key,
    /// Where on the keyboard it is.
    pub location: KeyLocation,
    /// The text the layout committed.
    pub text: Option<&'a str>,
    /// The physical key.
    pub physical: PhysicalKey,
    /// Pressed or released.
    pub state: ElementState,
    /// The platform's autorepeat of a held key.
    pub repeat: bool,
}

/// A platform key event. winit's [`KeyEvent`] has private fields and cannot be
/// built outside winit, so [`gate_key`] reads it through this.
pub trait PlatformKey {
    /// The event's parts.
    fn parts(&self) -> KeyParts<'_>;
}

impl PlatformKey for KeyEvent {
    fn parts(&self) -> KeyParts<'_> {
        KeyParts {
            logical: &self.logical_key,
            location: self.location,
            text: self.text.as_deref(),
            physical: self.physical_key,
            state: self.state,
            repeat: self.repeat,
        }
    }
}

/// Feed a platform key event through `gate`; returns the app event for the
/// press it released. Autorepeats pass through like any press, as
/// [`UiEvent::KeyRepeat`]: the app decides where they are ignored.
pub fn gate_key(gate: &mut ChordGate, ev: &impl PlatformKey) -> Option<UiEvent> {
    let ev = ev.parts();
    let physical = match ev.physical {
        PhysicalKey::Code(c) => Some(c),
        PhysicalKey::Unidentified(_) => None,
    };
    let fact = key_fact(ev.logical, ev.location, ev.text, physical);
    let key = gate.on_key_event(
        fact,
        modifier_key(ev.logical, ev.location),
        ev.state == ElementState::Pressed,
        ev.repeat,
    )?;
    Some(gate.released_event(key))
}

/// Normalize the parts of a winit key event used by the chord gate.
fn key_fact(
    logical: &Key,
    location: KeyLocation,
    text: Option<&str>,
    physical: Option<KeyCode>,
) -> KeyFact {
    KeyFact {
        key: translate(logical, location),
        text: text.filter(|t| !t.is_empty()).map(str::to_string),
        physical: physical.and_then(physical_char),
    }
}

/// winit IME event → the app event, if it carries one. Composition is
/// reported as a preedit (text + cursor byte range); a commit is committed
/// text; losing the IME clears the preedit.
pub fn ime(ev: &Ime) -> Option<UiEvent> {
    match ev {
        Ime::Preedit(text, cursor) => Some(UiEvent::ImePreedit {
            text: text.clone(),
            cursor: *cursor,
        }),
        Ime::Commit(text) => Some(UiEvent::Ime(text.clone())),
        Ime::Disabled => Some(UiEvent::ImePreedit {
            text: String::new(),
            cursor: None,
        }),
        Ime::Enabled => None,
    }
}

/// winit button → app button.
pub fn button(b: MouseButton) -> Option<PointerButton> {
    match b {
        MouseButton::Left => Some(PointerButton::Left),
        MouseButton::Middle => Some(PointerButton::Middle),
        MouseButton::Right => Some(PointerButton::Right),
        _ => None,
    }
}

/// App cursor → winit cursor.
pub fn cursor(c: CursorKind) -> CursorIcon {
    match c {
        CursorKind::Default => CursorIcon::Default,
        CursorKind::Pointer => CursorIcon::Pointer,
        CursorKind::Text => CursorIcon::Text,
        CursorKind::ColResize => CursorIcon::ColResize,
        CursorKind::RowResize => CursorIcon::RowResize,
    }
}

#[cfg(test)]
mod tests;
