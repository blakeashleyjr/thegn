//! The keymap as data.
//!
//! A [`Binding`] is a trigger (one chord or a sequence, optionally starting
//! with the leader) in some contexts, running one [`UiAction`]. The default
//! table ([`defaults`]) and a user's `[keybinds]`-style overrides
//! ([`Keymap::apply_overrides`]) merge into one [`Keymap`]; resolution is a
//! pure function over a small [`SeqState`] that exists only while a sequence
//! is pending.
//!
//! # Policy: who gets the key
//!
//! The focused thing decides ([`Ctx`]):
//!
//! - **Interactive pane** — the program owns the keyboard. Only *reserved*
//!   bindings (`yields == false`: the Ctrl+Shift family, the leader and its
//!   sequences, Cmd chords, Ctrl+Tab / Ctrl+PageUp/Down, Shift+PageUp/Down,
//!   Shift+Insert) reach the app. Everything a terminal program uses —
//!   Alt+letter/digit/arrows, F-keys, Ctrl+Space/Ctrl+hjkl — *yields* to it,
//!   unless the user turned on [`Keymap::app_first`]. Cmd (Super) is never
//!   sent to a program, so it never yields.
//! - **Chrome** (sidebar), **observer pane** (or an empty center), **palette**
//!   — no program is typing, so every binding for that context applies.
//! - **Key lock** (the TUI's `toggle-key-lock`): while on in an interactive
//!   pane only the lock chord itself is live and every other key goes to the
//!   program.
//!
//! The leader is the escape hatch that keeps every action reachable from an
//! interactive pane on a browser that swallows Ctrl+Shift chords.

use std::time::Duration;

use thegn_gfx::pacing::Instant;
use thegn_term::input::{Key, Mods};
use thegn_ui_core::center::Move;

use super::chord::{Chord, Step, parse, steps_label};
use super::{PaletteKey, PanelKey, SidebarKey, UiAction};

/// A pending sequence is abandoned this long after its last key. The timer
/// exists only while a sequence is pending.
pub const SEQUENCE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Where a key press lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ctx {
    /// Sidebar focus.
    Chrome,
    /// The right panel has focus.
    Panel,
    /// An interactive pane has focus: the program is typing.
    PaneInteractive,
    /// An observer pane (or an empty center) has focus.
    PaneObserver,
    /// The command palette is open.
    Palette,
    /// A text field other than the palette has focus (reserved: settings,
    /// search, prompts).
    TextInput,
}

impl Ctx {
    /// A heading for help output.
    pub fn title(self) -> &'static str {
        match self {
            Self::Chrome => "Sidebar",
            Self::Panel => "Panel",
            Self::PaneInteractive => "Interactive pane",
            Self::PaneObserver => "Observer pane",
            Self::Palette => "Command palette",
            Self::TextInput => "Text input",
        }
    }
}

/// A set of [`Ctx`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ctxs(u8);

impl Ctxs {
    /// Sidebar focus.
    pub const CHROME: Ctxs = Ctxs(1);
    /// An interactive pane.
    pub const PANE_INTERACTIVE: Ctxs = Ctxs(2);
    /// An observer pane or empty center.
    pub const PANE_OBSERVER: Ctxs = Ctxs(4);
    /// The palette.
    pub const PALETTE: Ctxs = Ctxs(8);
    /// Other text fields.
    pub const TEXT_INPUT: Ctxs = Ctxs(16);
    /// The right panel.
    pub const PANEL: Ctxs = Ctxs(32);
    /// Everywhere keys are not text-editing: sidebar, panel and both pane kinds.
    pub const GLOBAL: Ctxs = Ctxs(1 | 2 | 4 | 32);
    /// Where no program is typing: sidebar, panel and observer panes.
    pub const UI: Ctxs = Ctxs(1 | 4 | 32);
    /// The two pane contexts where editor modes own bare keyboard keys.
    pub const PANES: Ctxs = Ctxs(2 | 4);

    /// Whether `c` is in the set.
    pub const fn has(self, c: Ctx) -> bool {
        self.0 & Self::of(c).0 != 0
    }

    /// The singleton set.
    pub const fn of(c: Ctx) -> Ctxs {
        match c {
            Ctx::Chrome => Self::CHROME,
            Ctx::Panel => Self::PANEL,
            Ctx::PaneInteractive => Self::PANE_INTERACTIVE,
            Ctx::PaneObserver => Self::PANE_OBSERVER,
            Ctx::Palette => Self::PALETTE,
            Ctx::TextInput => Self::TEXT_INPUT,
        }
    }

    /// Whether the sets share a context.
    pub const fn overlaps(self, o: Ctxs) -> bool {
        self.0 & o.0 != 0
    }

    /// Every context in the set.
    pub fn list(self) -> Vec<Ctx> {
        [
            Ctx::Chrome,
            Ctx::Panel,
            Ctx::PaneInteractive,
            Ctx::PaneObserver,
            Ctx::Palette,
            Ctx::TextInput,
        ]
        .into_iter()
        .filter(|c| self.has(*c))
        .collect()
    }
}

/// Where a binding came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The built-in table.
    Default,
    /// A user override.
    User,
}

/// One key binding.
#[derive(Clone, Debug, PartialEq)]
pub struct Binding {
    /// The trigger: one chord, or a sequence (a leading [`Step::Leader`]
    /// stands for the keymap's leader chord).
    pub seq: Vec<Step>,
    /// Contexts it applies in.
    pub when: Ctxs,
    /// Input mode this binding belongs to; `None` means every mode.
    pub mode: Option<super::InputMode>,
    /// In an interactive pane, a terminal program that wants this chord keeps
    /// it (unless [`Keymap::app_first`]). Reserved bindings set this `false`.
    pub yields: bool,
    /// The action.
    pub action: UiAction,
    /// Default or user.
    pub source: Source,
}

impl Binding {
    /// The trigger as text, e.g. `Ctrl+Shift+P` or `Ctrl+Shift+Space P`.
    pub fn label(&self, leader: &Chord) -> String {
        steps_label(&self.seq, &leader.label())
    }

    /// Whether this is a one-chord binding.
    pub fn is_single(&self) -> bool {
        self.seq.len() == 1
    }
}

/// How a key press resolved.
#[derive(Clone, Debug, PartialEq)]
pub enum Feed {
    /// A binding completed.
    Action(UiAction),
    /// The key started or continued a sequence; more keys are expected.
    Pending,
    /// The key broke a pending sequence: consumed, nothing runs.
    Aborted,
    /// Not bound here: the context's default handling (typing) decides.
    Pass,
}

/// A lookup result.
enum Found<'a> {
    /// A binding completed.
    Done(&'a UiAction),
    /// A longer binding starts with the typed chords.
    Prefix,
}

/// The state of a sequence in progress. Empty (and timer-free) when idle.
#[derive(Clone, Debug, Default)]
pub struct SeqState {
    pending: Vec<Chord>,
    since: Option<Instant>,
}

impl SeqState {
    /// Whether a sequence is waiting for its next key.
    pub fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The chords typed so far.
    pub fn typed(&self) -> &[Chord] {
        &self.pending
    }

    /// When the pending sequence gives up; `None` when idle (no timer).
    pub fn deadline(&self) -> Option<Instant> {
        self.since.map(|t| t + SEQUENCE_TIMEOUT)
    }

    /// Abandon the sequence if its deadline passed; whether it did.
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.deadline().is_some_and(|d| d <= now) {
            self.clear();
            return true;
        }
        false
    }

    /// Abandon any pending sequence.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.since = None;
    }
}

/// What a lookup needs to know about the moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Query {
    /// Where the key lands.
    pub ctx: Ctx,
    /// The key lock is on (only honoured in an interactive pane).
    pub locked: bool,
}

/// Two bindings that disagree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// The same trigger runs different actions in a shared context.
    Ambiguous,
    /// The same trigger runs the same action twice.
    Redundant,
    /// A complete binding is also the start of a longer one, so the longer
    /// one can never be reached.
    PrefixShadow,
}

/// A reported [`ConflictKind`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    /// Which kind.
    pub kind: ConflictKind,
    /// The first trigger, as text.
    pub first: String,
    /// The second trigger, as text.
    pub second: String,
    /// The contexts where both are live.
    pub contexts: Vec<Ctx>,
}

/// Why an override line was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverrideError {
    /// No GUI action has this id (see `UiAction::from_id`).
    UnknownAction(String),
    /// The chord spelling did not parse.
    BadChord {
        /// The action id.
        id: String,
        /// Why.
        reason: String,
    },
}

/// What applying overrides did besides succeed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverrideReport {
    /// Lines refused.
    pub errors: Vec<OverrideError>,
    /// Default bindings an override displaced because it claimed their
    /// trigger: `(trigger, the action that lost it)`.
    pub displaced: Vec<(String, UiAction)>,
}

/// The merged keymap.
#[derive(Clone, Debug, PartialEq)]
pub struct Keymap {
    /// The leader chord (first step of the sequences that start with it).
    pub leader: Chord,
    /// Skip every `yields` exemption: app chords win in interactive panes.
    pub app_first: bool,
    bindings: Vec<Binding>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::new()
    }
}

fn cs() -> Mods {
    Mods::CTRL | Mods::SHIFT
}

/// The built-in leader: Ctrl+Shift+Space. No terminal sends it, and browsers
/// pass it to the page.
pub fn default_leader() -> Chord {
    Chord::ch(cs(), ' ')
}

/// The default table.
pub fn defaults() -> Vec<Binding> {
    let mut v: Vec<Binding> = Vec::new();
    let mut add = |seq: Vec<Step>, when: Ctxs, yields: bool, action: UiAction| {
        v.push(Binding {
            seq,
            when,
            mode: None,
            yields,
            action,
            source: Source::Default,
        })
    };
    let one = |c: Chord| vec![Step::Chord(c)];
    let lead = |c: Chord| vec![Step::Leader, Step::Chord(c)];
    let (g, none, alt, ctrl, shift) =
        (Ctxs::GLOBAL, Mods::NONE, Mods::ALT, Mods::CTRL, Mods::SHIFT);
    let named = Chord::named;
    let ch = Chord::ch;

    // Match the TUI's global mode selectors. Vim insert is normally reached
    // with `i` in Vim normal mode; its action remains available by id too.
    add(
        one(ch(ctrl | alt, 'n')),
        g,
        false,
        UiAction::SetInputMode(super::InputMode::Normal),
    );
    add(
        one(ch(ctrl | alt, 'v')),
        g,
        false,
        UiAction::SetInputMode(super::InputMode::VimNormal),
    );
    add(
        one(ch(ctrl | alt, 'e')),
        g,
        false,
        UiAction::SetInputMode(super::InputMode::Emacs),
    );

    // Mode-local defaults use the same resolver as configurable bindings.
    let mut mode_bindings = Vec::new();
    macro_rules! mode_add {
        ($mode:expr, $seq:expr, $action:expr $(,)?) => {
            mode_bindings.push(Binding {
                seq: $seq,
                when: Ctxs::PANES,
                mode: Some($mode),
                yields: false,
                action: $action,
                source: Source::Default,
            })
        };
    }
    let (vim, vim_insert, emacs) = (
        super::InputMode::VimNormal,
        super::InputMode::VimInsert,
        super::InputMode::Emacs,
    );
    for (key, action) in [
        ('h', UiAction::FocusPane(Move::Left)),
        ('j', UiAction::FocusPane(Move::Down)),
        ('k', UiAction::FocusPane(Move::Up)),
        ('l', UiAction::FocusPane(Move::Right)),
        ('H', UiAction::PrevTab),
        ('L', UiAction::NextTab),
        ('G', UiAction::ScrollDown),
        ('i', UiAction::SetInputMode(super::InputMode::VimInsert)),
    ] {
        let mods = if key.is_ascii_uppercase() {
            shift
        } else {
            none
        };
        mode_add!(vim, one(ch(mods, key.to_ascii_lowercase())), action);
    }
    mode_add!(vim, one(ch(ctrl, 'u')), UiAction::ScrollUp);
    mode_add!(vim, one(ch(ctrl, 'd')), UiAction::ScrollDown);
    mode_add!(
        vim,
        vec![Step::Chord(ch(none, 'g')), Step::Chord(ch(none, 'g'))],
        UiAction::ScrollUp,
    );
    mode_add!(
        vim,
        one(named(none, Key::Escape)),
        UiAction::SetInputMode(super::InputMode::Normal),
    );
    for (key, action) in [
        ('p', UiAction::TogglePanel),
        ('s', UiAction::ToggleSidebar),
        ('f', UiAction::ToggleFilesDrawer),
        ('w', UiAction::NewWorktree),
        ('W', UiAction::NewProject),
        ('T', UiAction::NewTerminal),
        ('t', UiAction::NewSession),
        ('x', UiAction::ClosePane),
        ('X', UiAction::CloseWorktree),
        ('q', UiAction::Quit),
    ] {
        let mods = if key.is_ascii_uppercase() {
            shift
        } else {
            none
        };
        mode_add!(
            vim,
            vec![
                Step::Chord(ch(none, ' ')),
                Step::Chord(ch(mods, key.to_ascii_lowercase())),
            ],
            action,
        );
    }
    mode_add!(
        vim,
        vec![Step::Chord(ch(none, ' ')), Step::Chord(ch(none, ' '))],
        UiAction::OpenPalette,
    );
    mode_add!(
        vim_insert,
        one(named(none, Key::Escape)),
        UiAction::SetInputMode(vim),
    );
    mode_add!(emacs, one(ch(alt, 'x')), UiAction::OpenPalette);
    for (key, action) in [
        ('c', UiAction::Quit),
        ('k', UiAction::CloseWorktree),
        ('b', UiAction::NextTab),
        ('2', UiAction::SplitDown),
        ('3', UiAction::SplitRight),
        ('o', UiAction::FocusPane(Move::Right)),
    ] {
        let mods = if key == 'c' { ctrl } else { none };
        mode_add!(
            emacs,
            vec![Step::Chord(ch(ctrl, 'x')), Step::Chord(ch(mods, key))],
            action,
        );
    }

    // ---- reserved: terminals never send these ---------------------------
    for (key, action) in [
        ('p', UiAction::OpenPalette),
        ('n', UiAction::NewSession),
        ('t', UiAction::NewSession),
        ('e', UiAction::SplitRight),
        ('o', UiAction::SplitDown),
        ('w', UiAction::ClosePane),
        ('b', UiAction::ToggleSidebar),
        ('g', UiAction::TogglePanel),
        ('f', UiAction::FocusSidebar),
        ('i', UiAction::ToggleInteractive),
        ('l', UiAction::Redraw),
        ('r', UiAction::Refresh),
        ('q', UiAction::Quit),
        ('v', UiAction::Paste),
        ('k', UiAction::ToggleKeyLock),
    ] {
        add(one(ch(cs(), key)), g, false, action);
    }
    add(one(ch(cs(), '+')), g, false, UiAction::ZoomIn);
    add(one(ch(cs(), '=')), g, false, UiAction::ZoomIn);
    add(one(ch(cs(), '_')), g, false, UiAction::ZoomOut);
    add(one(ch(cs(), '-')), g, false, UiAction::ZoomOut);
    add(one(ch(cs(), ')')), g, false, UiAction::ZoomReset);
    add(one(ch(cs(), '0')), g, false, UiAction::ZoomReset);
    add(one(named(ctrl, Key::PageDown)), g, false, UiAction::NextTab);
    add(one(named(ctrl, Key::PageUp)), g, false, UiAction::PrevTab);
    add(one(named(ctrl, Key::Tab)), g, false, UiAction::NextTab);
    add(one(named(cs(), Key::Tab)), g, false, UiAction::PrevTab);
    add(one(named(shift, Key::Insert)), g, false, UiAction::Paste);
    // Copy never reaches the program: Ctrl+Shift+C is the shell's in every
    // context a pane can have (a terminal would otherwise see Ctrl+C).
    add(one(ch(cs(), 'c')), g, false, UiAction::CopySelection);
    add(one(ch(Mods::SUPER, 'c')), g, false, UiAction::CopySelection);
    // The whole pane has its own chord, the TUI's Ctrl+Alt+C, selection or not.
    add(one(ch(ctrl | alt, 'c')), g, false, UiAction::CopyPane);
    add(one(ch(cs(), 's')), g, false, UiAction::SearchPane);
    add(one(ch(ctrl | alt, '/')), g, false, UiAction::SearchPane);
    // File search is the GUI's own (the TUI's `search-global`, Ctrl+/, searches
    // every pane's scrollback, which this client does not have), so it does not
    // take the TUI's chord: Ctrl+/ stays the terminal's (readline undo).
    add(one(ch(ctrl | alt, 'f')), g, false, UiAction::SearchFiles);
    add(one(ch(ctrl | alt, 'l')), g, false, UiAction::LaunchMenu);
    add(one(ch(ctrl | alt, 'r')), g, false, UiAction::ToggleRecorder);
    add(
        one(ch(ctrl | alt | shift, 't')),
        g,
        false,
        UiAction::ThemeBuilderOpen,
    );
    add(one(ch(Mods::SUPER, 'f')), g, false, UiAction::SearchPane);
    // Shift+Home/End are the program's (selection in readline and editors).
    add(one(named(cs(), Key::Home)), g, false, UiAction::ScrollTop);
    add(one(named(cs(), Key::End)), g, false, UiAction::ScrollBottom);
    add(one(named(shift, Key::PageUp)), g, false, UiAction::ScrollUp);
    add(
        one(named(shift, Key::PageDown)),
        g,
        false,
        UiAction::ScrollDown,
    );
    // Cmd is never sent to a program; folded Cmd chords are reserved too (see
    // `Keymap::feed`). A literal Cmd+V pastes.
    add(one(ch(Mods::SUPER, 'v')), g, false, UiAction::Paste);
    add(one(ch(alt | shift, 'r')), g, false, UiAction::MarkAllRead);
    // The TUI's Ctrl+Alt+Y and Alt+. are free in the entire GUI default table.
    add(one(ch(ctrl | alt, 'y')), g, false, UiAction::SyncPanes);
    add(one(ch(alt, '.')), g, false, UiAction::FocusPanel);
    add(one(ch(alt, 'd')), g, true, UiAction::OpenCalendar);
    // The TUI's chords for the pane search (Ctrl+/), the replay (Alt+R) and
    // the drawer's yazi toggle (Alt+Y). A program may want each of them
    // (readline's undo, a shell's Meta-R, Meta-Y), so they yield in an
    // interactive pane; the leader forms below are the way in from one. The
    // TUI's Ctrl+Alt+F for `files-drawer` is the GUI's file search, so the
    // drawer's toggle is on the leader (Shift+O) here, and `yazi` shares it.
    add(one(ch(ctrl, '/')), g, true, UiAction::SearchGlobal);
    add(one(ch(alt, 'r')), g, true, UiAction::EnterReplay);
    add(one(ch(alt, 'y')), g, true, UiAction::OpenYazi);

    // ---- yielding: a terminal program may want these --------------------
    add(one(ch(ctrl, 'k')), g, true, UiAction::FocusPane(Move::Up));
    add(one(ch(ctrl, ' ')), g, true, UiAction::OpenPalette);
    add(one(named(none, Key::F(1))), g, true, UiAction::OpenHelp);
    add(one(ch(alt, 'f')), g, true, UiAction::SwitchFont);
    for (key, m) in [
        (Key::Left, Move::Left),
        (Key::Right, Move::Right),
        (Key::Up, Move::Up),
        (Key::Down, Move::Down),
    ] {
        add(one(named(alt, key)), g, true, UiAction::NavPane(m));
    }
    add(one(ch(ctrl, '=')), g, true, UiAction::ZoomIn);
    add(one(ch(ctrl, '+')), g, true, UiAction::ZoomIn);
    add(one(ch(ctrl, '-')), g, true, UiAction::ZoomOut);
    add(one(ch(ctrl, '0')), g, true, UiAction::ZoomReset);
    for (key, action) in [
        ('p', UiAction::OpenPalette),
        ('\\', UiAction::SplitRight),
        ('-', UiAction::SplitDown),
        ('w', UiAction::NewWorktree),
        ('b', UiAction::ToggleSidebar),
        ('g', UiAction::TogglePanel),
        ('x', UiAction::Close),
        ('n', UiAction::SplitDown),
        ('t', UiAction::NewSession),
        ('o', UiAction::SwitchProject),
        ('s', UiAction::FocusSidebar),
        ('u', UiAction::OpenUsage),
        ('a', UiAction::AttentionNext),
        ('e', UiAction::OpenEditor),
        ('/', UiAction::ShowDiff),
        ('`', UiAction::ToggleRegion),
    ] {
        add(one(ch(alt, key)), g, true, action);
    }
    for (key, action) in [
        ('w', UiAction::NewProject),
        ('x', UiAction::CloseWorktree),
        ('t', UiAction::NewTerminal),
        ('n', UiAction::SplitRight),
        ('h', UiAction::SwapPane(Move::Left)),
        ('j', UiAction::SwapPane(Move::Down)),
        ('k', UiAction::SwapPane(Move::Up)),
        ('l', UiAction::SwapPane(Move::Right)),
    ] {
        add(one(ch(alt | shift, key)), g, true, action);
    }
    for n in 1..=9u8 {
        add(
            one(ch(alt, char::from(b'0' + n))),
            g,
            true,
            UiAction::SummonWorktree(n),
        );
        add(
            one(ch(ctrl, char::from(b'0' + n))),
            g,
            true,
            UiAction::SummonProject(n),
        );
        add(
            one(ch(ctrl | alt, char::from(b'0' + n))),
            g,
            false,
            UiAction::SummonPin(n),
        );
    }
    for (key, m) in [
        (Key::Left, Move::Left),
        (Key::Right, Move::Right),
        (Key::Up, Move::Up),
        (Key::Down, Move::Down),
    ] {
        add(one(named(ctrl, key)), g, true, UiAction::FocusPane(m));
        add(
            one(named(ctrl | shift, key)),
            g,
            false,
            UiAction::ResizePane(m),
        );
    }
    for (key, action) in [
        ('h', UiAction::FocusPane(Move::Left)),
        ('j', UiAction::FocusPane(Move::Down)),
        ('l', UiAction::FocusPane(Move::Right)),
    ] {
        add(one(ch(ctrl, key)), g, true, action);
    }
    add(one(ch(ctrl, 'q')), g, true, UiAction::Quit);
    for (key, action) in [
        ('z', UiAction::Zoom),
        ('t', UiAction::CycleTheme),
        ('s', UiAction::ToggleSidebar),
        ('p', UiAction::TogglePanel),
        (',', UiAction::SidebarNarrower),
        ('.', UiAction::SidebarWider),
        ('o', UiAction::ToggleCorner),
        ('i', UiAction::OpenInbox),
        ('M', UiAction::OpenMonitor),
        (']', UiAction::GrowStrip),
        ('[', UiAction::ShrinkStrip),
        ('P', UiAction::PinFocused),
        ('U', UiAction::Unpin),
        ('b', UiAction::ToggleStrip),
    ] {
        let mods = if key.is_ascii_uppercase() {
            ctrl | alt | shift
        } else {
            ctrl | alt
        };
        add(one(ch(mods, key)), g, false, action);
    }
    add(
        one(ch(ctrl | shift, 'h')),
        g,
        false,
        UiAction::SearchReplaceOpen,
    );
    add(
        one(ch(ctrl | alt | shift, 'c')),
        g,
        false,
        UiAction::CopySelection,
    );
    for (key, action) in [
        (Key::Down, UiAction::NextProject),
        (Key::Up, UiAction::PrevProject),
    ] {
        add(one(named(alt | shift, key)), g, true, action);
    }
    for (seq, action) in [
        (vec![ch(alt, 'm'), ch(none, 'n')], UiAction::MediaNext),
        (vec![ch(alt, 'm'), ch(none, 'p')], UiAction::MediaPrevious),
        (
            vec![ch(alt, 'm'), ch(none, 's')],
            UiAction::MediaShuffleToggle,
        ),
        (vec![ch(alt, 'm'), ch(none, 'r')], UiAction::MediaLoopCycle),
        (vec![ch(alt, 'm'), ch(none, 'k')], UiAction::MediaVolumeUp),
        (vec![ch(alt, 'm'), ch(none, 'j')], UiAction::MediaVolumeDown),
        (
            vec![ch(alt, 'm'), ch(none, '.')],
            UiAction::MediaSeekForward,
        ),
        (vec![ch(alt, 'm'), ch(none, ',')], UiAction::MediaSeekBack),
        (
            vec![ch(alt, 'm'), ch(none, ']')],
            UiAction::MediaChapterNext,
        ),
        (
            vec![ch(alt, 'm'), ch(none, '[')],
            UiAction::MediaChapterPrev,
        ),
        (vec![ch(alt, 'm'), ch(none, 'v')], UiAction::MediaFullscreen),
        (
            vec![ch(alt, 'm'), ch(none, 'l')],
            UiAction::MediaSelectPlaylist,
        ),
        (
            vec![ch(alt, 'm'), ch(none, 'o')],
            UiAction::MediaSelectPlayer,
        ),
        (
            vec![ch(alt, 'm'), named(none, Key::Enter)],
            UiAction::MediaOpenPanel,
        ),
        (vec![ch(alt, 'm'), ch(none, 'm')], UiAction::MediaPlayPause),
    ] {
        add(seq.into_iter().map(Step::Chord).collect(), g, true, action);
    }

    // ---- the leader: every action, from any pane, in any browser --------
    for (key, action) in [
        ('p', UiAction::OpenPalette),
        ('n', UiAction::NewSession),
        ('e', UiAction::SplitRight),
        ('\\', UiAction::SplitRight),
        ('o', UiAction::SplitDown),
        ('-', UiAction::SplitDown),
        ('w', UiAction::ClosePane),
        ('x', UiAction::CloseActiveTab),
        ('b', UiAction::ToggleSidebar),
        ('g', UiAction::TogglePanel),
        ('f', UiAction::FocusSidebar),
        ('i', UiAction::ToggleInteractive),
        ('u', UiAction::CycleLatency),
        ('r', UiAction::Refresh),
        ('q', UiAction::Quit),
        ('v', UiAction::Paste),
        ('c', UiAction::CopySelection),
        ('/', UiAction::SearchPane),
        ('z', UiAction::ToggleKeyLock),
        ('t', UiAction::CycleTheme),
        ('[', UiAction::PrevTab),
        (']', UiAction::NextTab),
        ('=', UiAction::ZoomIn),
        ('0', UiAction::ZoomReset),
        ('h', UiAction::FocusPane(Move::Left)),
        ('j', UiAction::FocusPane(Move::Down)),
        ('k', UiAction::FocusPane(Move::Up)),
        ('l', UiAction::FocusPane(Move::Right)),
    ] {
        add(lead(ch(none, key)), g, false, action);
    }
    // Session actions: pane geometry, worktrees, attention.
    for (key, action) in [
        ('m', UiAction::Zoom),
        ('d', UiAction::NewPane),
        ('a', UiAction::AttentionNext),
        ('.', UiAction::NextWorktree),
        (',', UiAction::PrevWorktree),
        (';', UiAction::NewTerminal),
        ('s', UiAction::ToggleRegion),
    ] {
        add(lead(ch(none, key)), g, false, action);
    }
    add(lead(ch(shift, '}')), g, false, UiAction::NextProject);
    add(lead(ch(shift, '{')), g, false, UiAction::PrevProject);
    for (key, m) in [
        (Key::Left, Move::Left),
        (Key::Right, Move::Right),
        (Key::Up, Move::Up),
        (Key::Down, Move::Down),
    ] {
        add(lead(named(shift, key)), g, false, UiAction::ResizePane(m));
        add(lead(named(ctrl, key)), g, false, UiAction::SwapPane(m));
    }
    // Tab and pane rearranging, on the TUI's own chords: Shift+Alt+←/→ moves
    // the tab (a program may want these, so they yield in an interactive pane),
    // Ctrl+Alt+Shift+←/→ moves the pane to the neighbouring tab and
    // Ctrl+Alt+Shift+B breaks it out into a tab of its own. Not every desktop
    // lets them through: GNOME (Mutter) takes Ctrl+Alt+Shift+←/→ to move the
    // window to another workspace, so the leader forms below (`!`, Alt+←/→,
    // Ctrl+Alt+←/→) are the way in from an interactive pane, as for every
    // other action.
    add(
        one(named(alt | shift, Key::Left)),
        g,
        true,
        UiAction::MoveTabLeft,
    );
    add(
        one(named(alt | shift, Key::Right)),
        g,
        true,
        UiAction::MoveTabRight,
    );
    add(
        one(named(ctrl | alt | shift, Key::Left)),
        g,
        false,
        UiAction::MovePaneToPrevTab,
    );
    add(
        one(named(ctrl | alt | shift, Key::Right)),
        g,
        false,
        UiAction::MovePaneToNextTab,
    );
    add(
        one(ch(ctrl | alt | shift, 'b')),
        g,
        false,
        UiAction::BreakPaneToTab,
    );
    add(lead(named(alt, Key::Left)), g, false, UiAction::MoveTabLeft);
    add(
        lead(named(alt, Key::Right)),
        g,
        false,
        UiAction::MoveTabRight,
    );
    add(
        lead(named(ctrl | alt, Key::Left)),
        g,
        false,
        UiAction::MovePaneToPrevTab,
    );
    add(
        lead(named(ctrl | alt, Key::Right)),
        g,
        false,
        UiAction::MovePaneToNextTab,
    );
    add(lead(ch(shift, '!')), g, false, UiAction::BreakPaneToTab);
    add(lead(ch(shift, '+')), g, false, UiAction::ZoomIn);
    add(lead(ch(shift, '_')), g, false, UiAction::ZoomOut);
    add(lead(ch(shift, '<')), g, false, UiAction::SidebarNarrower);
    add(lead(ch(shift, '>')), g, false, UiAction::SidebarWider);
    for (key, m) in [
        (Key::Left, Move::Left),
        (Key::Right, Move::Right),
        (Key::Up, Move::Up),
        (Key::Down, Move::Down),
    ] {
        add(lead(named(none, key)), g, false, UiAction::FocusPane(m));
    }
    for n in 0..9usize {
        add(
            lead(ch(none, char::from(b'1' + n as u8))),
            g,
            false,
            UiAction::SwitchTab(n),
        );
    }

    // ---- chrome surfaces: help, settings, key bindings, notifications ----
    // Help is F1, `?` in the sidebar, and the leader's `?`. Ctrl+, is the settings chord of
    // every editor (it yields to a program that wants it; Cmd+, never does).
    add(lead(ch(shift, '?')), g, false, UiAction::OpenHelp);
    add(one(ch(shift, '?')), Ctxs::CHROME, false, UiAction::OpenHelp);
    add(one(ch(ctrl, ',')), g, true, UiAction::OpenSettings);
    add(one(ch(Mods::SUPER, ',')), g, false, UiAction::OpenSettings);
    add(lead(ch(shift, 's')), g, false, UiAction::OpenSettings);
    add(lead(ch(shift, 'k')), g, false, UiAction::OpenKeymap);
    add(lead(ch(shift, 'n')), g, false, UiAction::OpenInbox);
    add(lead(ch(shift, 'd')), g, false, UiAction::ShowDiff);
    add(lead(ch(shift, 'f')), g, false, UiAction::GitFetch);
    add(lead(ch(shift, 'l')), g, false, UiAction::GitPull);
    add(lead(ch(shift, 'p')), g, false, UiAction::GitPush);
    add(lead(ch(shift, 'a')), g, false, UiAction::ToggleAppKeys);
    add(lead(ch(shift, 'c')), g, false, UiAction::OpenCi);
    add(lead(ch(shift, 'r')), g, false, UiAction::OpenPr);
    add(lead(ch(shift, 'q')), g, false, UiAction::OpenMergeQueue);
    add(lead(ch(shift, 'm')), g, false, UiAction::OpenPrQueue);
    add(lead(ch(shift, 'u')), g, false, UiAction::OpenUsage);
    add(lead(ch(shift, 'b')), g, false, UiAction::OpenPipelineBoard);
    add(lead(ch(shift, 't')), g, false, UiAction::OpenMonitor);
    add(lead(ch(shift, 'g')), g, false, UiAction::SearchGlobal);
    add(lead(ch(shift, 'e')), g, false, UiAction::EnterReplay);
    add(lead(ch(shift, 'o')), g, false, UiAction::ToggleFilesDrawer);
    add(lead(ch(shift, 'y')), g, false, UiAction::OpenYazi);
    // ---- no program typing: observer pane --------------------------------
    add(
        one(named(none, Key::Escape)),
        Ctxs::PANE_OBSERVER,
        false,
        UiAction::BackToSidebar,
    );

    // ---- sidebar ----------------------------------------------------------
    for (c, k) in [
        (named(none, Key::Down), SidebarKey::Down),
        (ch(none, 'j'), SidebarKey::Down),
        (named(none, Key::Up), SidebarKey::Up),
        (ch(none, 'k'), SidebarKey::Up),
        (named(none, Key::Home), SidebarKey::First),
        (named(none, Key::End), SidebarKey::Last),
        (named(none, Key::Enter), SidebarKey::Open),
        (named(none, Key::Right), SidebarKey::Open),
        (ch(none, ' '), SidebarKey::Open),
        (named(none, Key::Left), SidebarKey::Collapse),
        (ch(none, '+'), SidebarKey::NewSession),
        (ch(shift, '+'), SidebarKey::NewSession),
    ] {
        add(one(c), Ctxs::CHROME, false, UiAction::Sidebar(k));
    }
    add(
        one(named(none, Key::Escape)),
        Ctxs::CHROME,
        false,
        UiAction::FocusCenter,
    );
    // Tab walks the regions (panes, then the panel; with no pane open, the
    // panel). Esc is the way straight back to the panes. Unlike F6 it is a
    // chord every browser delivers.
    add(
        one(named(none, Key::Tab)),
        Ctxs::CHROME,
        false,
        UiAction::FocusNextRegion,
    );
    add(
        one(named(shift, Key::Tab)),
        Ctxs::CHROME,
        false,
        UiAction::FocusPrevRegion,
    );

    // ---- the right panel -------------------------------------------------------
    for (c, key) in [
        (named(none, Key::Down), PanelKey::Down),
        (ch(none, 'j'), PanelKey::Down),
        (named(none, Key::Up), PanelKey::Up),
        (ch(none, 'k'), PanelKey::Up),
        (named(none, Key::Home), PanelKey::First),
        (named(none, Key::End), PanelKey::Last),
        (named(none, Key::PageDown), PanelKey::SectionNext),
        (named(none, Key::PageUp), PanelKey::SectionPrev),
        (named(none, Key::Enter), PanelKey::Activate),
        (ch(none, ' '), PanelKey::Activate),
        // The focused changed file: stage, unstage, discard (confirms).
        (ch(none, 's'), PanelKey::Stage),
        (ch(none, 'u'), PanelKey::Unstage),
        (ch(none, 'd'), PanelKey::Discard),
        (ch(none, 'm'), PanelKey::Menu),
    ] {
        add(one(c), Ctxs::PANEL, false, UiAction::Panel(key));
    }
    add(
        one(named(none, Key::Escape)),
        Ctxs::PANEL,
        false,
        UiAction::FocusCenter,
    );
    add(
        one(named(none, Key::Tab)),
        Ctxs::PANEL,
        false,
        UiAction::FocusNextRegion,
    );
    add(
        one(named(shift, Key::Tab)),
        Ctxs::PANEL,
        false,
        UiAction::FocusPrevRegion,
    );
    // F6 moves between regions from anywhere a program is not typing.
    add(
        one(named(none, Key::F(6))),
        g,
        true,
        UiAction::FocusNextRegion,
    );
    add(
        one(named(shift, Key::F(6))),
        g,
        true,
        UiAction::FocusPrevRegion,
    );

    // ---- the pane search overlay (it owns the keyboard) --------------------
    let find = Ctxs::TEXT_INPUT;
    add(
        one(named(none, Key::Escape)),
        find,
        false,
        UiAction::CloseSearch,
    );
    add(
        one(named(none, Key::Enter)),
        find,
        false,
        UiAction::SearchNext,
    );
    add(
        one(named(shift, Key::Enter)),
        find,
        false,
        UiAction::SearchPrev,
    );
    add(
        one(named(none, Key::F(3))),
        find,
        false,
        UiAction::SearchNext,
    );
    add(
        one(named(shift, Key::F(3))),
        find,
        false,
        UiAction::SearchPrev,
    );
    add(one(ch(ctrl, 'g')), find, false, UiAction::SearchNext);
    add(one(ch(cs(), 'g')), find, false, UiAction::SearchPrev);
    add(one(ch(cs(), 's')), find, false, UiAction::SearchPane);
    add(one(ch(cs(), 'v')), find, false, UiAction::Paste);
    add(one(named(shift, Key::Insert)), find, false, UiAction::Paste);

    // ---- palette ------------------------------------------------------------
    let pal = Ctxs::PALETTE;
    add(
        one(named(none, Key::Escape)),
        pal,
        false,
        UiAction::ClosePalette,
    );
    for c in [ch(cs(), 'p'), ch(ctrl, ' '), ch(alt, 'p')] {
        add(one(c), pal, false, UiAction::ClosePalette);
    }
    for (c, k) in [
        (named(none, Key::Enter), PaletteKey::Run),
        (named(none, Key::Up), PaletteKey::Up),
        (named(none, Key::Down), PaletteKey::Down),
        (named(none, Key::Tab), PaletteKey::Down),
        (named(shift, Key::Tab), PaletteKey::Up),
        (named(none, Key::PageUp), PaletteKey::PageUp),
        (named(none, Key::PageDown), PaletteKey::PageDown),
        (named(none, Key::Backspace), PaletteKey::Backspace),
    ] {
        add(one(c), pal, false, UiAction::PaletteNav(k));
    }
    v.extend(mode_bindings);
    v.extend(super::sidebar_keys::defaults());
    v
}

impl Keymap {
    /// The default keymap.
    pub fn new() -> Self {
        Self {
            leader: default_leader(),
            app_first: false,
            bindings: defaults(),
        }
    }

    /// A keymap over exactly these bindings (tests, custom tables).
    pub fn with_bindings(leader: Chord, bindings: Vec<Binding>) -> Self {
        Self {
            leader,
            app_first: false,
            bindings,
        }
    }

    /// Every binding, in table order.
    pub fn bindings(&self) -> &[Binding] {
        &self.bindings
    }

    /// Whether this chord currently resolves to `action` in the supplied
    /// context. Mode handlers use this to honor rebinding and key lock.
    pub fn has_binding(&self, action: &UiAction, key: Key, mods: Mods, q: Query) -> bool {
        let press = Chord::press(key, mods);
        [Some(press), press.super_as_ctrl()]
            .into_iter()
            .flatten()
            .any(|chord| {
                self.bindings.iter().any(|binding| {
                    binding.is_single()
                        && self.applies(binding, q, mods.contains(Mods::SUPER), false)
                        && binding.action == *action
                        && self.step_chord(binding.seq[0]) == chord
                })
            })
    }

    fn step_chord(&self, s: Step) -> Chord {
        match s {
            Step::Leader => self.leader,
            Step::Chord(c) => c,
        }
    }

    fn applies(&self, b: &Binding, q: Query, super_in_input: bool, continuing: bool) -> bool {
        let locked = q.locked && q.ctx == Ctx::PaneInteractive;
        if locked {
            return b.action == UiAction::ToggleKeyLock && b.is_single();
        }
        if !b.when.has(q.ctx) {
            return false;
        }
        // A sequence already started was admitted at its first key.
        !(q.ctx == Ctx::PaneInteractive
            && b.yields
            && !self.app_first
            && !super_in_input
            && !continuing)
    }

    /// Resolve `prefix` against the bindings live under `q`: a complete match
    /// wins over a longer binding that starts with it.
    fn lookup(
        &self,
        prefix: &[Chord],
        q: Query,
        super_in_input: bool,
        continuing: bool,
        mode: super::InputMode,
    ) -> Option<Found<'_>> {
        let live = || {
            self.bindings.iter().filter(|b| {
                self.applies(b, q, super_in_input, continuing) && b.mode.is_none_or(|m| m == mode)
            })
        };
        let same = |b: &Binding| {
            b.seq.len() == prefix.len()
                && b.seq
                    .iter()
                    .zip(prefix)
                    .all(|(s, c)| self.step_chord(*s) == *c)
        };
        if let Some(b) = live()
            .filter(|b| same(b))
            .max_by_key(|b| match (b.source, b.mode) {
                (Source::User, Some(_)) => 4,
                (Source::User, None) => 3,
                (Source::Default, Some(_)) => 2,
                (Source::Default, None) => 1,
            })
        {
            return Some(Found::Done(&b.action));
        }
        let longer = |b: &Binding| {
            b.seq.len() > prefix.len()
                && b.seq
                    .iter()
                    .zip(prefix)
                    .all(|(s, c)| self.step_chord(*s) == *c)
        };
        live().any(longer).then_some(Found::Prefix)
    }

    /// Feed one key press. `st` tracks a sequence in progress; `now` stamps
    /// its timeout.
    pub fn feed(&self, st: &mut SeqState, key: Key, mods: Mods, q: Query, now: Instant) -> Feed {
        self.feed_in_mode(st, key, mods, q, super::InputMode::Normal, now)
    }

    /// Feed one key using bindings active in `mode`.
    pub fn feed_in_mode(
        &self,
        st: &mut SeqState,
        key: Key,
        mods: Mods,
        q: Query,
        mode: super::InputMode,
        now: Instant,
    ) -> Feed {
        let press = Chord::press(key, mods);
        let super_in = mods.contains(Mods::SUPER);
        let continuing = st.is_pending();
        // A literal chord wins; otherwise Cmd reads as Ctrl.
        for variant in [Some(press), press.super_as_ctrl()].into_iter().flatten() {
            let (prefix, resolution) =
                thegn_ui_core::key_sequence::decode(&st.pending, variant, |candidate| {
                    match self.lookup(candidate, q, super_in, continuing, mode) {
                        Some(Found::Done(action)) => {
                            thegn_ui_core::key_sequence::Resolution::Matched(action.clone())
                        }
                        Some(Found::Prefix) => thegn_ui_core::key_sequence::Resolution::Pending,
                        None => thegn_ui_core::key_sequence::Resolution::None,
                    }
                });
            match resolution {
                thegn_ui_core::key_sequence::Resolution::Matched(action) => {
                    st.clear();
                    return Feed::Action(action);
                }
                thegn_ui_core::key_sequence::Resolution::Pending => {
                    st.pending = prefix;
                    st.since = Some(now);
                    return Feed::Pending;
                }
                thegn_ui_core::key_sequence::Resolution::None => {}
            }
        }
        if continuing {
            // A pending continuation has first refusal. If it does not match,
            // retry the key as a fresh binding so a mode selector can still
            // switch modes while an unrelated prefix is pending.
            let mut fresh = SeqState::default();
            match self.feed_in_mode(&mut fresh, key, mods, q, mode, now) {
                Feed::Action(action) => {
                    st.clear();
                    return Feed::Action(action);
                }
                Feed::Pending => {
                    *st = fresh;
                    return Feed::Pending;
                }
                Feed::Pass | Feed::Aborted => {}
            }
            let mode_prefix = self.bindings.iter().any(|b| {
                b.mode == Some(mode)
                    && b.seq.len() > st.pending.len()
                    && b.seq
                        .iter()
                        .zip(&st.pending)
                        .all(|(s, c)| self.step_chord(*s) == *c)
            });
            st.clear();
            if mode_prefix && key == Key::Escape {
                return Feed::Aborted;
            }
            if mode_prefix && key != Key::Escape {
                Feed::Pass
            } else {
                Feed::Aborted
            }
        } else {
            Feed::Pass
        }
    }

    /// The keys that would continue the pending sequence, with the action
    /// each leads to (one entry per next key) — what a which-key popup shows.
    pub fn continuations(&self, st: &SeqState, q: Query) -> Vec<(String, UiAction)> {
        self.continuations_in_mode(st, q, super::InputMode::Normal)
    }

    /// The continuations for a sequence in the selected input mode.
    pub fn continuations_in_mode(
        &self,
        st: &SeqState,
        q: Query,
        mode: super::InputMode,
    ) -> Vec<(String, UiAction)> {
        let mut out: Vec<(String, UiAction)> = Vec::new();
        if !st.is_pending() {
            return out;
        }
        for b in self
            .bindings
            .iter()
            .filter(|b| self.applies(b, q, false, true) && b.mode.is_none_or(|m| m == mode))
        {
            let n = st.pending.len();
            if b.seq.len() > n
                && b.seq
                    .iter()
                    .zip(&st.pending)
                    .all(|(s, c)| self.step_chord(*s) == *c)
            {
                let chord = self.step_chord(b.seq[n]);
                let next = chord.label();
                if !out.iter().any(|(k, _)| *k == next) {
                    let mut prefix = st.pending.clone();
                    prefix.push(chord);
                    let action = match self.lookup(&prefix, q, false, true, mode) {
                        Some(Found::Done(action)) => action.clone(),
                        _ => b.action.clone(),
                    };
                    out.push((next, action));
                }
            }
        }
        out
    }

    /// Triggers for `action`, labelled, in table order. Mode-scoped bindings
    /// (Vim, Emacs) are not listed: a hint names a chord that works in the
    /// ordinary keymap.
    pub fn labels_for(&self, action: &UiAction) -> Vec<String> {
        self.bindings
            .iter()
            .filter(|b| b.mode.is_none() && &b.action == action)
            .map(|b| b.label(&self.leader))
            .collect()
    }

    /// Every pair of bindings that disagree (pure; see [`ConflictKind`]).
    pub fn conflicts(&self) -> Vec<Conflict> {
        conflicts(&self.bindings, &self.leader)
    }

    /// Rebind actions by TUI-style `(action-id, chord spelling)` pairs, as in
    /// the `[keybinds]` table. An id may be a TUI action id or a GUI-only id
    /// (`UiAction::from_id`). An empty spelling or `none` unbinds the action.
    ///
    /// An override replaces the action's *default* bindings, and claims its
    /// trigger from any default that had it (last write wins, as in the TUI).
    /// A user binding is reserved (never yields to a program), and a bare
    /// printable first key (no Ctrl/Alt/Super, not an F-key) only applies
    /// where no program is typing, so it cannot swallow ordinary input.
    pub fn apply_overrides(&mut self, pairs: &[(&str, &str)]) -> OverrideReport {
        let mut report = OverrideReport::default();
        for (id, spec) in pairs {
            let Some(action) = UiAction::from_id(id) else {
                report
                    .errors
                    .push(OverrideError::UnknownAction((*id).to_string()));
                continue;
            };
            let spec = spec.trim();
            if spec.is_empty() || spec.eq_ignore_ascii_case("none") {
                self.bindings.retain(|b| b.action != action);
                continue;
            }
            let seq = match parse(spec) {
                Ok(s) => s,
                Err(reason) => {
                    report.errors.push(OverrideError::BadChord {
                        id: (*id).to_string(),
                        reason,
                    });
                    continue;
                }
            };
            self.bindings.retain(|b| b.action != action);
            let is_mode_selector = matches!(action, UiAction::SetInputMode(_));
            let when = if is_mode_selector {
                Ctxs::GLOBAL
            } else if starts_bare_printable(&seq) {
                Ctxs::UI
            } else {
                Ctxs::GLOBAL
            };
            let leader = self.leader;
            let (keep, lost): (Vec<Binding>, Vec<Binding>) = std::mem::take(&mut self.bindings)
                .into_iter()
                .partition(|b| {
                    !(b.seq == seq && b.when.overlaps(when) && b.source == Source::Default)
                });
            self.bindings = keep;
            report
                .displaced
                .extend(lost.into_iter().map(|b| (b.label(&leader), b.action)));
            self.bindings.push(Binding {
                seq,
                when,
                mode: None,
                yields: false,
                action,
                source: Source::User,
            });
        }
        report
    }

    /// Apply overrides scoped to one input mode. Existing all-mode defaults
    /// are retained in the other three modes, matching the shared TUI config.
    pub fn apply_mode_overrides(
        &mut self,
        mode: super::InputMode,
        pairs: &[(&str, &str)],
    ) -> OverrideReport {
        let mut report = OverrideReport::default();
        for (id, spec) in pairs {
            let Some(action) = UiAction::from_id(id) else {
                report
                    .errors
                    .push(OverrideError::UnknownAction((*id).to_string()));
                continue;
            };
            let spec = spec.trim();
            let seq = if spec.is_empty() || spec.eq_ignore_ascii_case("none") {
                None
            } else {
                match parse(spec) {
                    Ok(seq) => Some(seq),
                    Err(reason) => {
                        report.errors.push(OverrideError::BadChord {
                            id: (*id).to_string(),
                            reason,
                        });
                        continue;
                    }
                }
            };
            let modes = [
                super::InputMode::Normal,
                super::InputMode::VimNormal,
                super::InputMode::VimInsert,
                super::InputMode::Emacs,
            ];
            let mut kept = Vec::new();
            for binding in std::mem::take(&mut self.bindings) {
                if binding.action != action {
                    kept.push(binding);
                    continue;
                }
                match binding.mode {
                    Some(m) if m != mode => kept.push(binding),
                    Some(_) => {}
                    None => {
                        for m in modes.into_iter().filter(|m| *m != mode) {
                            let mut copy = binding.clone();
                            copy.mode = Some(m);
                            kept.push(copy);
                        }
                    }
                }
            }
            self.bindings = kept;
            if let Some(seq) = seq {
                let when = Ctxs::PANES;
                self.bindings.push(Binding {
                    seq,
                    when,
                    mode: Some(mode),
                    yields: false,
                    action,
                    source: Source::User,
                });
            }
        }
        report
    }

    /// Apply a higher-precedence config layer over existing user overrides.
    /// It replaces both an earlier binding for the same action and any user
    /// binding that claims the incoming chord. Standalone `apply_overrides`
    /// keeps its normal replacement behavior.
    pub fn apply_preferred_overrides(&mut self, pairs: &[(&str, &str)]) -> OverrideReport {
        for (id, spec) in pairs {
            let Some(action) = UiAction::from_id(id) else {
                continue;
            };
            let spec = spec.trim();
            let Ok(seq) = parse(spec) else {
                continue;
            };
            let when =
                if matches!(action, UiAction::SetInputMode(_)) || !starts_bare_printable(&seq) {
                    Ctxs::GLOBAL
                } else {
                    Ctxs::UI
                };
            self.bindings.retain(|binding| {
                !(binding.source == Source::User
                    && (binding.action == action
                        || (binding.seq == seq && binding.when.overlaps(when))))
            });
        }
        self.apply_overrides(pairs)
    }
}

/// Whether the trigger starts with a plain typing key.
fn starts_bare_printable(seq: &[Step]) -> bool {
    match seq.first() {
        Some(Step::Chord(c)) => {
            let typing_mods = !c.mods.contains(Mods::CTRL)
                && !c.mods.contains(Mods::ALT)
                && !c.mods.contains(Mods::SUPER);
            typing_mods && matches!(c.key, super::chord::ChordKey::Char(_))
        }
        _ => false,
    }
}

/// Every pair of bindings that disagree. Two bindings are compared when they
/// share a context; `yields` does not resolve a conflict (it only decides who
/// loses at run time).
pub fn conflicts(bindings: &[Binding], leader: &Chord) -> Vec<Conflict> {
    let expand = |b: &Binding| -> Vec<Chord> {
        b.seq
            .iter()
            .map(|s| match s {
                Step::Leader => *leader,
                Step::Chord(c) => *c,
            })
            .collect()
    };
    let mut out = Vec::new();
    for (i, a) in bindings.iter().enumerate() {
        let ea = expand(a);
        for b in &bindings[i + 1..] {
            if !a.when.overlaps(b.when) {
                continue;
            }
            if a.mode != b.mode && (a.mode.is_some() || b.mode.is_some()) {
                continue;
            }
            let eb = expand(b);
            let kind = if ea == eb {
                Some(if a.action == b.action {
                    ConflictKind::Redundant
                } else {
                    ConflictKind::Ambiguous
                })
            } else if eb.len() > ea.len() && eb.starts_with(&ea)
                || ea.len() > eb.len() && ea.starts_with(&eb)
            {
                Some(ConflictKind::PrefixShadow)
            } else {
                None
            };
            if let Some(kind) = kind {
                let contexts = Ctxs(a.when.0 & b.when.0).list();
                out.push(Conflict {
                    kind,
                    first: a.label(leader),
                    second: b.label(leader),
                    contexts,
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod tests;
