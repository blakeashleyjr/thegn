//! Neutral input → PTY bytes.
//!
//! A program on a PTY reads keys, pastes and mouse reports as escape
//! sequences, and which sequences it expects depends on modes it set itself
//! (DECCKM, DECKPAM, bracketed paste, mouse tracking, keyboard opt-ins). The
//! TUI host gets keys from its outer terminal already decoded and re-encodes
//! them (`thegn-host`'s `input::key_bytes_pane`, `input::encode_mouse` and
//! `pane_writer::build_paste_bytes`); a graphical client has no outer terminal
//! at all. This module is that encoder with no toolkit types: [`Key`],
//! [`Mods`], [`MouseEvent`] and [`TermModes`] are plain data, and every
//! function is pure.
//!
//! **Byte-identical to the host** for every case the host handles; the unit
//! tests carry vectors recorded from those host functions. Additions the host
//! has no path for — the numeric keypad (application keypad mode), horizontal
//! wheel, and modifier bits in mouse reports — follow xterm's ctlseqs and are
//! called out where they are defined.

use crate::emulator::{MouseMode, PaneEmulator};
use crate::modes::KittyFlags;

mod kitty;

/// Keyboard modifiers. The bit layout is the CSI-u / kitty one, so the
/// modifier parameter of a CSI sequence is `1 + bits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Mods(u8);

impl Mods {
    pub const NONE: Mods = Mods(0);
    pub const SHIFT: Mods = Mods(1);
    pub const ALT: Mods = Mods(2);
    pub const CTRL: Mods = Mods(4);
    pub const SUPER: Mods = Mods(8);

    /// No modifier held.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Every bit of `other` is held.
    pub const fn contains(self, other: Mods) -> bool {
        self.0 & other.0 == other.0
    }

    /// These modifiers minus `other`.
    #[must_use]
    pub const fn without(self, other: Mods) -> Mods {
        Mods(self.0 & !other.0)
    }

    /// The raw shift=1, alt=2, ctrl=4, super=8 bitmask.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// The CSI-u / xterm modifier parameter: `1 + bitmask`.
    const fn csi_param(self) -> u8 {
        1 + (self.0 & 0x0f)
    }
}

impl std::ops::BitOr for Mods {
    type Output = Mods;
    fn bitor(self, rhs: Mods) -> Mods {
        Mods(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Mods {
    fn bitor_assign(&mut self, rhs: Mods) {
        self.0 |= rhs.0;
    }
}

/// A key, named by what it is rather than by any toolkit's keycode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// A text key: the character it produces, with Shift already applied by
    /// the layout (Shift+a arrives as `Char('A')`).
    Char(char),
    Enter,
    Backspace,
    Tab,
    Escape,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    /// F1–F12. Others encode to nothing, as in the host.
    F(u8),
    /// A key on the numeric keypad (see [`KeypadKey`]).
    Keypad(KeypadKey),
}

/// Numeric-keypad keys, which differ from their main-block twins only in
/// application keypad mode (DECKPAM).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeypadKey {
    /// `0`–`9`; values above 9 encode to nothing.
    Digit(u8),
    Decimal,
    Add,
    Subtract,
    Multiply,
    Divide,
    Equals,
    Enter,
}

impl KeypadKey {
    /// The SS3 final byte xterm sends in application keypad mode.
    fn ss3_final(self) -> Option<u8> {
        Some(match self {
            KeypadKey::Digit(d @ 0..=9) => b'p' + d,
            KeypadKey::Digit(_) => return None,
            KeypadKey::Decimal => b'n',
            KeypadKey::Add => b'k',
            KeypadKey::Subtract => b'm',
            KeypadKey::Multiply => b'j',
            KeypadKey::Divide => b'o',
            KeypadKey::Equals => b'X',
            KeypadKey::Enter => b'M',
        })
    }

    /// The main-block key this keypad key types in numeric mode.
    fn numeric(self) -> Option<Key> {
        Some(match self {
            KeypadKey::Digit(d @ 0..=9) => Key::Char((b'0' + d) as char),
            KeypadKey::Digit(_) => return None,
            KeypadKey::Decimal => Key::Char('.'),
            KeypadKey::Add => Key::Char('+'),
            KeypadKey::Subtract => Key::Char('-'),
            KeypadKey::Multiply => Key::Char('*'),
            KeypadKey::Divide => Key::Char('/'),
            KeypadKey::Equals => Key::Char('='),
            KeypadKey::Enter => Key::Enter,
        })
    }
}

/// A mouse button that can be pressed, released or dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

impl MouseButton {
    const fn code(self) -> u8 {
        match self {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        }
    }
}

/// What happened, mirroring the host's `input::PaneMouse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseKind {
    Press(MouseButton),
    Release(MouseButton),
    /// Motion with this button held.
    Drag(MouseButton),
    /// Motion with no button held (any-event tracking only).
    Move,
    WheelUp,
    WheelDown,
    /// Horizontal wheel (button 6). No host equivalent.
    WheelLeft,
    /// Horizontal wheel (button 7). No host equivalent.
    WheelRight,
}

/// One mouse event at a 0-based, pane-relative cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub col: u16,
    pub row: u16,
    /// Shift, Alt and Ctrl are reported (xterm adds 4, 8 and 16 to the button
    /// code); Super has no bit and is ignored. The host never sets modifiers,
    /// so `Mods::NONE` reproduces its bytes exactly.
    pub mods: Mods,
}

impl MouseEvent {
    /// An unmodified event — the only kind the host forwards.
    pub const fn new(kind: MouseKind, col: u16, row: u16) -> Self {
        MouseEvent {
            kind,
            col,
            row,
            mods: Mods::NONE,
        }
    }
}

/// The modes a PTY program set that change how input is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TermModes {
    /// DECCKM: unmodified arrows/Home/End are SS3 (`ESC O A`).
    pub app_cursor: bool,
    /// DECKPAM: keypad keys are SS3 (`ESC O p`).
    pub app_keypad: bool,
    /// DECSET 2004: pastes are wrapped in `ESC[200~ … ESC[201~`.
    pub bracketed_paste: bool,
    /// Requested mouse tracking (DECSET 9/1000/1002/1003).
    pub mouse: MouseMode,
    /// DECSET 1006: SGR mouse encoding instead of legacy X10 bytes.
    pub sgr_mouse: bool,
    /// The program opted into a keyboard mode that can tell Shift+Enter from
    /// Enter: xterm modifyOtherKeys ≥ 1 or kitty's "disambiguate" flag. The
    /// emulator tracks the kitty flags itself ([`Self::kitty`]); modifyOtherKeys
    /// is only known to the host's per-pane `QueryParser`
    /// (`extended_keys()`), so the caller passes it in. Applies only while
    /// [`Self::kitty`] is empty: once kitty flags are set they decide.
    pub extended_keys: bool,
    /// The kitty keyboard flags the program pushed. Non-empty switches
    /// [`encode_key_event`] to the kitty protocol; empty keeps the legacy
    /// encoding byte-for-byte.
    pub kitty: KittyFlags,
    /// DECSET 1004: send `CSI I` / `CSI O` on focus changes ([`encode_focus`]).
    pub focus_reporting: bool,
    /// DECSET 1007: on the alternate screen, with no mouse mode on, the wheel
    /// is sent as arrow keys. Consumed by the frontend's wheel handling.
    pub alternate_scroll: bool,
}

impl TermModes {
    /// Read every mode the emulator tracks; `extended_keys` (modifyOtherKeys)
    /// comes from the caller (see the field).
    pub fn from_emulator(emu: &dyn PaneEmulator, extended_keys: bool) -> Self {
        let (mouse, sgr_mouse) = emu.mouse_mode();
        TermModes {
            app_cursor: emu.application_cursor(),
            app_keypad: emu.application_keypad(),
            bracketed_paste: emu.bracketed_paste(),
            mouse,
            sgr_mouse,
            extended_keys,
            kitty: emu.kitty_flags(),
            focus_reporting: emu.focus_reporting(),
            alternate_scroll: emu.alternate_scroll(),
        }
    }
}

/// The legacy C0 byte for `Ctrl+<c>`, or `None` when none exists. Mirrors the
/// host's `input::legacy_ctrl_byte`: only letters and ``@ [ \ ] ^ _ ?`` (plus
/// space) have one — naive `- 0x40` arithmetic would turn `Ctrl+1` into XON.
fn legacy_ctrl_byte(c: char) -> Option<u8> {
    match c {
        'a'..='z' | 'A'..='Z' => Some((c.to_ascii_uppercase() as u8) - 0x40),
        ' ' | '@' => Some(0x00),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        '?' => Some(0x7f),
        c if (c as u32) < 0x20 || c == '\x7f' => Some(c as u8),
        _ => None,
    }
}

/// Whether a key event is a press, an auto-repeat or a release. Only the kitty
/// protocol (with its event-types flag) can express the latter two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum KeyEventKind {
    #[default]
    Press,
    Repeat,
    Release,
}

/// One key event with everything the kitty protocol can report. [`encode_key`]
/// is the press-only shorthand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent<'a> {
    pub key: Key,
    pub mods: Mods,
    pub kind: KeyEventKind,
    /// The text the key produced, when the toolkit knows it (reported with the
    /// kitty "associated text" flag). `None` for `Key::Char(c)` without
    /// Ctrl/Alt/Super means `c` itself.
    pub text: Option<&'a str>,
    /// The key's shifted form on the user's layout (kitty "alternate keys").
    pub shifted_key: Option<char>,
    /// The key on the standard US layout (kitty "alternate keys").
    pub base_layout_key: Option<char>,
}

impl<'a> KeyEvent<'a> {
    /// A plain press with no extra layout information.
    pub const fn press(key: Key, mods: Mods) -> Self {
        KeyEvent {
            key,
            mods,
            kind: KeyEventKind::Press,
            text: None,
            shifted_key: None,
            base_layout_key: None,
        }
    }
}

/// Encode one key press for a PTY program in `modes`. `None` when the key has
/// no byte form. With no kitty flags set, byte-identical to the host's
/// `input::key_bytes_pane` (with `app_cursor` / `extended_keys` taken from
/// `modes`) for every key the host maps; keypad keys are the one addition.
pub fn encode_key(key: Key, mods: Mods, modes: &TermModes) -> Option<Vec<u8>> {
    encode_key_event(&KeyEvent::press(key, mods), modes)
}

/// Encode a key event. Legacy encoding when `modes.kitty` is empty (repeats
/// are presses, releases encode to nothing); the kitty keyboard protocol
/// otherwise — see the `kitty` module for exactly which flag changes what.
pub fn encode_key_event(ev: &KeyEvent<'_>, modes: &TermModes) -> Option<Vec<u8>> {
    if !modes.kitty.is_empty() {
        return kitty::encode(ev, modes);
    }
    if ev.kind == KeyEventKind::Release {
        return None;
    }
    legacy_press(ev.key, ev.mods, modes)
}

/// The pre-kitty encoding of a key press (keypad and `extended_keys`
/// included); also what kitty mode falls back to for keys it leaves legacy.
fn legacy_press(key: Key, mods: Mods, modes: &TermModes) -> Option<Vec<u8>> {
    if let Key::Keypad(k) = key {
        if modes.app_keypad && mods.is_empty() {
            return k.ss3_final().map(|f| vec![0x1b, b'O', f]);
        }
        // Numeric mode, or a modified keypad key: type the main-block twin.
        return legacy_press(k.numeric()?, mods, modes);
    }
    if modes.extended_keys && key == Key::Enter && mods == Mods::SHIFT {
        return Some(b"\x1b[13;2u".to_vec());
    }
    encode_key_legacy(key, mods, modes.app_cursor)
}

/// The focus report for DECSET 1004: `CSI I` on gain, `CSI O` on loss;
/// `None` unless the program asked for it.
pub fn encode_focus(gained: bool, modes: &TermModes) -> Option<Vec<u8>> {
    modes.focus_reporting.then(|| {
        if gained {
            b"\x1b[I".to_vec()
        } else {
            b"\x1b[O".to_vec()
        }
    })
}

/// The host's `input::key_bytes_mode`, transcribed onto neutral types.
fn encode_key_legacy(key: Key, mods: Mods, app_cursor: bool) -> Option<Vec<u8>> {
    if app_cursor && mods.is_empty() {
        let ss3 = |c: u8| Some(vec![0x1b, b'O', c]);
        match key {
            Key::Up => return ss3(b'A'),
            Key::Down => return ss3(b'B'),
            Key::Right => return ss3(b'C'),
            Key::Left => return ss3(b'D'),
            Key::Home => return ss3(b'H'),
            Key::End => return ss3(b'F'),
            _ => {}
        }
    }
    let modified_csi =
        |final_byte: u8| format!("\x1b[1;{}{}", mods.csi_param(), final_byte as char).into_bytes();
    let cursor = |final_byte: u8| {
        if mods.is_empty() {
            vec![0x1b, b'[', final_byte]
        } else {
            modified_csi(final_byte)
        }
    };
    let tilde_key = |number: u8| {
        if mods.is_empty() {
            format!("\x1b[{number}~").into_bytes()
        } else {
            format!("\x1b[{number};{}~", mods.csi_param()).into_bytes()
        }
    };
    // ALT is the legacy meta prefix: ESC, then the un-ALTed encoding. Never
    // applied to a CSI-u form, whose modifier parameter already carries ALT.
    let meta = |bytes: Vec<u8>| {
        if mods.contains(Mods::ALT) {
            let mut out = Vec::with_capacity(bytes.len() + 1);
            out.push(0x1b);
            out.extend_from_slice(&bytes);
            out
        } else {
            bytes
        }
    };
    match key {
        Key::Char(c) => {
            if mods.contains(Mods::CTRL) {
                match legacy_ctrl_byte(c) {
                    Some(b) => Some(meta(vec![b])),
                    None => Some(format!("\x1b[{};{}u", c as u32, mods.csi_param()).into_bytes()),
                }
            } else {
                let mut buf = [0u8; 4];
                Some(meta(c.encode_utf8(&mut buf).as_bytes().to_vec()))
            }
        }
        Key::Enter => Some(meta(vec![b'\r'])),
        Key::Backspace => Some(meta(vec![if mods.contains(Mods::CTRL) {
            0x08
        } else {
            0x7f
        }])),
        Key::Tab if mods == Mods::SHIFT => Some(b"\x1b[Z".to_vec()),
        // Ctrl/Alt/Super+Tab have no legacy byte (Tab == Ctrl-I): CSI-u.
        Key::Tab if !mods.without(Mods::SHIFT).is_empty() => {
            Some(format!("\x1b[9;{}u", mods.csi_param()).into_bytes())
        }
        Key::Tab => Some(vec![b'\t']),
        Key::Escape => Some(vec![0x1b]),
        Key::Left => Some(cursor(b'D')),
        Key::Right => Some(cursor(b'C')),
        Key::Up => Some(cursor(b'A')),
        Key::Down => Some(cursor(b'B')),
        Key::Home => Some(cursor(b'H')),
        Key::End => Some(cursor(b'F')),
        Key::Delete => Some(tilde_key(3)),
        Key::Insert => Some(tilde_key(2)),
        Key::PageUp => Some(tilde_key(5)),
        Key::PageDown => Some(tilde_key(6)),
        Key::F(n @ 1..=4) if mods.is_empty() => Some(vec![0x1b, b'O', b'P' + (n - 1)]),
        Key::F(n @ 1..=4) => Some(modified_csi(b'P' + (n - 1))),
        Key::F(n) => match n {
            5 => Some(tilde_key(15)),
            6 => Some(tilde_key(17)),
            7 => Some(tilde_key(18)),
            8 => Some(tilde_key(19)),
            9 => Some(tilde_key(20)),
            10 => Some(tilde_key(21)),
            11 => Some(tilde_key(23)),
            12 => Some(tilde_key(24)),
            _ => None,
        },
        Key::Keypad(_) => None, // handled by `encode_key`
    }
}

/// Bracketed-paste markers.
const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";

/// Whether `c` could terminate, forge or reopen a paste bracket, or otherwise
/// be interpreted by the terminal instead of inserted as text: C0 controls
/// other than tab, newline and carriage return; DEL; and the C1 range
/// (U+0080..=U+009F, whose U+009B is an 8-bit CSI in a UTF-8 terminal).
const fn is_paste_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// Make pasted `text` safe to send to a PTY program.
///
/// **Bracketed** (`bracketed == true`, the program set DECSET 2004): every
/// control that could end or forge the bracket is removed — ESC and every
/// other C0 control except `\t`, `\n`, `\r`, DEL, and the C1 controls. With
/// no ESC left, no `ESC[201~` can exist, *including one assembled from
/// fragments*: stripping markers with a single `replace` is unsound, since
/// `"\x1b[20\x1b[201~1~"` collapses into a fresh `ESC[201~`. Complete markers
/// are removed first (repeating until none remain) so a stray marker leaves
/// nothing behind, then the remaining controls go. Line endings are NOT
/// normalised (CR, LF and CRLF pass through exactly as the host's
/// `pane_writer::build_paste_bytes` always did).
///
/// **Not bracketed**: returned unchanged — the host's long-standing
/// behaviour. This is a real risk the caller should know: without brackets
/// the program cannot tell a paste from typing, so every pasted byte
/// (control characters and newlines included) is a keystroke, and a hostile
/// clipboard can run commands. Only the program turning brackets on makes a
/// paste safe, which is why the sanitising is tied to that mode.
pub fn sanitize_paste(text: &str, bracketed: bool) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if !bracketed || !text.chars().any(is_paste_control) {
        return Cow::Borrowed(text);
    }
    // Strip markers as input arrives: removing one can splice its neighbours
    // into a new marker (`ESC[201` + `ESC[200~` + `~` collapses to `ESC[201~`),
    // which is caught at the buffer's end. Each character is pushed once and
    // removed at most once, so a deeply nested payload stays linear.
    let mut s = String::with_capacity(text.len());
    for ch in text.chars() {
        s.push(ch);
        while let Some(marker) = [PASTE_END, PASTE_START]
            .into_iter()
            .find(|marker| s.ends_with(marker))
        {
            s.truncate(s.len() - marker.len());
        }
    }
    Cow::Owned(s.chars().filter(|&c| !is_paste_control(c)).collect())
}

/// Encode a paste as ONE buffer, so it is written or dropped as a unit. With
/// bracketed paste on, the payload goes through [`sanitize_paste`] first: a
/// clipboard that carries `ESC[201~` — or fragments that reassemble into it —
/// must not close the bracket early and have the rest run as typed input.
pub fn encode_paste(text: &str, modes: &TermModes) -> Vec<u8> {
    if !modes.bracketed_paste {
        return text.as_bytes().to_vec();
    }
    let payload = sanitize_paste(text, true);
    let mut out = Vec::with_capacity(payload.len() + 12);
    out.extend_from_slice(PASTE_START.as_bytes());
    out.extend_from_slice(payload.as_bytes());
    out.extend_from_slice(PASTE_END.as_bytes());
    out
}

/// Encode a mouse event for the program, honouring the tracking level and
/// encoding it requested; `None` when that level does not report this event.
/// Byte-identical to the host's `input::encode_mouse` for unmodified events.
///
/// Levels: X10 (`Press`) reports presses and wheel; normal (`PressRelease`)
/// adds releases; button-event (`ButtonMotion`) adds drags; any-event
/// (`AnyMotion`) adds bare motion. SGR (1006) reports `CSI < b;x;y M/m`;
/// otherwise legacy `CSI M` + three bytes offset by 32, coordinates clamped
/// at 255 and a release reported as button 3.
pub fn encode_mouse(ev: MouseEvent, modes: &TermModes) -> Option<Vec<u8>> {
    let mode = modes.mouse;
    let wanted = match (ev.kind, mode) {
        (_, MouseMode::None) => false,
        (
            MouseKind::Press(_)
            | MouseKind::WheelUp
            | MouseKind::WheelDown
            | MouseKind::WheelLeft
            | MouseKind::WheelRight,
            _,
        ) => true,
        (MouseKind::Release(_), m) => m != MouseMode::Press,
        (MouseKind::Drag(_), MouseMode::ButtonMotion | MouseMode::AnyMotion) => true,
        (MouseKind::Move, MouseMode::AnyMotion) => true,
        _ => false,
    };
    if !wanted {
        return None;
    }
    let (code, release) = match ev.kind {
        MouseKind::Press(b) => (b.code(), false),
        MouseKind::Release(b) => (b.code(), true),
        MouseKind::Drag(b) => (b.code() + 32, false),
        MouseKind::Move => (35, false),
        MouseKind::WheelUp => (64, false),
        MouseKind::WheelDown => (65, false),
        MouseKind::WheelLeft => (66, false),
        MouseKind::WheelRight => (67, false),
    };
    // X10 compatibility mode carries no modifiers (xterm ctlseqs).
    let mod_bits = if mode == MouseMode::Press {
        0
    } else {
        let mut bits = 0u8;
        if ev.mods.contains(Mods::SHIFT) {
            bits |= 4;
        }
        if ev.mods.contains(Mods::ALT) {
            bits |= 8;
        }
        if ev.mods.contains(Mods::CTRL) {
            bits |= 16;
        }
        bits
    };
    let (x, y) = (ev.col as u32 + 1, ev.row as u32 + 1);
    if modes.sgr_mouse {
        let fin = if release { 'm' } else { 'M' };
        Some(format!("\x1b[<{};{x};{y}{fin}", code + mod_bits).into_bytes())
    } else {
        let code = if release { 3 } else { code };
        let clamp = |v: u32| (32 + v).min(255) as u8;
        Some(vec![
            0x1b,
            b'[',
            b'M',
            32 + code + mod_bits,
            clamp(x),
            clamp(y),
        ])
    }
}

#[cfg(test)]
mod tests;
