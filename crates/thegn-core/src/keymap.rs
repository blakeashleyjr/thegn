//! The keybinding registry — the single source of truth for thegn's keys.
//!
//! Every action is declared once in [`BUILTINS`] with its default chord(s), how
//! it's invoked (a `thegn` subcommand, a plugin pipe, or a native zellij
//! action), its menu label, and its short hint. From that one table we:
//!   * generate the `keybinds {}` block spliced into `~/.thegn/zellij.kdl`
//!     (a marked, regenerated region — user edits elsewhere in the file survive);
//!   * drive the Cmd+K menu (labels + chords) and the `thegn keys` surface;
//!   * feed the statusbar's hints (`thegn keys hints`).
//!
//! Users rebind by id (`[keybinds] new-worktree = "Ctrl w"`) and add their own
//! actions (`[[actions]]`) in `config.toml`. Bad chords warn and keep the
//! default; the strict check is `thegn keys validate`.

use crate::config::Config;
use std::fmt::Write as _;

/// Markers delimiting the generated keybind block inside the managed
/// `zellij.kdl`. Everything outside them (theme, options, user edits) is left
/// untouched on regeneration.
pub const BEGIN: &str = "// >>> thegn:keybinds (generated — edits here are overwritten) <<<";
pub const END: &str = "// >>> end thegn:keybinds <<<";

/// Which plugin a `MessagePlugin` binding targets (the wasm path is derived so
/// it always matches the layout's `file:~/.local/share/...` references).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plugin {
    Statusbar,
    Tabbar,
    Sidebar,
    Panel,
}

impl Plugin {
    fn wasm(self) -> &'static str {
        match self {
            Plugin::Statusbar => "statusbar.wasm",
            Plugin::Tabbar => "tabbar.wasm",
            Plugin::Sidebar => "sidebar.wasm",
            Plugin::Panel => "panel.wasm",
        }
    }
    fn url(self) -> String {
        format!("file:~/.local/share/thegn/{}", self.wasm())
    }
}

/// How a bound key acts.
#[derive(Debug, Clone)]
pub enum Invocation {
    /// `Run "thegn" <args…>` in a (optionally floating) command pane.
    Run {
        args: &'static [&'static str],
        floating: bool,
        close_on_exit: bool,
        direction: Option<&'static str>,
    },
    /// Pipe a named message to a plugin (no command pane flashes).
    Pipe { plugin: Plugin, name: &'static str },
    /// Send a message directly to a plugin instance via zellij.
    MessagePlugin {
        target: Plugin,
        name: &'static str,
        payload: &'static str,
    },
    /// A raw vanilla-zellij action body, e.g. `MoveFocus "Left";`.
    Native { body: &'static str },
    /// A user-defined shell command (`config.toml [[actions]]`), rendered as a
    /// floating command that closes after exit.
    Shell {
        run: String,
        floating: bool,
        close_on_exit: bool,
    },
    /// A user-defined keybind bound to a built-in composite operation
    /// (`config.toml [[actions]] action = "…"`). The host keymap parses
    /// `action`/`params` into a typed composite and dispatches it in-process.
    Builtin {
        action: String,
        params: std::collections::BTreeMap<String, String>,
    },
}

/// Where the binding lives + where its hint shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    /// `shared_except "locked"` — active in every non-locked mode.
    Shared,
    /// zellij `tab` mode (the `n` override).
    Tab,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Context {
    Global,
    Center,
    Left,
    Right,
    Top,
    Bottom,
    TopAndBottom,
}

/// A registry entry (static builtin form).
pub struct Action {
    pub id: &'static str,
    pub chords: &'static [&'static str],
    pub menu_label: &'static str,
    pub hint: &'static str,
    pub invocation: Invocation,
    pub scope: Scope,
    pub contexts: &'static [Context],
    pub priority: u32,
    /// Appears in the Cmd+K palette.
    pub menu: bool,
}

/// The owned, fully-resolved form (builtins + user overrides + custom actions).
#[derive(Debug, Clone)]
pub struct Resolved {
    pub id: String,
    pub chords: Vec<Chord>,
    pub menu_label: String,
    pub hint: String,
    pub invocation: Invocation,
    pub scope: Scope,
    pub contexts: Vec<Context>,
    pub priority: u32,
    pub menu: bool,
    pub custom: bool,
}

// ─── Chord ────────────────────────────────────────────────────────────────

/// A validated key chord, stored in canonical zellij form (e.g. `"Ctrl Alt s"`,
/// `"Super Alt Left"`, `"Alt X"`). Shift on a letter is encoded as the uppercase
/// letter (matching zellij + the existing config), not an explicit `Shift`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord(String);

impl Chord {
    pub fn parse(s: &str) -> Result<Chord, String> {
        let normalized = normalize_dash_separators(s);
        let toks: Vec<&str> = normalized.split_whitespace().collect();
        let Some((key, mods)) = toks.split_last() else {
            return Err("empty key chord".into());
        };
        let (mut ctrl, mut alt, mut sup, mut shift) = (false, false, false, false);
        for m in mods {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "opt" | "option" => alt = true,
                "super" | "cmd" | "mod" | "win" => sup = true,
                "shift" => shift = true,
                other => return Err(format!("unknown modifier {other:?} in {s:?}")),
            }
        }
        if key.is_empty() {
            return Err(format!("missing key in {s:?}"));
        }
        if !is_supported_key(key) {
            return Err(format!("unknown key name {key:?}"));
        }
        // A single letter + Shift → the uppercase letter (zellij convention).
        // `leader` is the host's alias for Space (any case), so both fold to
        // one canonical `Space` and `keys validate` sees them as one chord.
        // Every other named key folds to one canonical spelling (`f1` → `F1`,
        // `esc` → `Esc`), matching the host's case-insensitive key names.
        let key =
            if shift && key.chars().count() == 1 && key.chars().all(|c| c.is_ascii_alphabetic()) {
                shift = false;
                key.to_ascii_uppercase()
            } else if key.chars().count() == 1 {
                key.to_string()
            } else {
                canonical_key_name(key).unwrap_or_else(|| key.to_string())
            };
        // Canonical modifier order matches the existing zellij config:
        // Ctrl, Super, Alt, Shift (e.g. "Ctrl Alt s", "Super Alt Left").
        let mut out = String::new();
        for (on, name) in [
            (ctrl, "Ctrl"),
            (sup, "Super"),
            (alt, "Alt"),
            (shift, "Shift"),
        ] {
            if on {
                out.push_str(name);
                out.push(' ');
            }
        }
        out.push_str(&key);
        Ok(Chord(out))
    }

    /// Parse a chord that may be a **multi-key sequence** (e.g. `"Space w"`,
    /// `"Ctrl x Ctrl c"`). Each key-group (optional modifiers + one key) is
    /// canonicalized via [`Chord::parse`] and the groups are space-joined. A
    /// single-group value is identical to [`Chord::parse`]. Used by `[keybinds]`
    /// / `[[actions]]` so user-defined leader sequences are first-class in the
    /// cheatsheet (the native host routes them via its own sequence matcher).
    pub fn parse_loose(s: &str) -> Result<Chord, String> {
        const MODS: &[&str] = &[
            "ctrl", "control", "alt", "opt", "option", "super", "cmd", "mod", "win", "shift",
        ];
        let normalized = normalize_dash_separators(s);
        let toks: Vec<&str> = normalized.split_whitespace().collect();
        if toks.is_empty() {
            return Err("empty key chord".into());
        }
        // Split into key-groups, closing each on a recognized key token. An
        // unclassifiable token bails to strict parsing (preserving typo errors).
        let mut groups: Vec<String> = Vec::new();
        let mut cur: Vec<&str> = Vec::new();
        for tok in &toks {
            let lower = tok.to_ascii_lowercase();
            if MODS.contains(&lower.as_str()) {
                cur.push(tok);
            } else if is_supported_key(tok) {
                cur.push(tok);
                groups.push(cur.join(" "));
                cur.clear();
            } else {
                // Not a modifier and not a recognizable key → let the strict
                // single-chord parser classify (and reject) the whole value.
                return Chord::parse(s);
            }
        }
        if !cur.is_empty() {
            return Err(format!("dangling modifier(s) in {s:?}"));
        }
        if groups.len() == 1 {
            return Chord::parse(&groups[0]);
        }
        // Multi-key sequence: canonicalize each group and space-join.
        let canon: Result<Vec<String>, String> = groups
            .iter()
            .map(|g| Chord::parse(g).map(|c| c.0))
            .collect();
        Ok(Chord(canon?.join(" ")))
    }

    /// The canonical zellij chord string (for KDL + `keys get`).
    pub fn to_kdl(&self) -> &str {
        &self.0
    }

    /// A short hint form (e.g. `Alt-w`, `Ctrl-Alt-s`) for the menu / status.
    pub fn to_hint(&self) -> String {
        self.0.replace(' ', "-")
    }
}

/// Key names accepted by the native host's `parse_chord` implementation.
fn is_supported_key(key: &str) -> bool {
    key.chars().count() == 1 || canonical_key_name(key).is_some()
}

/// `-` doubles as a modifier separator (`"Ctrl-Alt-x"`, `"Alt-/"`,
/// `"Ctrl-Alt--"`) exactly as the native host's chord parser reads it: after a
/// word character or a modifier name, when a non-space character follows. A
/// `-` that starts a token (`"Ctrl Alt -"`) stays a literal key, so a
/// single-chord [`Chord::to_hint`] form parses back to the same chord. Multi-key
/// sequences containing punctuation can still lose a boundary (for example
/// `"Alt / Ctrl x"` renders as `"Alt-/-Ctrl-x"`).
fn normalize_dash_separators(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut word = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let next_is_key = chars.get(i + 1).is_some_and(|n| !n.is_whitespace());
        let separator = c == '-'
            && i > 0
            && next_is_key
            && (chars[i - 1].is_ascii_alphanumeric() || is_modifier_name(&word));
        if separator || c.is_whitespace() {
            word.clear();
        } else {
            word.push(c);
        }
        out.push(if separator { ' ' } else { c });
    }
    out
}

/// Whether `word` is a modifier token [`Chord::parse`] accepts (any case).
fn is_modifier_name(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "ctrl" | "control" | "alt" | "opt" | "option" | "super" | "cmd" | "mod" | "win" | "shift"
    )
}

/// The one canonical spelling of a multi-character key name. The host parser
/// reads named keys case-insensitively and folds aliases (`esc`/`Escape`,
/// `f1`/`F01`), so the registry must too, or two spellings of one key never
/// meet in [`detect_collisions`]. `None` for a name that is not a key.
fn canonical_key_name(key: &str) -> Option<String> {
    let lower = key.to_ascii_lowercase();
    if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        return (1..=12).contains(&n).then(|| format!("F{n}"));
    }
    let name = match lower.as_str() {
        "space" | "leader" => "Space",
        "enter" | "return" => "Enter",
        "escape" | "esc" => "Esc",
        "backspace" | "bs" => "Backspace",
        "tab" => "Tab",
        "left" | "leftarrow" => "Left",
        "right" | "rightarrow" => "Right",
        "up" | "uparrow" => "Up",
        "down" | "downarrow" => "Down",
        "delete" | "del" => "Delete",
        "insert" | "ins" => "Insert",
        "pageup" | "pgup" => "PageUp",
        "pagedown" | "pgdn" => "PageDown",
        "home" => "Home",
        "end" => "End",
        _ => return None,
    };
    Some(name.to_string())
}

// ─── The builtin action table ───────────────────────────────────────────────

macro_rules! run {
    ($($a:literal),+) => {
        Invocation::Run { args: &[$($a),+], floating: false, close_on_exit: false, direction: None }
    };
}
macro_rules! run_float {
    ($($a:literal),+) => {
        Invocation::Run { args: &[$($a),+], floating: true, close_on_exit: true, direction: None }
    };
}

pub const BUILTINS: &[Action] = &[
    Action {
        id: "new-worktree",
        chords: &["Alt w"],
        menu_label: "New worktree — branch off the base",
        hint: "worktree",
        invocation: run_float!("new-worktree"),
        scope: Scope::Shared,
        contexts: &[Context::Global],
        priority: 100,
        menu: true,
    },
    Action {
        // The built-in help overlay: opens at the page for whatever has
        // focus. `?` also opens it from non-typing zones (e.g. the sidebar).
        id: "help",
        chords: &["F1"],
        menu_label: "Help — built-in docs",
        hint: "help",
        invocation: Invocation::Native { body: "Help;" },
        scope: Scope::Shared,
        contexts: &[Context::Global],
        priority: 90,
        menu: true,
    },
    Action {
        // Smart "close this": pane if the tab is split, else the tab. Shift
        // escalates to close-worktree (`Alt X`). This is the default `Alt x`
        // binding; the explicit `close-tab` action below has no default chord.
        id: "close",
        chords: &["Alt x"],
        menu_label: "Close (pane or tab)",
        hint: "close",
        invocation: Invocation::Native { body: "Close;" },
        scope: Scope::Shared,
        contexts: &[Context::Global],
        priority: 100,
        menu: true,
    },
    Action {
        id: "close-worktree",
        chords: &["Alt X"],
        menu_label: "Close worktree (+ its tab)",
        hint: "del wt",
        invocation: run_float!("close-worktree"),
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Left],
        priority: 100,
        menu: true,
    },
    Action {
        id: "new-tab",
        chords: &["Alt t"],
        menu_label: "New tab — same worktree",
        hint: "tab",
        invocation: Invocation::Pipe {
            plugin: Plugin::Tabbar,
            name: "thegn_new_tab",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 100,
        menu: true,
    },
    Action {
        id: "new-workspace",
        chords: &["Alt W"],
        menu_label: "New workspace — open a repo",
        hint: "new repo",
        invocation: run_float!("new-workspace"),
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Left],
        priority: 100,
        menu: true,
    },
    Action {
        id: "palette",
        chords: &["Ctrl Space"],
        menu_label: "Command palette",
        hint: "menu",
        // Super+K routes through the statusbar so it's a real toggle: a bare
        // `Run` only ever *spawns* a pane (a second press can't close the open
        // palette, and rapid presses race a flurry of floating panes). The
        // statusbar tracks the palette's id and spawns `thegn menu` itself.
        invocation: Invocation::Pipe {
            plugin: Plugin::Statusbar,
            name: "thegn_toggle_palette",
        },
        scope: Scope::Shared,
        contexts: &[Context::Global],
        priority: 1000, // Very important
        menu: false,
    },
    Action {
        id: "files-drawer",
        chords: &["Ctrl Alt f"],
        menu_label: "File drawer (yazi)",
        hint: "drawer",
        // Legacy registry entry. At runtime the host compositor owns the bottom
        // drawer natively (`Action::ToggleDrawer`, Ctrl+Alt+f / Alt+y — a pooled
        // toggle), shadowing this invocation; kept only for the shared registry.
        invocation: run_float!("files"),
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 100,
        menu: true,
    },
    // These two were `new-panel-native` / `new-panel`: ids with no dispatch of
    // their own, one invoking a `thegn new-panel` subcommand that has never
    // existed in the native host. Their chords only ever worked because the
    // host aliased them onto `split-down` / `split-right` in `Action::from_key`.
    // They now carry those live ids directly, so the registry, the generated
    // Keybindings page, and the hint strip all name the same action. (The
    // aliases stay in `from_key` for configs that rebound the old ids.)
    Action {
        id: "split-down",
        chords: &["Alt n"],
        menu_label: "Split pane down",
        hint: "split↓",
        invocation: Invocation::Native {
            body: "NewPane \"Down\";",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 500,
        menu: true,
    },
    Action {
        id: "split-right",
        chords: &["Alt N"],
        menu_label: "Split pane right",
        hint: "split→",
        invocation: Invocation::Native {
            body: "NewPane \"Right\";",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 500,
        menu: false,
    },
    Action {
        id: "switch-workspace",
        chords: &["Alt o"],
        menu_label: "Switch repo — recents picker",
        hint: "switch repo",
        invocation: run_float!("launch"),
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Left],
        priority: 10,
        menu: true,
    },
    // `dashboard` (Alt d) used to live here, invoking a `thegn dashboard`
    // subcommand that has never existed in the native host — pressing it only
    // ever produced an error. It was the sole entry in `test/help-ratchet.txt`,
    // i.e. the ratchet's one piece of "documentation debt" was dead code.
    Action {
        id: "toggle-sidebar",
        chords: &["Ctrl Alt s"],
        menu_label: "Cycle sidebar: full / rail / hidden",
        hint: "sidebar",
        invocation: Invocation::Pipe {
            plugin: Plugin::Statusbar,
            name: "thegn_toggle_sidebar",
        },
        scope: Scope::Shared,
        contexts: &[Context::Global],
        priority: 50,
        menu: true,
    },
    Action {
        id: "toggle-panel",
        chords: &["Ctrl Alt p"],
        menu_label: "Toggle diff / PR panel",
        hint: "panel",
        invocation: Invocation::Pipe {
            plugin: Plugin::Statusbar,
            name: "thegn_toggle_panel",
        },
        scope: Scope::Shared,
        contexts: &[Context::Global],
        priority: 50,
        menu: true,
    },
    Action {
        id: "lazygit",
        chords: &["Alt g"],
        menu_label: "lazygit",
        hint: "lazygit",
        invocation: run_float!("tool", "lazygit"),
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 10,
        menu: true,
    },
    Action {
        id: "yazi",
        chords: &["Alt y"],
        menu_label: "yazi — file manager",
        hint: "files",
        invocation: run_float!("tool", "yazi"),
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 10,
        menu: true,
    },
    Action {
        id: "editor",
        chords: &["Alt e"],
        menu_label: "editor",
        hint: "edit",
        invocation: run_float!("tool", "editor"),
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 10,
        menu: true,
    },
    Action {
        id: "show-diff",
        chords: &["Alt /"],
        menu_label: "git diff",
        hint: "diff",
        invocation: run_float!("tool", "diff"),
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 10,
        menu: true,
    },
    Action {
        id: "nav-left",
        chords: &["Alt Left"],
        menu_label: "Navigate left (pane, then previous tab)",
        hint: "nav←",
        invocation: Invocation::Native {
            body: "GoToPreviousTab;",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 400,
        menu: false,
    },
    Action {
        id: "nav-right",
        chords: &["Alt Right"],
        menu_label: "Navigate right (pane, then next tab)",
        hint: "nav→",
        invocation: Invocation::Native {
            body: "GoToNextTab;",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 400,
        menu: false,
    },
    Action {
        id: "nav-up",
        chords: &["Alt Up"],
        menu_label: "Navigate up (pane, then previous worktree)",
        hint: "nav↑",
        invocation: Invocation::Native {
            body: "GoToPreviousTab;",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Left],
        priority: 400,
        menu: false,
    },
    Action {
        id: "nav-down",
        chords: &["Alt Down"],
        menu_label: "Navigate down (pane, then next worktree)",
        hint: "nav↓",
        invocation: Invocation::Native {
            body: "GoToNextTab;",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Left],
        priority: 400,
        menu: false,
    },
    Action {
        // No default chord: `Alt x` is the smart `close` action above. Kept as
        // an explicit, rebindable action for users who want "close the tab
        // specifically" regardless of pane splits.
        id: "close-tab",
        chords: &[],
        menu_label: "Close tab",
        hint: "tabs",
        invocation: Invocation::Native { body: "CloseTab;" },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 400,
        menu: false,
    },
    Action {
        id: "toggle-key-lock",
        chords: &["Ctrl g"],
        menu_label: "Lock/unlock keybinds (pass keys to pane)",
        hint: "lock",
        invocation: Invocation::Native { body: ";" },
        scope: Scope::Shared,
        contexts: &[Context::Global],
        priority: 1000,
        menu: false,
    },
    Action {
        id: "focus-left",
        chords: &["Ctrl Left", "Ctrl h"],
        menu_label: "Focus left (pane → sidebar)",
        hint: "←↓↑→",
        invocation: Invocation::Native {
            body: "MoveFocus \"Left\";",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 600,
        menu: false,
    },
    Action {
        id: "focus-down",
        chords: &["Ctrl Down", "Ctrl j"],
        menu_label: "Focus down (pane / row / widget)",
        hint: "←↓↑→",
        invocation: Invocation::Native {
            body: "MoveFocus \"Down\";",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 600,
        menu: false,
    },
    Action {
        id: "focus-up",
        chords: &["Ctrl Up", "Ctrl k"],
        menu_label: "Focus up (pane / row / widget)",
        hint: "←↓↑→",
        invocation: Invocation::Native {
            body: "MoveFocus \"Up\";",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 600,
        menu: false,
    },
    Action {
        id: "focus-right",
        chords: &["Ctrl Right", "Ctrl l"],
        menu_label: "Focus right (pane → panel)",
        hint: "←↓↑→",
        invocation: Invocation::Native {
            body: "MoveFocus \"Right\";",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center],
        priority: 600,
        menu: false,
    },
    // Menu-only actions (no default chord).
    Action {
        id: "focus-sidebar",
        chords: &["Alt s"],
        menu_label: "Focus workspace sidebar",
        hint: "focus-sidebar",
        invocation: Invocation::MessagePlugin {
            target: Plugin::Sidebar,
            name: "thegn_focus_sidebar",
            payload: "",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Right],
        priority: 500,
        menu: true,
    },
    Action {
        id: "focus-panel",
        chords: &["Alt ."],
        menu_label: "Focus diff / PR panel",
        hint: "focus-panel",
        invocation: Invocation::MessagePlugin {
            target: Plugin::Panel,
            name: "thegn_focus_panel",
            payload: "",
        },
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Left],
        priority: 500,
        menu: true,
    },
    Action {
        id: "pr-open",
        chords: &[],
        menu_label: "PR — open in browser",
        hint: "pr",
        invocation: run!("pr", "open"),
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Right],
        priority: 5,
        menu: true,
    },
    Action {
        id: "pr-create",
        chords: &[],
        menu_label: "PR — create (web)",
        hint: "pr",
        invocation: run!("pr", "create", "--web"),
        scope: Scope::Shared,
        contexts: &[Context::Center, Context::Right],
        priority: 5,
        menu: true,
    },
    // ── Pinned programs — Ctrl-Alt-1..9 launch-or-focus (config `[[pins]]`) ────
    // Pipe to the tabbar (no command-pane flash, like `new-tab`): it maps the
    // index to the configured pin name and runs `thegn pin open <name>`.
    // Chords match the HOST keymap (`crates/thegn-host/src/keymap.rs`): Alt-1..9
    // are the worktree-slot jumps there, so declaring Alt here made the
    // generated keybindings page contradict the live bindings.
    pin_action("pin-1", &["Ctrl Alt 1"], "thegn_pin_1"),
    pin_action("pin-2", &["Ctrl Alt 2"], "thegn_pin_2"),
    pin_action("pin-3", &["Ctrl Alt 3"], "thegn_pin_3"),
    pin_action("pin-4", &["Ctrl Alt 4"], "thegn_pin_4"),
    pin_action("pin-5", &["Ctrl Alt 5"], "thegn_pin_5"),
    pin_action("pin-6", &["Ctrl Alt 6"], "thegn_pin_6"),
    pin_action("pin-7", &["Ctrl Alt 7"], "thegn_pin_7"),
    pin_action("pin-8", &["Ctrl Alt 8"], "thegn_pin_8"),
    pin_action("pin-9", &["Ctrl Alt 9"], "thegn_pin_9"),
];

/// A pinned-program builtin: `Ctrl-Alt-N` pipes `thegn_pin_N` to the tabbar,
/// which resolves the index to a pin and launch-or-focuses it. `const fn` so
/// the entries stay in the `BUILTINS` const slice.
const fn pin_action(
    id: &'static str,
    chords: &'static [&'static str],
    pipe: &'static str,
) -> Action {
    Action {
        id,
        chords,
        menu_label: "Pinned program",
        hint: "pin",
        invocation: Invocation::Pipe {
            plugin: Plugin::Tabbar,
            name: pipe,
        },
        scope: Scope::Shared,
        contexts: &[Context::Global],
        priority: 50,
        menu: false,
    }
}

/// Terminal-critical chords: claiming one steals interrupt/EOF/suspend from
/// every program in every pane, so a user override landing on one is flagged
/// by `keys validate`. (The zellij-era modal chords are gone — the native host
/// owns input, and Ctrl+g/Ctrl+hjkl are deliberate thegn bindings with the
/// Ctrl+g lock as the escape hatch.)
const RESERVED: &[&str] = &["Ctrl c", "Ctrl d", "Ctrl z"];

// ─── Resolution: builtins + overrides + custom ──────────────────────────────

/// Counts builtin chord strings parsed, so a test can pin that the builtin
/// table is parsed once per process rather than on every resolution.
#[cfg(test)]
static BUILTIN_CHORD_PARSES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn parse_chords(strs: &[&str], id: &str) -> Vec<Chord> {
    #[cfg(test)]
    BUILTIN_CHORD_PARSES.fetch_add(strs.len(), std::sync::atomic::Ordering::SeqCst);
    strs.iter()
        .filter_map(|s| match Chord::parse(s) {
            Ok(c) => Some(c),
            Err(e) => {
                // A builtin with a bad chord is a programmer bug (tests catch it).
                crate::msg::warn(&format!("keymap: {id}: {e}"));
                None
            }
        })
        .collect()
}

/// The parsed default chords of every builtin, in table order. The table is
/// `const`, so it is parsed once per process: the host resolves the registry on
/// every event-loop pass (statusbar hints), and re-parsing ~100 static chords
/// there was pure repeated work.
fn builtin_chords() -> &'static [Vec<Chord>] {
    static PARSED: std::sync::OnceLock<Vec<Vec<Chord>>> = std::sync::OnceLock::new();
    PARSED.get_or_init(|| {
        BUILTINS
            .iter()
            .map(|a| parse_chords(a.chords, a.id))
            .collect()
    })
}

/// Pre-alpha ids still accepted in `[keybinds]` — the registry was renamed to
/// the host's action vocabulary (one id per action everywhere: hint strip,
/// palette, help page, `thegn keys list`) and these are the old spellings.
pub const LEGACY_IDS: &[(&str, &str)] = &[
    ("menu", "palette"),
    ("files", "files-drawer"),
    ("switch-repo", "switch-workspace"),
    ("tool-lazygit", "lazygit"),
    ("tool-yazi", "yazi"),
    ("tool-editor", "editor"),
    ("tool-diff", "show-diff"),
    ("prev-tab", "nav-left"),
    ("next-tab", "nav-right"),
    ("prev-worktree", "nav-up"),
    ("next-worktree", "nav-down"),
];

/// The current spelling of an action id (legacy aliases folded).
pub fn canonical_id(id: &str) -> &str {
    LEGACY_IDS
        .iter()
        .find(|(old, _)| *old == id)
        .map(|(_, new)| *new)
        .unwrap_or(id)
}

/// The effective registry outside a workspace: builtins, the active profile's
/// `[profiles.<name>].keybinds` and the global `[keybinds]` rebinds, plus
/// `[[actions]]` custom entries. Same as [`effective_for`] with no workspace.
pub fn effective(cfg: &Config) -> Vec<Resolved> {
    effective_for(cfg, None, None)
}

/// The effective registry for a focused context: builtins, then every layer
/// of [`Config::effective_keybinds`] (profile → global → workspace → repo-root)
/// applied lowest-precedence-first — the same stack and order the host keymap
/// uses — then `[[actions]]` custom entries. Bad user chords warn and keep the
/// previous chord. A `repo_root` reads the repo's `.thegn.*` overlay from disk,
/// so pass `None` from the event loop.
pub fn effective_for(
    cfg: &Config,
    repo_root: Option<&std::path::Path>,
    slug: Option<&str>,
) -> Vec<Resolved> {
    let layers = cfg.effective_keybinds(repo_root, slug);
    effective_with_keybind_layers(cfg, &layers)
}

/// Resolve the core registry using preloaded keybind layers. Host callers use
/// this to render a consistent snapshot without reading repo overlays per frame.
pub fn effective_with_keybind_layers(
    cfg: &Config,
    layers: &[crate::config::KeybindConfig],
) -> Vec<Resolved> {
    let mut out: Vec<Resolved> = BUILTINS
        .iter()
        .zip(builtin_chords())
        .map(|(a, chords)| Resolved {
            id: a.id.to_string(),
            chords: chords.clone(),
            menu_label: a.menu_label.to_string(),
            hint: a.hint.to_string(),
            invocation: a.invocation.clone(),
            scope: a.scope,
            contexts: a.contexts.to_vec(),
            priority: a.priority,
            menu: a.menu,
            custom: false,
        })
        .collect();

    // [keybinds] — rebind a builtin by id (whole chord set replaced). Ids the
    // registry doesn't carry are the host's (it owns ~3× as many actions and
    // validates them itself), so they are skipped here without a warning —
    // warning made every valid host id (`palette`, `open-ci`, …) look broken.
    for layer in layers {
        for (id, chord) in layer {
            let id = canonical_id(id);
            if let Some(r) = out.iter_mut().find(|r| r.id == id) {
                match Chord::parse_loose(chord) {
                    Ok(c) => r.chords = vec![c],
                    Err(e) => {
                        crate::msg::warn(&format!("[keybinds] {id}: {e}; keeping previous binding"))
                    }
                }
            }
        }
    }

    // [[actions]] — user-defined shell actions (`Shell`) or built-in composite
    // actions (`Builtin`). Exactly one of `run` / `action` must be set.
    for a in &cfg.actions {
        let invocation = match (&a.run, &a.action) {
            (Some(run), None) => Invocation::Shell {
                run: run.clone(),
                floating: true,
                close_on_exit: true,
            },
            (None, Some(action)) => Invocation::Builtin {
                action: action.clone(),
                params: a.params.clone(),
            },
            (Some(_), Some(_)) => {
                crate::msg::warn(&format!(
                    "[[actions]] {}: set exactly one of `run` or `action`; skipped",
                    a.name
                ));
                continue;
            }
            (None, None) => {
                crate::msg::warn(&format!(
                    "[[actions]] {}: needs a `run` command or an `action`; skipped",
                    a.name
                ));
                continue;
            }
        };
        let chords = match Chord::parse_loose(&a.key) {
            Ok(c) => vec![c],
            Err(e) => {
                crate::msg::warn(&format!("[[actions]] {}: {e}; skipped", a.name));
                continue;
            }
        };
        out.push(Resolved {
            id: a.name.clone(),
            chords,
            menu_label: a.name.clone(),
            hint: a.hint.clone().unwrap_or_else(|| a.name.clone()),
            invocation,
            scope: Scope::Shared,
            contexts: vec![Context::Global],
            priority: 50,
            menu: a.menu,
            custom: true,
        });
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum Collision {
    Duplicate { chord: String, ids: Vec<String> },
    Reserved { chord: String, id: String },
}

/// Find chord clashes (two actions on one chord in the same scope) and overrides
/// landing on a reserved vanilla-zellij chord. Drives `keys validate`.
pub fn detect_collisions(actions: &[Resolved]) -> Vec<Collision> {
    use std::collections::BTreeMap;
    let mut by_chord: BTreeMap<(Scope, String), Vec<String>> = BTreeMap::new();
    for a in actions {
        for c in &a.chords {
            by_chord
                .entry((a.scope, c.to_kdl().to_string()))
                .or_default()
                .push(a.id.clone());
        }
    }
    let mut out = Vec::new();
    for ((_, chord), ids) in &by_chord {
        if ids.len() > 1 {
            out.push(Collision::Duplicate {
                chord: chord.clone(),
                ids: ids.clone(),
            });
        }
    }
    for a in actions {
        for c in &a.chords {
            // A sequence whose first key is reserved (`Ctrl c Ctrl x`) steals
            // that key too: the host's matcher holds it as a pending prefix
            // instead of passing it to the pane.
            let kdl = c.to_kdl();
            if RESERVED.iter().any(|r| {
                kdl.strip_prefix(r)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
            }) {
                out.push(Collision::Reserved {
                    chord: kdl.to_string(),
                    id: a.id.clone(),
                });
            }
        }
    }
    out
}

// ─── KDL generation ─────────────────────────────────────────────────────────

/// The `floating`/`close_on_exit`/`direction` child-node lines for a `Run`.
fn run_opt_lines(floating: bool, close_on_exit: bool, direction: Option<&str>) -> Vec<String> {
    let mut v = Vec::new();
    if floating {
        v.push("floating true".to_string());
    }
    if close_on_exit {
        v.push("close_on_exit true".to_string());
    }
    if let Some(d) = direction {
        v.push(format!("direction \"{d}\""));
    }
    v
}

/// A `Run`/`MessagePlugin` action with a child block, rendered as the body of a
/// `bind` MULTI-LINE: zellij's KDL parser rejects a nested child block placed on
/// the same line as the bind (`bind "X" { Run … { … } }` fails to deserialize),
/// so the nested block must span lines. `head` is e.g. `Run "thegn" "x"`;
/// `children` are the inner node lines. Indented to sit inside `shared_except`/
/// `tab` (8-space `bind`, 12-space action, 16-space children).
fn render_block_bind(chord: &str, head: &str, children: &[String]) -> String {
    let mut s = format!("        bind \"{chord}\" {{\n            {head} {{\n");
    for c in children {
        writeln!(s, "                {c}").expect("writing to String cannot fail");
    }
    s.push_str("            }\n        }\n");
    s
}

/// Escape a value for a KDL quoted string.
fn kdl_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Render a single `bind "<chord>" { … }` block. Actions carrying a nested child
/// block (`Run … { floating … }`, `MessagePlugin … { name … }`) are emitted
/// multi-line (see [`render_block_bind`]); bare actions stay on one line.
fn render_bind(chord: &str, inv: &Invocation) -> String {
    // A chord's key may itself be `"` or `\\` (a single-character key).
    let chord = &kdl_escape(chord);
    match inv {
        Invocation::Native { body } => format!("        bind \"{chord}\" {{ {body} }}\n"),
        Invocation::Run {
            args,
            floating,
            close_on_exit,
            direction,
        } => {
            let argv = args
                .iter()
                .map(|a| format!("\"{a}\""))
                .collect::<Vec<_>>()
                .join(" ");
            let opts = run_opt_lines(*floating, *close_on_exit, *direction);
            if opts.is_empty() {
                format!("        bind \"{chord}\" {{ Run \"thegn\" {argv}; }}\n")
            } else {
                render_block_bind(chord, &format!("Run \"thegn\" {argv}"), &opts)
            }
        }
        Invocation::Shell {
            run,
            floating,
            close_on_exit,
        } => {
            let esc = kdl_escape(run);
            let opts = run_opt_lines(*floating, *close_on_exit, None);
            if opts.is_empty() {
                format!("        bind \"{chord}\" {{ Run \"sh\" \"-c\" \"{esc}\"; }}\n")
            } else {
                render_block_bind(chord, &format!("Run \"sh\" \"-c\" \"{esc}\""), &opts)
            }
        }
        Invocation::Pipe { plugin, name } => render_block_bind(
            chord,
            &format!("MessagePlugin \"{}\"", plugin.url()),
            &[format!("name \"{name}\"")],
        ),
        Invocation::MessagePlugin {
            target,
            name,
            payload,
        } => {
            let mut args = vec![format!("name \"{name}\"")];
            if !payload.is_empty() {
                args.push(format!("payload \"{payload}\""));
            }
            render_block_bind(chord, &format!("MessagePlugin \"{}\"", target.url()), &args)
        }
        // Built-in composite actions are dispatched in-process by the host and
        // have no zellij-KDL representation (this renderer is legacy).
        Invocation::Builtin { .. } => String::new(),
    }
}

/// Render just the `keybinds {}` block (between the markers) from the effective
/// registry. Byte-stable for a given registry, so it diffs cleanly.
pub fn render_keybinds_kdl(actions: &[Resolved]) -> String {
    let mut shared = String::new();
    let mut tab = String::new();
    for a in actions {
        for c in &a.chords {
            let line = render_bind(c.to_kdl(), &a.invocation);
            match a.scope {
                Scope::Shared => shared.push_str(&line),
                Scope::Tab => tab.push_str(&line),
            }
        }
    }
    // The tab-mode `n` override always repoints new-tab (+ returns to Normal).
    // Rendered multi-line: a `MessagePlugin … { … }` block can't share the
    // bind's line (zellij KDL), and `SwitchToMode` follows as a sibling node.
    let (nt_url, nt_name) = actions
        .iter()
        .find(|a| a.id == "new-tab")
        .and_then(|a| match &a.invocation {
            Invocation::Pipe { plugin, name } => Some((plugin.url(), name.to_string())),
            _ => None,
        })
        .unwrap_or_else(|| {
            (
                "file:~/.local/share/thegn/tabbar.wasm".to_string(),
                "thegn_new_tab".to_string(),
            )
        });
    let new_tab_bind = format!(
        "        bind \"n\" {{\n            MessagePlugin \"{nt_url}\" {{\n                name \"{nt_name}\"\n            }}\n            SwitchToMode \"Normal\"\n        }}\n"
    );

    let mut out = String::new();
    out.push_str(BEGIN);
    out.push('\n');
    out.push_str("keybinds {\n");
    out.push_str("    shared_except \"locked\" {\n");
    out.push_str(&shared);
    out.push_str("    }\n");
    out.push_str("    tab {\n");
    out.push_str(&new_tab_bind);
    out.push_str(&tab);
    out.push_str("    }\n");
    out.push_str("}\n");
    out.push_str(END);
    out.push('\n');
    out
}

/// Replace the marked keybind region in `existing` with `generated`, preserving
/// everything outside it. A legacy file (no markers) has its top-level
/// `keybinds { … }` block replaced; if there's none, the region is prepended.
pub fn splice_managed_region(existing: &str, generated: &str) -> String {
    // END must be searched for after BEGIN: a stray END earlier in the file
    // would otherwise keep the old region and splice the new one beside it.
    if let Some(b) = existing.find(BEGIN)
        && let Some(e) = existing[b..].find(END).map(|e| b + e)
    {
        let end = e + END.len();
        // Drop a single trailing newline after END so we don't accrete blanks.
        let after = existing[end..]
            .strip_prefix('\n')
            .unwrap_or(&existing[end..]);
        return format!("{}{}\n{}", &existing[..b], generated.trim_end(), after);
    }
    // A lone marker makes the file ambiguous: do not let the legacy substring
    // search mistake the marker comment for a `keybinds` node. Preserve the
    // existing document and prepend a fresh managed region instead.
    if existing.contains(BEGIN) || existing.contains(END) {
        return format!("{}\n\n{}", generated.trim_end(), existing);
    }
    // Legacy: replace the first top-level `keybinds { … }` block (brace-matched).
    if let Some(start) = find_top_level_keybinds(existing)
        && let Some(abs_open) = children_open(existing, start + "keybinds".len())
        && let Some(close) = match_brace(&existing[abs_open..])
    {
        let abs_close = abs_open + close;
        return format!(
            "{}{}\n{}",
            &existing[..start],
            generated.trim_end(),
            existing[abs_close + 1..].trim_start_matches('\n')
        );
    }
    // No keybinds block at all: prepend the region.
    format!("{}\n\n{}", generated.trim_end(), existing)
}

/// If a KDL string or comment starts at `i`, the index just past it. Covers
/// `// line` comments (ends AT the newline), nested `/* block */` comments,
/// `"…"` strings with backslash escapes, `r"…"` / `r#"…"#` raw strings, and
/// KDL v2 `#"…"#` raw strings (no escapes, so a trailing `\` is literal).
fn skip_kdl_trivia(b: &[u8], i: usize) -> Option<usize> {
    match b.get(i)? {
        b'#' if i == 0 || b[i - 1] != b'#' => {
            let mut j = i;
            while b.get(j) == Some(&b'#') {
                j += 1;
            }
            if b.get(j) != Some(&b'"') {
                return None;
            }
            let hashes = j - i;
            j += 1;
            while j < b.len() {
                if b[j] == b'"' && b[j + 1..].iter().take_while(|c| **c == b'#').count() >= hashes {
                    return Some(j + 1 + hashes);
                }
                j += 1;
            }
            Some(b.len())
        }
        b'/' if b.get(i + 1) == Some(&b'/') => {
            let mut j = i;
            while j < b.len() && b[j] != b'\n' {
                j += 1;
            }
            Some(j)
        }
        b'/' if b.get(i + 1) == Some(&b'*') => {
            let (mut j, mut depth) = (i + 2, 1usize);
            while j < b.len() {
                if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        return Some(j);
                    }
                } else {
                    j += 1;
                }
            }
            Some(b.len())
        }
        b'"' => {
            let mut j = i + 1;
            while j < b.len() {
                match b[j] {
                    b'\\' => j += 2,
                    b'"' => return Some(j + 1),
                    _ => j += 1,
                }
            }
            Some(b.len())
        }
        b'r' if i == 0
            || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'-' || b[i - 1] == b'_') =>
        {
            let mut j = i + 1;
            while b.get(j) == Some(&b'#') {
                j += 1;
            }
            if b.get(j) != Some(&b'"') {
                return None;
            }
            let hashes = j - i - 1;
            j += 1;
            while j < b.len() {
                if b[j] == b'"'
                    && b[j + 1..]
                        .iter()
                        .take(hashes)
                        .filter(|c| **c == b'#')
                        .count()
                        == hashes
                {
                    return Some(j + 1 + hashes);
                }
                j += 1;
            }
            Some(b.len())
        }
        _ => None,
    }
}

/// Byte offset of the first top-level `keybinds` node: at depth 0, first token
/// on its line, outside strings and comments, followed by whitespace or `{`.
fn find_top_level_keybinds(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let (mut i, mut depth, mut line_start) = (0usize, 0i32, true);
    while i < b.len() {
        if b[i] == b'/' && b.get(i + 1) == Some(&b'-') {
            if let Some(end) = skip_slashdash_node(s, i) {
                i = end;
            } else {
                i += 2;
            }
            line_start = false;
            continue;
        }
        if let Some(end) = skip_kdl_trivia(b, i) {
            i = end;
            line_start = false;
            continue;
        }
        if b[i] == b'\\' && b.get(i + 1) == Some(&b'\n') {
            i += 2;
            continue;
        }
        if b.get(i..i + 3) == Some(b"\\\r\n") {
            i += 3;
            continue;
        }
        match b[i] {
            b'\n' => line_start = true,
            b' ' | b'\t' | b'\r' => {}
            b'{' => {
                depth += 1;
                line_start = false;
            }
            b'}' => {
                depth -= 1;
                line_start = false;
            }
            _ => {
                if depth == 0
                    && line_start
                    && b[i..].starts_with(b"keybinds")
                    && b.get(i + "keybinds".len())
                        .is_none_or(|c| c.is_ascii_whitespace() || *c == b'{')
                {
                    return Some(i);
                }
                line_start = false;
            }
        }
        i += 1;
    }
    None
}

/// Skip a KDL v1 slash-dash node, including a node continued onto later lines.
fn skip_slashdash_node(s: &str, from: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = from + 2;
    loop {
        while matches!(b.get(i), Some(b' ' | b'\t' | b'\r')) {
            i += 1;
        }
        if b.get(i) == Some(&b'\\') && b.get(i + 1) == Some(&b'\n') {
            i += 2;
            continue;
        }
        if b.get(i..i + 3) == Some(b"\\\r\n") {
            i += 3;
            continue;
        }
        break;
    }
    while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | b'{' | b';') {
        i += 1;
    }
    let open = children_open(s, i)?;
    let close = match_brace(&s[open..])?;
    Some(open + close + 1)
}

/// Index of the `{` opening the children block of the node whose name ends at
/// `from`, skipping arguments, strings and comments on the node's line. `None`
/// if the node ends (newline or `;`) without a children block.
fn children_open(s: &str, from: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = from;
    while i < b.len() {
        if let Some(end) = skip_kdl_trivia(b, i) {
            i = end;
            continue;
        }
        match b[i] {
            b'{' => return Some(i),
            b'\\' if b.get(i + 1) == Some(&b'\n') => i += 2,
            b'\\' if b.get(i..i + 3) == Some(b"\\\r\n") => i += 3,
            b'\n' | b';' | b'}' => return None,
            _ => i += 1,
        }
    }
    None
}

/// Index (relative to the opening `{` at position 0) of the matching `}`,
/// ignoring braces inside strings (plain and raw) and comments (line and block).
fn match_brace(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = skip_kdl_trivia(bytes, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chord_parse_and_render() {
        assert_eq!(Chord::parse("Ctrl Alt s").unwrap().to_kdl(), "Ctrl Alt s");
        assert_eq!(Chord::parse("alt w").unwrap().to_kdl(), "Alt w");
        // Shift+letter normalizes to uppercase, modifier order canonicalizes.
        assert_eq!(Chord::parse("shift alt x").unwrap().to_kdl(), "Alt X");
        assert_eq!(Chord::parse("cmd k").unwrap().to_kdl(), "Super k");
        assert_eq!(
            Chord::parse("Super Alt Left").unwrap().to_kdl(),
            "Super Alt Left"
        );
        assert_eq!(Chord::parse("Alt w").unwrap().to_hint(), "Alt-w");
        assert!(Chord::parse("Bogus w").is_err());
        assert!(Chord::parse("").is_err());
    }

    #[test]
    fn parse_loose_accepts_single_chords_and_sequences() {
        // A single chord behaves exactly like Chord::parse (and canonicalizes).
        assert_eq!(Chord::parse_loose("alt w").unwrap().to_kdl(), "Alt w");
        assert_eq!(Chord::parse_loose("shift alt x").unwrap().to_kdl(), "Alt X");

        // Multi-key leader sequences split into canonical key-groups.
        assert_eq!(Chord::parse_loose("Space w").unwrap().to_kdl(), "Space w");
        assert_eq!(
            Chord::parse_loose("ctrl x ctrl c").unwrap().to_kdl(),
            "Ctrl x Ctrl c"
        );
        // The hint dashes the whole sequence.
        assert_eq!(Chord::parse_loose("Space w").unwrap().to_hint(), "Space-w");

        // A dangling trailing modifier is rejected; an unknown key too.
        assert!(Chord::parse_loose("Space ctrl").is_err());
        assert!(Chord::parse_loose("Space boguskey").is_err());
        assert!(Chord::parse_loose("").is_err());
    }

    /// Regression: an F-key must close a key-group so a leader sequence ending in
    /// one (e.g. "Space F1") parses instead of bailing to strict single-chord
    /// parsing and mis-reporting "Space" as an "unknown modifier".
    #[test]
    fn parse_loose_accepts_function_keys_in_sequences() {
        // The bug: "Space F1" used to fall back to Chord::parse("Space F1"),
        // which read "Space" as a modifier and errored.
        assert_eq!(Chord::parse_loose("Space F1").unwrap().to_kdl(), "Space F1");
        assert_eq!(
            Chord::parse_loose("ctrl x F12").unwrap().to_kdl(),
            "Ctrl x F12"
        );
        // F-keys still work as a lone chord and with a modifier.
        assert_eq!(Chord::parse_loose("F1").unwrap().to_kdl(), "F1");
        assert_eq!(Chord::parse_loose("ctrl F5").unwrap().to_kdl(), "Ctrl F5");
        // Insert/ins close a group too.
        assert_eq!(
            Chord::parse_loose("Space Insert").unwrap().to_kdl(),
            "Space Insert"
        );
        // A non-existent F-key (F13) is not a key token, so it isn't a group
        // boundary and the value falls back to strict parsing (which errors).
        assert!(Chord::parse_loose("Space F13").is_err());
        // "f" alone or a garbage "fx" is not treated as an F-key.
        assert!(Chord::parse_loose("Space fx").is_err());
    }

    #[test]
    fn effective_accepts_a_sequence_rebind_without_warning() {
        let mut cfg = Config::default();
        cfg.keybinds.insert("new-worktree".into(), "Space w".into());
        let resolved = effective(&cfg);
        let nw = resolved.iter().find(|r| r.id == "new-worktree").unwrap();
        // The rebind replaced the default chord with the canonical sequence.
        assert_eq!(nw.chords.len(), 1);
        assert_eq!(nw.chords[0].to_kdl(), "Space w");
    }

    /// The registry speaks the host's id vocabulary: a `[keybinds]` rebind by
    /// the id the palette / help page / `thegn keys list` show must land on the
    /// same row the hint strip reads, and the pre-alpha spellings still work.
    #[test]
    fn legacy_ids_fold_onto_the_canonical_row() {
        assert_eq!(canonical_id("menu"), "palette");
        assert_eq!(canonical_id("palette"), "palette");
        for (old, new) in LEGACY_IDS {
            assert!(
                BUILTINS.iter().any(|a| a.id == *new),
                "{old} → {new}: alias target missing from the registry"
            );
            assert!(
                !BUILTINS.iter().any(|a| a.id == *old),
                "{old}: legacy id still in the registry"
            );
        }
        let mut cfg = Config::default();
        cfg.keybinds.insert("menu".into(), "Alt m".into());
        let resolved = effective(&cfg);
        let palette = resolved.iter().find(|r| r.id == "palette").unwrap();
        assert_eq!(palette.chords[0].to_kdl(), "Alt m");
        // A host-only id is not the registry's to validate: no row, no change.
        let mut cfg = Config::default();
        cfg.keybinds.insert("open-ci".into(), "Alt c".into());
        assert_eq!(effective(&cfg).len(), effective(&Config::default()).len());
    }

    #[test]
    fn builtins_all_parse() {
        for a in BUILTINS {
            for c in a.chords {
                assert!(Chord::parse(c).is_ok(), "{}: bad chord {c:?}", a.id);
            }
        }
    }

    #[test]
    fn builtin_chords_are_parsed_once_per_process() {
        // The host resolves the registry on every event-loop pass; the static
        // builtin chords must not be re-parsed each time.
        let total: usize = BUILTINS.iter().map(|a| a.chords.len()).sum();
        for _ in 0..3 {
            let acts = effective(&Config::default());
            let nw = acts.iter().find(|a| a.id == "new-worktree").unwrap();
            assert_eq!(nw.chords[0].to_kdl(), "Alt w");
        }
        assert_eq!(
            BUILTIN_CHORD_PARSES.load(std::sync::atomic::Ordering::SeqCst),
            total
        );
    }

    #[test]
    fn render_contains_known_bindings() {
        let acts = effective(&Config::default());
        let kdl = render_keybinds_kdl(&acts);
        assert!(kdl.contains(BEGIN) && kdl.contains(END));
        // A floating Run is emitted MULTI-LINE (zellij KDL rejects an inline
        // nested block); check the head line + its child options.
        assert!(
            kdl.contains(
                "        bind \"Alt w\" {\n            Run \"thegn\" \"new-worktree\" {\n"
            )
        );
        assert!(kdl.contains("                floating true\n"));
        assert!(kdl.contains("                close_on_exit true\n"));
        // A pipe (MessagePlugin) is multi-line with its `name` child.
        assert!(kdl.contains("        bind \"Ctrl Alt s\" {\n            MessagePlugin \"file:~/.local/share/thegn/statusbar.wasm\" {\n                name \"thegn_toggle_sidebar\"\n            }\n        }\n"));
        // A bare native action stays on one line.
        assert!(kdl.contains("        bind \"Ctrl Left\" { MoveFocus \"Left\"; }\n"));
        // tab-mode override present
        assert!(kdl.contains("    tab {\n"));
        assert!(kdl.contains("SwitchToMode \"Normal\""));
        // Regression guard: no inline nested block (the form zellij rejects) —
        // a single line must never carry both an action head and its child.
        assert!(
            !kdl.lines()
                .any(|l| l.contains("Run \"") && l.contains("floating true")),
            "Run options must not be inlined on the bind line"
        );
        assert!(
            !kdl.lines()
                .any(|l| l.contains("MessagePlugin") && l.contains("name \"")),
            "MessagePlugin name must not be inlined on the bind line"
        );
    }

    #[test]
    fn splice_preserves_surroundings_and_is_idempotent() {
        let theme = "theme \"thegn\"\noptions { x true }\n";
        let gen1 = render_keybinds_kdl(&effective(&Config::default()));
        // Legacy file: a hand-written keybinds block + theme after it.
        let legacy = format!("// header\nkeybinds {{\n  bind \"Alt q\" {{ Quit; }}\n}}\n{theme}");
        let once = splice_managed_region(&legacy, &gen1);
        assert!(once.contains(BEGIN));
        assert!(once.contains("theme \"thegn\""), "theme preserved");
        assert!(!once.contains("Alt q"), "old block replaced");
        // Idempotent: splicing again yields the same thing.
        let twice = splice_managed_region(&once, &gen1);
        assert_eq!(once, twice);
        // A user edit OUTSIDE the region survives.
        let edited = once.replace("options { x true }", "options { x false }");
        let spliced = splice_managed_region(&edited, &gen1);
        assert!(spliced.contains("options { x false }"));
    }

    #[test]
    fn override_and_custom_and_collision() {
        let mut cfg = Config::default();
        cfg.keybinds.insert("new-worktree".into(), "Ctrl w".into());
        cfg.actions.push(crate::config::CustomAction {
            name: "deploy".into(),
            key: "Alt D".into(),
            run: Some("just deploy".into()),
            action: None,
            params: Default::default(),
            menu: true,
            hint: None,
        });
        let acts = effective(&cfg);
        let nw = acts.iter().find(|a| a.id == "new-worktree").unwrap();
        assert_eq!(nw.chords[0].to_kdl(), "Ctrl w");
        let dep = acts.iter().find(|a| a.id == "deploy").unwrap();
        assert!(dep.custom && dep.menu);
        // No collisions in the default-ish set.
        let cols = detect_collisions(&acts);
        assert!(cols.is_empty(), "{cols:?}");

        // Force a duplicate + a reserved hit. `Alt g` is lazygit's
        // default, so rebinding another action onto it collides.
        cfg.keybinds.insert("toggle-sidebar".into(), "Alt g".into());
        cfg.keybinds
            .insert("switch-workspace".into(), "Ctrl c".into()); // reserved
        let cols = detect_collisions(&effective(&cfg));
        assert!(
            cols.iter()
                .any(|c| matches!(c, Collision::Duplicate { .. }))
        );
        assert!(cols.iter().any(|c| matches!(c, Collision::Reserved { .. })));
    }

    #[test]
    fn custom_shell_action_renders_as_sh_c() {
        let mut cfg = Config::default();
        cfg.actions.push(crate::config::CustomAction {
            name: "deploy".into(),
            key: "Alt D".into(),
            run: Some("echo \"hi\"".into()),
            action: None,
            params: Default::default(),
            menu: false,
            hint: Some("dep".into()),
        });
        let kdl = render_keybinds_kdl(&effective(&cfg));
        // Floating shell action -> multi-line `Run "sh" "-c" … { … }`.
        assert!(kdl.contains("        bind \"Alt D\" {\n            Run \"sh\" \"-c\""));
        assert!(kdl.contains("echo \\\"hi\\\""), "quotes escaped: {kdl}");
    }

    /// A `Run` carrying a `direction` renders multi-line with the option
    /// nested. No builtin sets a direction today (the `new-panel` pair that
    /// used to was zellij-era dead code), so this exercises the branch
    /// directly rather than through the registry.
    #[test]
    fn render_run_with_direction_nests_the_option() {
        let resolved = vec![Resolved {
            id: "scoped".into(),
            chords: vec![Chord::parse("Alt N").unwrap()],
            menu_label: "scoped split".into(),
            hint: "split→".into(),
            invocation: Invocation::Run {
                args: &["new-panel", "--in-place"],
                floating: false,
                close_on_exit: false,
                direction: Some("Right"),
            },
            scope: Scope::Shared,
            contexts: vec![Context::Center],
            priority: 500,
            menu: false,
            custom: false,
        }];
        let kdl = render_keybinds_kdl(&resolved);
        assert!(
            kdl.contains(
                "            Run \"thegn\" \"new-panel\" \"--in-place\" {\n                direction \"Right\"\n"
            ),
            "{kdl}"
        );
    }

    #[test]
    fn bad_custom_chord_is_skipped() {
        let mut cfg = Config::default();
        cfg.actions.push(crate::config::CustomAction {
            name: "broke".into(),
            key: "Wat x".into(), // unknown modifier
            run: Some("true".into()),
            action: None,
            params: Default::default(),
            menu: true,
            hint: None,
        });
        let acts = effective(&cfg);
        assert!(acts.iter().all(|a| a.id != "broke"));
    }

    #[test]
    fn builtin_action_yields_builtin_invocation() {
        let mut cfg = Config::default();
        let mut params = std::collections::BTreeMap::new();
        params.insert("sandbox".to_string(), "bwrap".to_string());
        params.insert("agent".to_string(), "shell".to_string());
        cfg.actions.push(crate::config::CustomAction {
            name: "scratch-shell".into(),
            key: "Alt N".into(),
            run: None,
            action: Some("new-worktree".into()),
            params,
            menu: true,
            hint: None,
        });
        let acts = effective(&cfg);
        let a = acts
            .iter()
            .find(|a| a.id == "scratch-shell")
            .expect("custom action present");
        assert!(a.custom && a.menu);
        match &a.invocation {
            Invocation::Builtin { action, params } => {
                assert_eq!(action, "new-worktree");
                assert_eq!(params.get("sandbox").map(String::as_str), Some("bwrap"));
                assert_eq!(params.get("agent").map(String::as_str), Some("shell"));
            }
            other => panic!("expected Builtin, got {other:?}"),
        }
        // A built-in composite still renders nothing in the legacy KDL.
        let kdl = render_keybinds_kdl(&acts);
        assert!(!kdl.contains("scratch-shell"));
    }

    #[test]
    fn run_form_yields_shell_invocation() {
        let mut cfg = Config::default();
        cfg.actions.push(crate::config::CustomAction {
            name: "deploy".into(),
            key: "Alt D".into(),
            run: Some("just deploy".into()),
            action: None,
            params: Default::default(),
            menu: false,
            hint: None,
        });
        let acts = effective(&cfg);
        let a = acts.iter().find(|a| a.id == "deploy").unwrap();
        assert!(matches!(a.invocation, Invocation::Shell { .. }));
    }

    #[test]
    fn action_requires_exactly_one_of_run_or_action() {
        let mut cfg = Config::default();
        // Both set -> skipped.
        cfg.actions.push(crate::config::CustomAction {
            name: "both".into(),
            key: "Alt B".into(),
            run: Some("echo hi".into()),
            action: Some("new-worktree".into()),
            params: Default::default(),
            menu: false,
            hint: None,
        });
        // Neither set -> skipped.
        cfg.actions.push(crate::config::CustomAction {
            name: "neither".into(),
            key: "Alt M".into(),
            run: None,
            action: None,
            params: Default::default(),
            menu: false,
            hint: None,
        });
        let acts = effective(&cfg);
        assert!(acts.iter().all(|a| a.id != "both"));
        assert!(acts.iter().all(|a| a.id != "neither"));
    }

    #[test]
    fn splice_prepends_when_no_keybinds_block() {
        let existing = "theme \"thegn\"\noptions { x true }\n";
        let generated = render_keybinds_kdl(&effective(&Config::default()));
        let out = splice_managed_region(existing, &generated);
        assert!(out.starts_with(BEGIN));
        assert!(out.contains("theme \"thegn\""));
    }

    #[test]
    fn match_brace_ignores_strings_and_comments() {
        let s = "{ bind \"a\" { Run \"x{y}\"; } // a } comment\n }";
        let close = match_brace(s).unwrap();
        assert_eq!(close, s.len() - 1);
        assert!(match_brace("{ unbalanced").is_none());
    }

    #[test]
    fn plugin_wasm_and_url_for_all_variants() {
        for (p, wasm) in [
            (Plugin::Statusbar, "statusbar.wasm"),
            (Plugin::Tabbar, "tabbar.wasm"),
            (Plugin::Sidebar, "sidebar.wasm"),
            (Plugin::Panel, "panel.wasm"),
        ] {
            assert_eq!(p.wasm(), wasm);
            assert_eq!(p.url(), format!("file:~/.local/share/thegn/{wasm}"));
        }
    }

    #[test]
    fn chord_parse_modifier_aliases_and_errors() {
        // Every modifier alias maps to its canonical name.
        assert_eq!(Chord::parse("control x").unwrap().to_kdl(), "Ctrl x");
        assert_eq!(Chord::parse("opt x").unwrap().to_kdl(), "Alt x");
        assert_eq!(Chord::parse("option x").unwrap().to_kdl(), "Alt x");
        assert_eq!(Chord::parse("win x").unwrap().to_kdl(), "Super x");
        assert_eq!(Chord::parse("mod x").unwrap().to_kdl(), "Super x");
        // Shift on a non-letter key keeps an explicit Shift modifier.
        assert_eq!(Chord::parse("shift Left").unwrap().to_kdl(), "Shift Left");
        // Shift on a multi-char key keeps explicit Shift too.
        assert_eq!(Chord::parse("shift Enter").unwrap().to_kdl(), "Shift Enter");
        // Full canonical order: Ctrl Super Alt Shift <key>.
        assert_eq!(
            Chord::parse("shift alt super ctrl Left").unwrap().to_kdl(),
            "Ctrl Super Alt Shift Left"
        );
    }

    #[test]
    fn parse_loose_dangling_modifier_and_single_group() {
        // A trailing modifier with nothing after it → dangling error.
        assert!(Chord::parse_loose("ctrl alt").is_err());
        // A single key-group routes through Chord::parse (canonicalizes).
        assert_eq!(Chord::parse_loose("ctrl k").unwrap().to_kdl(), "Ctrl k");
        // A named key alias as a standalone group.
        assert_eq!(Chord::parse_loose("Enter").unwrap().to_kdl(), "Enter");
    }

    #[test]
    fn effective_warns_and_ignores_unknown_keybind_id() {
        let mut cfg = Config::default();
        cfg.keybinds
            .insert("not-a-real-action".into(), "Alt z".into());
        // Resolution proceeds; the unknown id is simply dropped (warning only).
        let acts = effective(&cfg);
        assert!(acts.iter().all(|a| a.id != "not-a-real-action"));
    }

    #[test]
    fn effective_keeps_default_on_bad_rebind_chord() {
        let mut cfg = Config::default();
        cfg.keybinds.insert("new-worktree".into(), "Bogus q".into());
        let acts = effective(&cfg);
        let nw = acts.iter().find(|a| a.id == "new-worktree").unwrap();
        // The bad rebind is rejected; the builtin default chord is kept.
        assert_eq!(nw.chords[0].to_kdl(), "Alt w");
    }

    #[test]
    fn invalid_profile_chord_keeps_previous_binding_in_both_resolvers() {
        let cfg: Config = toml::from_str(
            "profile = \"work\"\n[keybinds]\nnew-worktree = \"Alt q\"\n\
             [profiles.work.keybinds]\nnew-worktree = \"Ctrl bogus\"\n",
        )
        .unwrap();
        for actions in [effective(&cfg), effective_for(&cfg, None, None)] {
            let action = actions
                .iter()
                .find(|action| action.id == "new-worktree")
                .unwrap();
            assert_eq!(action.chords[0].to_kdl(), "Alt q");
        }
    }

    /// THE-3388: the registry read only the global `[keybinds]`, so a rebind in
    /// the active profile worked as a key but hints/`keys list`/`keys validate`
    /// still showed the default and missed the conflicts it created.
    #[test]
    fn effective_applies_profile_and_workspace_layers_in_host_order() {
        let cfg: Config = toml::from_str(
            "profile = \"work\"\n\
             [profiles.work.keybinds]\n\
             new-worktree = \"Ctrl w\"\n\
             toggle-sidebar = \"Ctrl Alt x\"\n\
             [keybinds]\n\
             toggle-sidebar = \"Ctrl Alt y\"\n\
             [workspace.myrepo.keybinds]\n\
             new-worktree = \"Ctrl Alt w\"\n",
        )
        .unwrap();
        let chord = |acts: &[Resolved], id: &str| {
            acts.iter().find(|a| a.id == id).unwrap().chords[0]
                .to_kdl()
                .to_string()
        };
        let acts = effective(&cfg);
        // The profile layer applies…
        assert_eq!(chord(&acts, "new-worktree"), "Ctrl w");
        // …under the global layer, which wins on the same id.
        assert_eq!(chord(&acts, "toggle-sidebar"), "Ctrl Alt y");
        // The workspace layer sits above both.
        let ws = effective_for(&cfg, None, Some("myrepo"));
        assert_eq!(chord(&ws, "new-worktree"), "Ctrl Alt w");
        assert_eq!(chord(&ws, "toggle-sidebar"), "Ctrl Alt y");

        // A profile rebind that lands on another action's chord is a conflict.
        let clash: Config = toml::from_str(
            "profile = \"work\"\n[profiles.work.keybinds]\nnew-worktree = \"Ctrl Space\"\n",
        )
        .unwrap();
        assert!(
            detect_collisions(&effective(&clash)).contains(&Collision::Duplicate {
                chord: "Ctrl Space".into(),
                ids: vec!["new-worktree".into(), "palette".into()],
            })
        );
    }

    /// THE-3388: the host treats `leader` and `space` as one key, so the
    /// registry must canonicalize both (any case) to `Space`.
    #[test]
    fn leader_and_space_fold_to_one_canonical_space() {
        for s in ["Ctrl leader", "ctrl LEADER", "Ctrl space", "Ctrl SPACE"] {
            assert_eq!(Chord::parse(s).unwrap().to_kdl(), "Ctrl Space", "{s}");
        }
        assert_eq!(Chord::parse_loose("leader w").unwrap().to_kdl(), "Space w");
        let mut cfg = Config::default();
        cfg.keybinds
            .insert("toggle-sidebar".into(), "Ctrl leader".into());
        assert!(
            detect_collisions(&effective(&cfg)).contains(&Collision::Duplicate {
                chord: "Ctrl Space".into(),
                ids: vec!["palette".into(), "toggle-sidebar".into()],
            })
        );
    }

    /// THE-3388: without markers, the legacy splice took the first `keybinds`
    /// substring anywhere (a comment, a string) and replaced the next `{`
    /// block, deleting unrelated user config.
    #[test]
    fn legacy_splice_only_replaces_a_top_level_keybinds_node() {
        let generated = format!("{BEGIN}\nkeybinds {{\n}}\n{END}\n");
        // `keybinds` only in a comment and a string: nothing is replaced, the
        // region is prepended and `options` survives intact.
        let existing = "// keybinds below\noptions { x true }\nlayout \"keybinds\" { pane }\n";
        let out = splice_managed_region(existing, &generated);
        assert!(out.ends_with(existing), "{out}");
        // A nested `keybinds` (not top level) and a `keybindsx` node are not it.
        let nested = "foo {\n    keybinds { a }\n}\nkeybindsx { b }\n";
        assert!(splice_managed_region(nested, &generated).ends_with(nested));
        // The real top-level node is replaced, even after decoys, and with
        // braces hidden in block comments and raw strings inside it.
        let real = "/* keybinds { */\noptions { x true }\nkeybinds {\n    /* } */\n    bind r#\"}\"# { y }\n}\ntail { z }\n";
        let out = splice_managed_region(real, &generated);
        assert!(out.contains("options { x true }"), "{out}");
        assert!(out.contains("tail { z }"), "{out}");
        assert!(!out.contains("bind r#"), "{out}");
        assert!(out.contains(BEGIN));
    }

    #[test]
    fn legacy_splice_preserves_slashdash_and_node_continuations() {
        let generated = format!("{BEGIN}\nkeybinds {{\n}}\n{END}\n");
        let disabled = "/- \\\nkeybinds { bind x { Quit; } }\n";
        let out = splice_managed_region(
            &format!("{disabled}keybinds \\\n{{ bind y {{ Quit; }} }}\ntail {{ z }}\n"),
            &generated,
        );
        assert!(
            out.contains(disabled),
            "disabled node must remain intact: {out}"
        );
        assert!(out.contains("tail { z }"), "following node survives: {out}");
        assert!(
            out.contains(BEGIN),
            "generated region replaces the continued node"
        );
        assert!(
            !out.contains("bind y"),
            "continued keybinds node was replaced"
        );
    }

    #[test]
    fn match_brace_skips_block_comments_raw_strings_and_escapes() {
        let s = "{ /* } /* nested } */ } */ a r#\"}\"# b \"\\\"}\" c r\"}\" }";
        assert_eq!(match_brace(s), Some(s.len() - 1));
    }

    #[test]
    fn render_bind_message_plugin_with_payload() {
        // focus-sidebar/focus-panel are MessagePlugin actions with empty payload;
        // add a custom MessagePlugin path via a non-empty payload by constructing
        // a Resolved directly and rendering it.
        let resolved = vec![Resolved {
            id: "x".into(),
            chords: vec![Chord::parse("Alt q").unwrap()],
            menu_label: "x".into(),
            hint: "x".into(),
            invocation: Invocation::MessagePlugin {
                target: Plugin::Panel,
                name: "do_thing",
                payload: "the-payload",
            },
            scope: Scope::Shared,
            contexts: vec![Context::Global],
            priority: 100,
            menu: false,
            custom: false,
        }];
        let kdl = render_keybinds_kdl(&resolved);
        assert!(kdl.contains("name \"do_thing\""), "{kdl}");
        assert!(kdl.contains("payload \"the-payload\""), "{kdl}");
    }

    #[test]
    fn render_bind_bare_run_and_native_and_tab_scope() {
        // A non-floating Run with no options renders single-line.
        // A Tab-scoped binding lands in the `tab {}` block.
        let resolved = vec![
            Resolved {
                id: "bare".into(),
                chords: vec![Chord::parse("Alt b").unwrap()],
                menu_label: "bare".into(),
                hint: "b".into(),
                invocation: Invocation::Run {
                    args: &["dashboard"],
                    floating: false,
                    close_on_exit: false,
                    direction: None,
                },
                scope: Scope::Tab,
                contexts: vec![Context::Global],
                priority: 100,
                menu: false,
                custom: false,
            },
            Resolved {
                id: "n".into(),
                chords: vec![Chord::parse("Alt z").unwrap()],
                menu_label: "n".into(),
                hint: "n".into(),
                invocation: Invocation::Native { body: "Quit;" },
                scope: Scope::Shared,
                contexts: vec![Context::Global],
                priority: 100,
                menu: false,
                custom: false,
            },
        ];
        let kdl = render_keybinds_kdl(&resolved);
        // Bare single-line Run.
        assert!(
            kdl.contains("        bind \"Alt b\" { Run \"thegn\" \"dashboard\"; }\n"),
            "{kdl}"
        );
        // Native single-line.
        assert!(kdl.contains("        bind \"Alt z\" { Quit; }\n"), "{kdl}");
    }

    #[test]
    fn render_falls_back_to_default_new_tab_when_absent() {
        // An action set without `new-tab` still produces the tab-mode `n`
        // override using the default tabbar pipe.
        let resolved = vec![Resolved {
            id: "only".into(),
            chords: vec![Chord::parse("Alt o").unwrap()],
            menu_label: "only".into(),
            hint: "only".into(),
            invocation: Invocation::Native { body: "Quit;" },
            scope: Scope::Shared,
            contexts: vec![Context::Global],
            priority: 100,
            menu: false,
            custom: false,
        }];
        let kdl = render_keybinds_kdl(&resolved);
        assert!(kdl.contains("thegn_new_tab"), "{kdl}");
        assert!(kdl.contains("tabbar.wasm"), "{kdl}");
    }

    #[test]
    fn custom_action_ignores_removed_pane_flags() {
        let cfg: Config = toml::from_str(
            "[[actions]]\n\
             name = 'legacy'\n\
             key = 'Alt L'\n\
             run = 'lazygit'\n\
             floating = false\n\
             close_on_exit = false\n",
        )
        .expect("legacy custom action parses");

        assert_eq!(cfg.actions.len(), 1);
        assert_eq!(cfg.actions[0].run.as_deref(), Some("lazygit"));
        let serialized = toml::to_string(&cfg).expect("config serializes");
        assert!(
            serialized
                .lines()
                .all(|line| !line.trim_start().starts_with("floating =")),
            "{serialized}"
        );
        assert!(
            serialized
                .lines()
                .all(|line| !line.trim_start().starts_with("close_on_exit =")),
            "{serialized}"
        );
    }

    /// Regression: the native host rejects an unnamed multi-character key and
    /// keeps the default; the registry used to accept it as an opaque key, so
    /// hints and `keys validate` showed a binding that never fires.
    #[test]
    fn chord_parse_rejects_unknown_key_names_and_keeps_the_default() {
        assert!(Chord::parse("Alt foo").is_err());
        assert!(Chord::parse("Ctrl Plus").is_err());
        assert!(Chord::parse_loose("Alt foo").is_err());
        let mut cfg = Config::default();
        cfg.keybinds.insert("new-worktree".into(), "Alt foo".into());
        let acts = effective(&cfg);
        let nw = acts.iter().find(|a| a.id == "new-worktree").unwrap();
        assert_eq!(nw.chords[0].to_kdl(), "Alt w");
    }

    /// Regression: the host reads `-` between word characters as a modifier
    /// separator. The registry kept `"Alt-g"` as one opaque key, so a dashed
    /// rebind onto a taken or reserved chord passed `keys validate`.
    #[test]
    fn dashed_chords_canonicalize_like_the_host_and_collide() {
        assert_eq!(Chord::parse("Ctrl-Alt-x").unwrap().to_kdl(), "Ctrl Alt x");
        assert_eq!(Chord::parse("shift-alt-x").unwrap().to_kdl(), "Alt X");
        // A literal `-` key stays a key.
        assert_eq!(Chord::parse("Ctrl Alt -").unwrap().to_kdl(), "Ctrl Alt -");
        assert_eq!(Chord::parse("Alt -").unwrap().to_kdl(), "Alt -");
        assert_eq!(
            Chord::parse_loose("ctrl-x ctrl-c").unwrap().to_kdl(),
            "Ctrl x Ctrl c"
        );
        let mut cfg = Config::default();
        cfg.keybinds.insert("toggle-sidebar".into(), "Alt-g".into());
        cfg.keybinds
            .insert("switch-workspace".into(), "Ctrl-c".into());
        let cols = detect_collisions(&effective(&cfg));
        assert!(
            cols.contains(&Collision::Duplicate {
                chord: "Alt g".into(),
                ids: vec!["toggle-sidebar".into(), "lazygit".into()],
            }),
            "{cols:?}"
        );
        assert!(
            cols.contains(&Collision::Reserved {
                chord: "Ctrl c".into(),
                id: "switch-workspace".into(),
            }),
            "{cols:?}"
        );
    }

    /// Regression: an escaped quote inside a KDL string ended the string, so
    /// the brace inside it closed the legacy block early.
    #[test]
    fn match_brace_skips_escaped_quotes_in_strings() {
        let s = r#"{ bind "a" { Run "sh" "-c" "echo \"}\""; } }"#;
        assert_eq!(match_brace(s), Some(s.len() - 1));
        let legacy = format!(
            "{}\ntheme \"x\"\n",
            r#"keybinds { bind "a" { Run "sh" "-c" "echo \"}\""; } }"#
        );
        let gen1 = render_keybinds_kdl(&effective(&Config::default()));
        let out = splice_managed_region(&legacy, &gen1);
        assert!(out.ends_with("theme \"x\"\n"), "{out}");
        assert!(!out.contains("echo"), "{out}");
    }

    /// Regression: an END marker before BEGIN (a stray copy) made the splice
    /// keep the old region and add the new one beside it, growing every run.
    #[test]
    fn splice_matches_the_end_marker_after_begin() {
        let gen1 = render_keybinds_kdl(&effective(&Config::default()));
        let existing = format!("// {END}\n{gen1}theme \"x\"\n");
        let out = splice_managed_region(&existing, &gen1);
        assert_eq!(out.matches(BEGIN).count(), 1, "{out}");
        assert_eq!(out, existing);
    }

    #[test]
    fn splice_preserves_user_options_after_orphaned_end_marker() {
        let gen1 = render_keybinds_kdl(&effective(&Config::default()));
        let existing = format!("{END}\noptions {{ x true; }}\n{BEGIN}\nkeybinds {{}}\n");
        let out = splice_managed_region(&existing, &gen1);
        assert!(out.contains("options { x true; }"), "{out}");
        assert!(out.ends_with(&existing), "{out}");
    }

    #[test]
    fn splice_handles_legacy_raw_string_ending_in_backslash() {
        let existing = r##"keybinds { bind "a" { Run "thegn" #"C:\tmp\"#; } }
options { x true }
"##;
        let gen1 = render_keybinds_kdl(&effective(&Config::default()));
        let out = splice_managed_region(existing, &gen1);
        assert_eq!(out.matches("keybinds {").count(), 1, "{out}");
        assert!(out.ends_with("options { x true }\n"), "{out}");
    }

    /// Regression: a `"` or `\` key was rendered unescaped into the KDL.
    #[test]
    fn render_escapes_quote_and_backslash_keys() {
        let mut cfg = Config::default();
        cfg.keybinds.insert("new-worktree".into(), "Alt \"".into());
        cfg.keybinds.insert("yazi".into(), "Alt \\".into());
        let kdl = render_keybinds_kdl(&effective(&cfg));
        assert!(kdl.contains("bind \"Alt \\\"\" {"), "{kdl}");
        assert!(kdl.contains("bind \"Alt \\\\\" {"), "{kdl}");
    }

    #[test]
    fn splice_replaces_marked_region_and_preserves_tail() {
        let gen1 = render_keybinds_kdl(&effective(&Config::default()));
        // A file that already has the managed markers plus a trailing comment.
        let existing = format!("// top\n{gen1}// bottom comment\n");
        let out = splice_managed_region(&existing, &gen1);
        assert!(out.starts_with("// top\n"));
        assert!(out.contains("// bottom comment"));
        assert!(out.contains(BEGIN) && out.contains(END));
        // Idempotent.
        assert_eq!(splice_managed_region(&out, &gen1), out);
    }

    /// Regression: the hint form `to_hint` produces for a punctuation key
    /// (`Alt-/`, `Ctrl-Alt--`) did not parse back, because `-` only split
    /// between alphanumerics — so a rebind spelled the way the host displays it
    /// warned and kept the old binding here while the host bound the new chord.
    #[test]
    fn dash_after_a_modifier_separates_like_the_host_parser() {
        assert_eq!(Chord::parse("Alt-/").unwrap().to_kdl(), "Alt /");
        assert_eq!(Chord::parse("Ctrl-Alt-/").unwrap().to_kdl(), "Ctrl Alt /");
        assert_eq!(Chord::parse("Ctrl-Alt--").unwrap().to_kdl(), "Ctrl Alt -");
        assert_eq!(Chord::parse("Alt-.").unwrap().to_kdl(), "Alt .");
        // A token-leading `-` stays a literal key.
        assert_eq!(Chord::parse("Ctrl Alt -").unwrap().to_kdl(), "Ctrl Alt -");
        assert_eq!(Chord::parse("-").unwrap().to_kdl(), "-");
        // Every builtin's hint round-trips to the same chord.
        for a in BUILTINS {
            for c in a.chords {
                let chord = Chord::parse(c).unwrap();
                assert_eq!(
                    Chord::parse_loose(&chord.to_hint()).unwrap(),
                    chord,
                    "{}: hint {:?} does not parse back",
                    a.id,
                    chord.to_hint()
                );
            }
        }
        let mut cfg = Config::default();
        cfg.keybinds
            .insert("toggle-sidebar".into(), "Ctrl-Alt-/".into());
        let resolved = effective(&cfg);
        let sidebar = resolved.iter().find(|r| r.id == "toggle-sidebar").unwrap();
        assert_eq!(sidebar.chords[0].to_kdl(), "Ctrl Alt /");
    }

    /// Regression: named keys kept the user's spelling, so `f1` / `F01` and
    /// `F1`, or `ctrl left` and `Ctrl Left`, were different strings and
    /// `keys validate` missed a conflict the host (case-insensitive) has.
    #[test]
    fn named_keys_canonicalize_so_collisions_are_found() {
        assert_eq!(Chord::parse("f1").unwrap().to_kdl(), "F1");
        assert_eq!(Chord::parse("F01").unwrap().to_kdl(), "F1");
        assert_eq!(Chord::parse("ctrl left").unwrap().to_kdl(), "Ctrl Left");
        assert_eq!(
            Chord::parse("ctrl LEFTARROW").unwrap().to_kdl(),
            "Ctrl Left"
        );
        assert_eq!(Chord::parse("alt escape").unwrap().to_kdl(), "Alt Esc");
        assert_eq!(Chord::parse("alt return").unwrap().to_kdl(), "Alt Enter");
        assert_eq!(Chord::parse("pgdn").unwrap().to_kdl(), "PageDown");
        assert_eq!(
            Chord::parse_loose("space f12").unwrap().to_kdl(),
            "Space F12"
        );
        // Single-character keys keep their case: case means Shift.
        assert_eq!(Chord::parse("Alt W").unwrap().to_kdl(), "Alt W");
        assert_eq!(Chord::parse("Alt w").unwrap().to_kdl(), "Alt w");
        assert!(Chord::parse("F13").is_err());

        let mut cfg = Config::default();
        cfg.keybinds.insert("palette".into(), "f1".into());
        cfg.keybinds
            .insert("toggle-sidebar".into(), "ctrl left".into());
        let cols = detect_collisions(&effective(&cfg));
        assert!(
            cols.contains(&Collision::Duplicate {
                chord: "F1".into(),
                ids: vec!["help".into(), "palette".into()],
            }),
            "{cols:?}"
        );
        assert!(
            cols.contains(&Collision::Duplicate {
                chord: "Ctrl Left".into(),
                ids: vec!["toggle-sidebar".into(), "focus-left".into()],
            }),
            "{cols:?}"
        );
    }

    /// Regression: a sequence starting on a reserved chord claims that chord as
    /// a pending prefix, yet only an exact reserved chord was flagged.
    #[test]
    fn a_sequence_starting_on_a_reserved_chord_is_flagged() {
        let mut cfg = Config::default();
        cfg.keybinds
            .insert("switch-workspace".into(), "ctrl c ctrl x".into());
        cfg.keybinds
            .insert("lazygit".into(), "ctrl x ctrl c".into());
        cfg.keybinds.insert("yazi".into(), "Ctrl Alt c".into());
        let cols = detect_collisions(&effective(&cfg));
        assert!(
            cols.contains(&Collision::Reserved {
                chord: "Ctrl c Ctrl x".into(),
                id: "switch-workspace".into(),
            }),
            "{cols:?}"
        );
        // A reserved chord later in a sequence, or a longer chord sharing its
        // letter, steals nothing from the pane.
        assert!(
            !cols.iter().any(|c| matches!(
                c,
                Collision::Reserved { id, .. } if id == "lazygit" || id == "yazi"
            )),
            "{cols:?}"
        );
    }
}
